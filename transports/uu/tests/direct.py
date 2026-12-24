"""Synthetic Linux enrollment and QR login for the offline WebRTC lab."""
import base64
import collections
import contextlib
import errno
import hashlib
import hmac
import http.server
import json
import os
from pathlib import Path
import pty
import re
import secrets
import ssl
import subprocess
import platform
import sys
import threading
import time

LO="127.0.0.1"
TIMEOUT=25
NAME="书房 Linux"
OTHER={"id":"mac","name":"办公室 Mac","online":True}


def require(condition, note):
    if not condition:
        raise AssertionError(note)


def wait_until(check, note):
    end = time.monotonic() + TIMEOUT
    while time.monotonic() < end:
        result = check()
        if result:
            return result
        time.sleep(0.05)
    raise AssertionError("timed out: " + note)


def stop(p):
    if p.poll() is None:
        p.terminate()
        try:
            p.wait(timeout=6)
        except subprocess.TimeoutExpired:
            p.kill()
            p.wait()
            raise


NETEASE_PROFILE = Path("crates/uu-identity/src/netease.json")
CARD_TOKEN = "tool/fp/token?filetype=1"
CARD_REPORT = "device/wallpaper"
CARD_IMAGE = Path(__file__).resolve().parent.parent / "crates/uu-identity/assets/port-mapping.png"


def netease_profile():
    return json.loads((Path(__file__).resolve().parent.parent / NETEASE_PROFILE).read_text())


def system_names(role):
    """What a program may call this system. The v0.1.0 host knows Linux only."""
    if sys.platform != "darwin":
        return {platform.freedesktop_os_release()["PRETTY_NAME"]}
    version = subprocess.check_output(["sw_vers", "-productVersion"], text=True).strip()
    return {"macOS " + version} | ({"Linux"} if role == "host" else set())


class Accounts:
    """Independent HTTPS verifier for the closed set of test devices and operations."""

    def __init__(self, base, ws, decode_qr, issuer_fixture=None, *, retry_card=False):
        self.base = base
        self.ws = ws
        self.issuer_fixture = issuer_fixture
        self.port = 18443 if issuer_fixture else 0
        if issuer_fixture:
            profile = netease_profile()
            key = profile["sign_key"]
            self.registration_path = profile["registration_path"]
            self.meta = {
                "plat": str(profile["platform"]),
                "vn": profile["version"],
                "vc": str(profile["version_code"]),
                "pkgn": profile["app_id"],
                "chn": profile["channel"],
                "lang": profile["language"],
                "cnt": profile["country"],
            }
            self.fixed_user_agent = profile["user_agent"]
        else:
            key = "uu-transport-loopback-fixture-v1"
            self.registration_path = "/api/v1/device/test/init"
            self.meta = {"plat": "91", "pkgn": "test.uu.transport", "chn": "test",
                         "vn": "1.0.0", "vc": "100", "lang": "zh-CN", "cnt": "CN"}
            self.fixed_user_agent = None
        self.registration_op = self.registration_path.removeprefix("/api/v1/")
        self.key = key
        self.names = {"uu-host": "host", "uu-client": "client"}
        self.count = collections.Counter()
        self.installs = {}
        self.challenges = {}
        self.tokens = {}
        self.token_lifetime = 600
        self.errors = []
        self.expired = set()
        self.listed = True
        self.patient = False
        self.file_token = None
        self.card_image = None
        self.wallpaper = None
        self.retry_card = retry_card
        self.upload_pending = threading.Event()
        self.release_upload = threading.Event()
        self.confirm = threading.Event()
        self.decode_qr = decode_qr

    def handle(self, method, path, headers, raw):
        params = {name.lower(): value for name, value in headers.items()
                  if name.lower().startswith("x-param-") and name.lower() != "x-param-sign"}
        signed = "&".join(f"{key}={value}" for key, value in sorted(params.items()))
        body = json.loads(raw) if raw else None
        role = params.get("x-param-device-id") or (body or {}).get("name")
        if path == self.registration_path:
            name, _, suffix = body["name"].rpartition("-")
            require(name in self.names and suffix == body["client_id"][:8], "unexpected default name")
            role = self.names[name]
        expected = hmac.new(self.key.encode(), (method+path+signed).encode()+raw,
                            hashlib.sha256).hexdigest()
        if not hmac.compare_digest(expected, headers.get("x-param-sign", "")):
            self.count["rejected"] += 1
            return 403, 403, {}
        for name, value in self.meta.items():
            require(params["x-param-" + name] == value, "wrong application metadata: " + name)
        require(abs(time.time() - int(params["x-param-ts"])) < 60, "stale timestamp")
        os_name = "macos" if sys.platform == "darwin" else "linux"
        if self.fixed_user_agent is not None:
            require(headers["User-Agent"] == self.fixed_user_agent,
                    "wrong application identity")
        else:
            require(headers["User-Agent"].startswith("uu-transport/1.0.0 (" + os_name + "; "),
                    "wrong application identity")
        op = path.removeprefix("/api/v1/")
        require(path.startswith("/api/v1/"), "unknown API prefix")
        require(method == ("GET" if op in ("device/list", CARD_TOKEN) else "POST"), "wrong HTTP method")
        install = (params["x-param-client-id"], params["x-param-system-id"])
        require(all(install), "missing installation identity")
        self.count[op] += 1
        if op == self.registration_op:
            fields = {"name","client_id","system_id","machine_guid","os","base_board",
                      "cpu","video","mac","memory","screen"}
            require(set(body) == fields, "unexpected device information")
            require(role not in self.installs, "duplicate registration")
            require("x-param-device-id" not in params, "device already registered")
            require(install == (body["client_id"], body["system_id"]) and body["machine_guid"],
                    "device registration mismatch")
            for name in ("name", "os", "base_board", "cpu", "screen"):
                require(isinstance(body[name], str) and body[name].strip(),
                        "missing registration field: " + name)
            require(body["os"] in system_names(role), "registration platform mismatch")
            require(isinstance(body["video"], list) and body["video"] and
                    all(isinstance(v, str) and v.strip() for v in body["video"]),
                    "invalid registration video inventory")
            require(isinstance(body["mac"], str), "invalid registration MAC")
            require(isinstance(body["memory"], int) and not isinstance(body["memory"], bool)
                    and body["memory"] >= 0, "invalid registration memory")
            require(re.fullmatch(r"[0-9]+x[0-9]+", body["screen"]) is not None,
                    "invalid registration screen")
            self.installs[role] = install
            return 200, 0, {"device_id": role}
        role = params["x-param-device-id"]
        require(self.installs[role] == install, "installation identity changed")

        if op == "qrcode/gen/login":
            require(body is None and not headers.get("Authorization"), "unexpected QR request")
            ticket = self.last_ticket = secrets.token_hex(16)
            challenge = {"token": ticket, "qrcode_jump_url": "https://qr.invalid/" + ticket}
            self.challenges[role] = (challenge, 1)
            return 200, 0, {**challenge, "status_query_ticket": ticket, "token": "not-a-status-ticket"}

        if op == "qrcode/login/status":
            challenge, state = self.challenges[role]
            require(body == {**challenge, "login_status": state}, "QR ticket or state mismatch")
            if state == 1:
                self.challenges[role] = (challenge, 2)
                return 200, 0, {"status": 2}
            require(state == 2, "unknown QR state")
            confirmed = self.confirm.wait(4)
            if self.patient and self.challenges[role][0] is not challenge:
                return 200, 1190, {}
            if not confirmed:
                require(self.patient, "QR not presented in the terminal")
                return 200, 0, {"status": 2}
            self.challenges[role] = (challenge, 4)
            return 200, 0, {"status": 4}

        if op == "login/by_qrcode":
            challenge, state = self.challenges.pop(role)
            require(body == challenge and state == 4, "login before confirmation")
            csrf = secrets.token_hex(16)
            payload = {"csrf": csrf}
            if not self.issuer_fixture:
                payload["exp"] = int(time.time()) + self.token_lifetime
            claims = json.dumps(payload).encode()
            token = "offline." + base64.urlsafe_b64encode(claims).decode().rstrip("=") + ".test"
            self.tokens[role] = (token, csrf)
            return 200, 0, {"token": token, "user_id": "test-user"}

        token, csrf = self.tokens[role]
        require(headers["Authorization"] == "Bearer " + token and headers["x-csrf-token"] == csrf
                and params["x-param-user-id"] == "test-user", "missing account authorization")
        require(headers["Cookie"] == f"nrd_access_token={token}; nrd_csrf_access_token={csrf}",
                "missing authenticated cookies")
        if role in self.expired:
            return 422, 1120, {}
        if op == "device/list":
            require(body is None, "device listing should have no body")
            online = any(self.base.glob("online-*"))
            host = {"device_id": "host", "status": "CONNECTED" if online else "DISCONNECTED",
                    "alias": NAME, "wallpaper_url": self.wallpaper}
            # The service describes the asking device apart from the others.
            own = host if role == "host" else {"device_id": role, "status": "CONNECTED", "alias": role}
            others = [host] if role != "host" and self.listed else []
            others.append({"device_id": OTHER["id"], "status": "CONNECTED", "alias": OTHER["name"]})
            return 200, 0, {"current_device": own, "my_binded_devices": others, "others_shared_devices": []}

        if op == CARD_TOKEN:
            require(role == "host" and not raw, "only the host may request a card upload")
            self.file_token = secrets.token_hex(24)
            return 200, 0, {"req_url": self.endpoint + "/upload?type=card",
                            "token": self.file_token, "max_size": 1024 * 1024}
        if op == CARD_REPORT:
            require(role == "host" and self.card_image and body == {"wallpaper_url": self.image_url},
                    "invalid device card report")
            if self.retry_card and self.count[op] == 1:
                return 503, None, None
            self.wallpaper = body["wallpaper_url"]
            return 200, 0, None

        if role == "host":
            require(op == "room/create" and body == {}, "host must create a room")
            if self.count[op] == 1:
                self.interrupted = time.monotonic()
                return 503, None, None
            require(time.monotonic() - self.interrupted >= 0.9, "no backoff after 503")
        else:
            require(op == "room/join/by_device/host" and body == {"force_join": False},
                    "client must join the selected device")
            if not self.listed or not any(self.base.glob("online-*")):
                return 200, 2001, {}
        grant = secrets.token_hex(24)
        (self.base / f"{role}.grant").write_text(grant)
        room = {"token": grant, "ws_connect_timeout_ms": 5000}
        if self.count[op] % 2:
            room["signaling_list"] = [self.ws]
        else:
            room["signaling_server"] = self.ws
        return 200, 0, room

    def upload(self, method, headers, raw):
        require(method == "POST" and headers["Content-Type"] == "image/png", "wrong file format")
        require(self.file_token and headers.get_all("Authorization") == [self.file_token],
                "expected a file token, not account authorization")
        require(not any(k.lower().startswith("x-param-") or k.lower() in ("cookie", "x-csrf-token")
                        for k in headers), "account information sent to file service")
        require(raw == CARD_IMAGE.read_bytes(), "device card differs from the built-in notice")
        self.count["upload"] += 1
        if self.retry_card and self.count["upload"] == 2:
            self.upload_pending.set()
            require(self.release_upload.wait(12), "device card prevented mapping")
        self.card_image = raw
        self.image_url = self.endpoint + "/files/" + secrets.token_hex(12) + ".png?size=full"
        return {"url": self.image_url}

    def start(self, stack):
        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def answer(handler):
                self.count["requests"] += 1
                raw = handler.rfile.read(int(handler.headers.get("Content-Length", 0)))
                try:
                    if handler.path == "/upload?type=card":
                        reply = self.upload(handler.command, handler.headers, raw)
                        status = 200
                    else:
                        status, code, payload = self.handle(handler.command, handler.path,
                                                            handler.headers, raw)
                        reply = {"code": code, "msg": "offline", "data": payload}
                except (AssertionError, KeyError, TypeError, ValueError) as err:
                    self.errors.append(str(err))
                    status, reply = 400, {"code": 400, "data": {}}
                body = b"service unavailable" if status == 503 else json.dumps(reply).encode()
                handler.send_response(status)
                handler.send_header("Content-Type", "text/plain" if status == 503 else "application/json")
                handler.send_header("Content-Length", str(len(body)))
                with contextlib.suppress(OSError):  # A cancelled login does not wait
                    handler.end_headers()
                    handler.wfile.write(body)

            do_POST = do_GET = answer

        server = stack.enter_context(http.server.ThreadingHTTPServer((LO, self.port), Handler))
        self.endpoint = f"https://{LO}:{server.server_port}"
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        if self.issuer_fixture:
            tls.load_cert_chain(self.issuer_fixture / "server.pem", self.issuer_fixture / "key.pem")
        else:
            tls.load_cert_chain(self.base / "ca.pem", self.base / "https-key.pem")
        server.socket = tls.wrap_socket(server.socket, server_side=True)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        stack.callback(thread.join)
        stack.callback(server.shutdown)
        return self.endpoint


def decode_terminal_qr(rows, expected):
    """Reconstruct two modules per terminal cell, then use an independent reader."""
    width = len(rows[0])
    edge = width * 6
    image = bytearray(f"P5\n{edge} {edge}\n255\n".encode())
    for y in range(width):
        light = "█▀" if y % 2 == 0 else "█▄"
        line = bytes(255 if c in light else 0 for c in rows[y // 2] for _ in range(6))
        image.extend(line * 6)
    result = subprocess.run(["zbarimg", "--nodbus", "--quiet", "--raw", "pgm:-"],
                            input=image, capture_output=True, timeout=3)
    require(result.returncode == 0 and result.stdout == expected.encode() + b"\n",
            "independent QR reader did not recover the current login challenge")


def observe_terminal(seen, accounts):
    """Confirm only once a complete QR has reached the local or SSH terminal."""
    if not seen.endswith(b"\n") or accounts.confirm.is_set():
        return
    rows = [s for s in seen.decode().splitlines() if s and set(s) <= set("█▀▄ ")]
    if not rows or len(rows) < (len(rows[0]) + 1) // 2:
        return
    require(len(rows) == (len(rows[0]) + 1) // 2 and
            all(len(r) == len(rows[0]) for r in rows), "malformed terminal QR")
    if accounts.decode_qr:
        (challenge, _), = accounts.challenges.values()
        decode_terminal_qr(rows, challenge["qrcode_jump_url"])
    accounts.confirm.set()


def login(command, accounts, denied=False, override=None, environment=None, foreground=None):
    """The CLI should render QR modules on its controlling TTY, not stdout/stderr."""
    helper = ("import os,sys,termios,fcntl;fcntl.ioctl(0,termios.TIOCSCTTY,0);"
              "os.execv(sys.argv[1], sys.argv[1:])")
    accounts.confirm.clear()
    master, slave = pty.openpty()
    with contextlib.ExitStack() as stack:
        (foreground or stack).callback(os.close, master)
        try:
            env = dict(os.environ if environment is None else environment)
            if override is not None:
                env["UU_SIGN_KEY"] = override
            proc = subprocess.Popen([sys.executable, "-IB", "-c", helper, *command], env=env,
                                    start_new_session=True, stdin=slave, stdout=subprocess.PIPE,
                                    stderr=subprocess.PIPE)
        finally:
            os.close(slave)
        (foreground or stack).callback(stop, proc)

        def watch():
            seen = bytearray()
            while True:
                try:
                    block = os.read(master, 8192)
                except OSError as err:
                    if err.errno == errno.EIO:
                        return
                    raise
                if not block:
                    return
                seen.extend(block)
                observe_terminal(seen, accounts)

        thread = threading.Thread(target=watch, daemon=True)
        thread.start()
        if foreground is not None:
            wait_until(lambda: accounts.confirm.is_set() or proc.poll() is not None, "foreground QR")
            if proc.poll() is not None:
                raise AssertionError("foreground login failed: " +
                                     proc.stderr.read().decode(errors="replace")[-200:] +
                                     str(accounts.errors))
            return proc
        stdout, stderr = proc.communicate(timeout=TIMEOUT)
        thread.join(timeout=3)
        require(not thread.is_alive(), "TTY not released")
        require(all(marker not in stdout+stderr for marker in
                    [b"qr.invalid", b"offline.", "█".encode(), "▀".encode(), "▄".encode()]),
                "QR or account data leaked into CLI output")
        if denied:
            require(proc.returncode != 0 and not accounts.confirm.is_set(), "bad signature accepted")
        else:
            require(proc.returncode == 0 and accounts.confirm.is_set(),
                    "login failed: " + stderr.decode(errors="replace")[-200:])
            require(json.loads(stdout) == {"state":"authorized"}, "wrong login result")
