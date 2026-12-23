"""Isolated native control-plane acceptance. No Unix identity provider or real UU account.

Build --workspace --bins --examples, then run python3 -IB tests/direct.py BIN.
All credentials and certificates are synthetic and live only in the temporary directory.
"""
import argparse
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
import socket
import socketserver
import ssl
import subprocess
import sys
import tempfile
import threading
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from acceptance import (Binary, LO, Origin, Run, TIMEOUT, exchange, request,
                        require, serve, stop, wait_until)

NETEASE_PROFILE = Path("crates/uu-identity/src/netease.json")
CARD_TOKEN = "tool/fp/token?filetype=1"
CARD_REPORT = "device/wallpaper"
CARD_IMAGE = Path("crates/uu-identity/assets/port-mapping.png")


def netease_profile():
    return json.loads((Path(__file__).resolve().parent.parent / NETEASE_PROFILE).read_text())


class Accounts:
    """Independent HTTPS verifier for the closed set of test devices and operations."""

    def __init__(self, base, ws, packaged, decode_qr, issuer_fixture=None, contract="loopback"):
        self.base = base
        self.ws = ws
        self.issuer_fixture = issuer_fixture
        self.port = 18443 if packaged else 0
        self.contract = contract
        if contract == "netease":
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
        self.key = ("uu-transport-packaged-fixture-v1"
                    if packaged and contract == "loopback" else key)
        self.client_key = self.key
        self.count = collections.Counter()
        self.installs = {}
        self.challenges = {}
        self.tokens = {}
        self.errors = []
        self.expire = False
        self.file_token = None
        self.card_image = None
        self.wallpaper = None
        self.retry_card = False
        self.upload_pending = threading.Event()
        self.release_upload = threading.Event()
        self.confirm = threading.Event()
        self.decode_qr = decode_qr
        self.host_os = "linux" if sys.platform == "linux" else "macos"
        self.client_os = self.host_os

    def handle(self, method, path, headers, raw):
        params = {name.lower(): value for name, value in headers.items()
                  if name.lower().startswith("x-param-") and name.lower() != "x-param-sign"}
        signed = "&".join(f"{key}={value}" for key, value in sorted(params.items()))
        body = json.loads(raw) if raw else None
        role = params.get("x-param-device-id") or (body or {}).get("name")
        if self.issuer_fixture and path == self.registration_path:
            # Default labels are based solely on the installation, never an
            # SSH username, hostname, hardware UUID or MAC address.
            names = {f"uu-{r}-{body['client_id'][:8]}":r for r in ("host","client")}
            role = names[body["name"]]
        key = self.client_key if role == "client" else self.key
        expected = hmac.new(key.encode(), (method+path+signed).encode()+raw,
                            hashlib.sha256).hexdigest()
        if not hmac.compare_digest(expected, headers.get("x-param-sign", "")):
            self.count["rejected"] += 1
            return 403, 403, {}
        for name, value in self.meta.items():
            require(params["x-param-" + name] == value, "wrong application metadata: " + name)
        require(abs(time.time() - int(params["x-param-ts"])) < 60, "stale timestamp")
        os_name = self.client_os if role == "client" else self.host_os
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
            require(role in ("host", "client") and role not in self.installs, "duplicate registration")
            require("x-param-device-id" not in params, "device already registered")
            require(install == (body["client_id"], body["system_id"]) and body["machine_guid"],
                    "device registration mismatch")
            for name in ("name", "os", "base_board", "cpu", "screen"):
                require(isinstance(body[name], str) and body[name].strip(),
                        "missing registration field: " + name)
            os_value = body["os"].lower()
            require(("linux" in os_value) if os_name == "linux" else ("mac" in os_value),
                    "registration platform mismatch")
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
            ticket = secrets.token_hex(16)
            challenge = {"token": ticket, "qrcode_jump_url": "https://qr.invalid/" + ticket}
            self.challenges[role] = (challenge, 1)
            return 200, 0, {**challenge, "status_query_ticket": ticket, "token": "not-a-status-ticket"}

        if op == "qrcode/login/status":
            challenge, state = self.challenges[role]
            require(body == {**challenge, "login_status": state}, "QR ticket or state mismatch")
            if state == 1:
                self.challenges[role] = (challenge, 2)
                return 200, 0, {"status": 2}
            require(state == 2 and self.confirm.wait(4), "QR not presented in the terminal")
            self.challenges[role] = (challenge, 4)
            return 200, 0, {"status": 4}

        if op == "login/by_qrcode":
            challenge, state = self.challenges.pop(role)
            require(body == challenge and state == 4, "login before confirmation")
            csrf = secrets.token_hex(16)
            payload = {"csrf": csrf}
            if self.contract == "loopback":
                payload["exp"] = int(time.time()) + 600
            claims = json.dumps(payload).encode()
            token = "offline." + base64.urlsafe_b64encode(claims).decode().rstrip("=") + ".test"
            self.tokens[role] = (token, csrf)
            return 200, 0, {"token": token, "user_id": "test-user"}

        token, csrf = self.tokens[role]
        require(headers["Authorization"] == "Bearer " + token and headers["x-csrf-token"] == csrf
                and params["x-param-user-id"] == "test-user", "missing account authorization")
        require(headers["Cookie"] == f"nrd_access_token={token}; nrd_csrf_access_token={csrf}",
                "missing authenticated cookies")
        if self.expire and role == "client":
            return 422, 1120, {}
        if op == "device/list":
            require(body is None, "device listing should have no body")
            online = any(self.base.glob("online-*"))
            devices = [{"device_id": "host", "status": "CONNECTED" if online else "DISCONNECTED",
                        "wallpaper_url": self.wallpaper}]
            return 200, 0, {"my_binded_devices": devices, "others_shared_devices": []}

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
                # Not a JSON API envelope. Retry room acquisition, never enrollment.
                self.interrupted = time.monotonic()
                return 503, None, None
            require(time.monotonic() - self.interrupted >= 0.9, "no backoff after 503")
        else:
            require(op == "room/join/by_device/host" and body == {"force_join": False},
                    "client must join only its selected device")
            # The client's retry can arrive before the host's after its initial 503.
            online = self.base / f"online-{self.count[op]}"
            wait_until(online.exists, "host has not published this generation")
        # No ICE in either grant. The signaling fixture sends it only after control.
        grant = secrets.token_hex(24)
        (self.base / (role + ".grant")).write_text(grant)
        # Always sending both would hide a client that requires one particular field.
        room = {"token": grant, "ws_connect_timeout_ms": 5000}
        if self.contract == "loopback" or role == "host":
            room["signaling_server"] = self.ws
        if self.contract == "loopback" or role == "client":
            room["signaling_list"] = [self.ws]
        return 200, 0, room

    def upload(self, method, headers, raw):
        require(method == "POST" and headers["Content-Type"] == "image/png", "wrong file format")
        require(self.file_token and headers.get_all("Authorization") == [self.file_token],
                "expected a file token, not account authorization")
        require(not any(k.lower().startswith("x-param-") or k.lower() in ("cookie", "x-csrf-token")
                        for k in headers), "account information sent to file service")
        require(raw.startswith(b"\x89PNG\r\n\x1a\n"), "not a raw PNG upload")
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


def write_mapping_options(root, contract):
    """Write the independent expected ConnectOptions bytes for the fixture."""
    if contract != "netease":
        return
    profile = netease_profile()
    device = b"client"
    version = profile["version"].encode()
    attachment = (b"\x04\x08\x09\x40" + bytes([profile["controller_platform"]])
                  + b"\x4a" + bytes([len(device)]) + device
                  + b"\x50\x01\x62" + bytes([len(version)]) + version)
    (root / "mapping-options.bin").write_bytes(attachment)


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


def login(command, accounts, denied=False, override=None, environment=None):
    """The CLI should render QR modules on its controlling TTY, not stdout/stderr."""
    helper = ("import os,sys,termios,fcntl;fcntl.ioctl(0,termios.TIOCSCTTY,0);"
              "os.execv(sys.argv[1], sys.argv[1:])")
    accounts.confirm.clear()
    master, slave = pty.openpty()
    with contextlib.ExitStack() as stack:
        stack.callback(os.close, master)
        try:
            env = dict(os.environ if environment is None else environment)
            if override is not None:
                env["UU_SIGN_KEY"] = override
            proc = subprocess.Popen([sys.executable, "-IB", "-c", helper, *command], env=env,
                                    start_new_session=True, stdin=slave, stdout=subprocess.PIPE,
                                    stderr=subprocess.PIPE)
        finally:
            os.close(slave)
        stack.callback(stop, proc)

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


class TrackedBinary(Binary):
    def setup(self):
        self.server.requests.append(self.client_address)


class DirectRun(Run):
    def command(self, role, action):
        if self.accounts.issuer_fixture and action in ("login", "devices"):
            return [self.bin / ("uu-" + role), action]
        return super().command(role, action)

    def account_path(self, role):
        if self.accounts.issuer_fixture:
            return self.base / ".local/state/uu-transport" / (role + ".account.json")
        return self.base / (role + ".json")

    def bare_status(self, role):
        # A CWD change must neither lose a user's identity nor implicitly
        # select a service instance or read a file in that directory.
        cmd = [self.bin / ("uu-" + role), "status"]
        return json.loads(subprocess.check_output(cmd,cwd=self.base,timeout=TIMEOUT))

    def start(self, role):
        return self.launch(role, self.command(role, "run"), start_new_session=True)

    def online(self):
        def published():
            return (self.base / "online-1").exists() and self.status("host").get("signaling") == "online"
        wait_until(published, "host room_info acknowledged")
        status = self.status("host")
        require(status["identity"] == "authorized" and status["session"] == "waiting_peer"
                and not status["listeners"], "publication is not a data session")

    def config(self, role, base, target, binary, key=None):
        local = (f'state_file="{role}.json"\ndevice_name="{role}"\napi_ca="ca.pem"\n'
                 if not self.accounts.issuer_fixture else "")
        cfg = (f'[identity]\nprofile="{role}"\n[identity.direct]\n'
               + (f'api_base="{base}"\n' if base else "") +
               local
               + (f'sign_key="{key}"\n' if key else "") +
               '[session]\nloopback_only=true\nsignaling_ca="ca.pem"\n')
        if self.mode == "tls":
            cfg += 'turn_ca="turn-ca.pem"\n'
        if role == "host":
            cfg += (f'[services.tunnel]\ntarget="{LO}:{target}"\n'
                    f'[services.binary]\ntarget="{LO}:{binary}"\n')
        else:
            port = 40512 if self.tunnel else 0
            cfg += ('device="host"\n'
                    f'[[mapping]]\nservice="tunnel"\nlisten="{LO}:{port}"\n'
                    f'[[mapping]]\nservice="binary"\nlisten="{LO}:0"\n')
        (self.base / (role + ".toml")).write_text(cfg)

    def reject_noninteractive(self, role):
        requests = self.accounts.count["requests"]
        login = subprocess.run(self.command(role, "login"), start_new_session=True,
                               stdin=subprocess.DEVNULL, capture_output=True, timeout=TIMEOUT)
        require(login.returncode != 0 and b"controlling terminal" in login.stderr,
                "login without a controlling TTY must be refused")
        require(self.accounts.count["requests"] == requests, "noninteractive login reached HTTPS")

    def check_state(self, role, wrong_key=None):
        state = self.account_path(role).read_text()
        keys = (self.accounts.key, self.accounts.client_key, wrong_key)
        require("sign_key" not in state and all(k not in state for k in keys if k),
                "signing key was persisted in account state")

    @contextlib.contextmanager
    def interrupted(self):
        """Invalidate a session with an actual, unfinished upload on both peers."""
        baseline = self.status("host")["streams"]["bytes_received"]
        upload = secrets.token_bytes(128)
        with socket.create_connection((LO, self.binary_port), TIMEOUT) as conn:
            require(conn.recv(5, socket.MSG_WAITALL) == b"hello", "missing target banner")
            conn.sendall(upload)
            wait_until(lambda: self.status("host")["streams"]["bytes_received"]
                       >= baseline + len(upload), "upload did not reach host")
            require(self.status("client")["streams"]["active"] == 1, "no live stream")
            yield
            try:
                require(not conn.recv(32), "old stream returned data after invalidation")
            except ConnectionResetError:
                pass

    def expire_gathering(self, blocked):
        # Both endpoints have begun gathering, but neither can acquire a
        # relay candidate. Account expiry must win over the setup deadline.
        blocked.settimeout(4)
        sources = set()
        started = time.monotonic()
        while len(sources) < 2:
            require(time.monotonic() - started < 5, "not gathering on both endpoints")
            sources.add(blocked.recvfrom(8192)[1])
        for role in ("host", "client"):
            require(self.status(role)["session"] == "negotiating", "not in ICE setup")
        (self.base / "expire-host").touch()
        wait_until(lambda: self.status("host").get("session") == "waiting_login",
                   "expired account masked by ICE setup")
        require(time.monotonic() - started < 5, "waited for relay timeout after account expiry")
        stop(self.client)
        stop(self.host)
        require(self.accounts.count["room/create"] == 2 and not self.accounts.errors,
                "reused a revoked account")
        require(self.cli("host","status")["identity"] == "expired", "lost early expiry")
        require(not list(self.base.glob("*.status.*")), "status artifacts left behind")
        return {"passed":True, "revoked_while_gathering":True}

    def verify_direct(self, origin, binary, options):
        default_only, trickle_only = options.default_only, options.trickle_only
        packaged, decode_qr = options.expect_packaged_default, options.decode_qr
        if trickle_only:
            (self.base / "trickle-only").touch()
        write_mapping_options(self.base, options.contract)
        args = [self.bin / "examples/direct-fixture", self.base]
        if options.expire_gathering:
            blocked = self.stack.enter_context(socket.socket(socket.AF_INET,socket.SOCK_DGRAM))
            blocked.bind((LO,0))
            url = f"turn:{LO}:{blocked.getsockname()[1]}?transport=udp"
            ice = self.base / "pending.json"
            ice.write_text(json.dumps({"iceServers":[{"urls":[url],"username":"test","credential":"test"}],
                                      "force_relay":True}))
            args.append(ice)
        elif self.mode != "direct":
            self.launch("turn", [self.bin / "examples/relay-fixture", self.base, self.mode],
                        b'"ready":true')
            args.append(self.base / "ice.json")
        self.coordinator = self.launch("fixture", args, b'"ready":true')
        # Run.launch has consumed the readiness record; the HTTP verifier needs only the public URL.
        accounts = Accounts(self.base, (self.base / "wss.url").read_text(), packaged, decode_qr,
                            options.issuer_fixture, options.contract)
        accounts.retry_card = options.retry_card
        if not default_only:
            accounts.client_key = secrets.token_hex(32)
        self.accounts = accounts
        endpoint = accounts.start(self.stack)
        if packaged:
            require(endpoint == "https://127.0.0.1:18443", "unexpected package test issuer")
            endpoint = None
        token = secrets.token_urlsafe(32)
        if self.tunnel:
            self.node("server", token)
        for role in ("host", "client"):
            override = role == "client" and not default_only
            key = secrets.token_hex(32) if override else None
            if accounts.issuer_fixture:
                require(self.bare_status(role) == {"role":role, "identity":"login_required"},
                        "default role inherited another login")
                require(not self.account_path(role).exists(), "status created a device record")
            self.config(role, endpoint, 39821 if self.tunnel else origin.server_port,
                        binary.server_address[1], key)
            require(self.cli(role, "check-config") == {"role":role, "valid":True}, "invalid config")
            self.reject_noninteractive(role)
            if override:
                login(self.command(role, "login"), accounts, denied=True)
                require(accounts.count["rejected"] == 1, "bad signature not sent to HTTPS verifier")
            login(self.command(role, "login"), accounts, override=accounts.client_key if override else None)
            if override:
                self.config(role, endpoint, 39821 if self.tunnel else origin.server_port,
                            binary.server_address[1], accounts.client_key)
            require(self.cli(role, "status")["identity"] == "authorized", "login not persisted")
            if accounts.issuer_fixture:
                require(self.bare_status(role) == {"role":role, "identity":"authorized"},
                        "standalone login and configured instance use different accounts")
            self.check_state(role, key)
        notice = (Path(__file__).resolve().parent.parent / CARD_IMAGE).read_bytes()
        require(accounts.count[CARD_TOKEN] == accounts.count["upload"] == accounts.count[CARD_REPORT] == 1
                and accounts.card_image == notice and bool(accounts.wallpaper) != options.retry_card,
                "host login did not publish the exact notice or client also published")
        require(self.cli("client","devices") == [{"id":"host", "online":False}],
                "offline host advertised as online")
        self.host = self.start("host")
        self.online()
        if options.retry_card:
            require(accounts.upload_pending.wait(4), "failed report suppressed a retry")
        env = dict(os.environ) if default_only else dict(os.environ, UU_SIGN_KEY="")
        devices = subprocess.check_output(self.command("client","devices"), env=env, timeout=TIMEOUT)
        require(json.loads(devices) == [{"id":"host", "online":True}], "wrong devices")
        self.client = self.start("client")
        if options.expire_gathering:
            return self.expire_gathering(blocked)
        self.connected()
        if self.tunnel:
            self.node("client",token)
        path = request(origin, self.http_port)
        exchange(self.binary_port, 128*1024)
        if options.retry_card:
            accounts.release_upload.set()
            wait_until(lambda: accounts.wallpaper, "host did not finish updating its device card")
        self.drain()
        for event in ("peer-host.answer","peer-client.offer","peer-host.candidate","peer-client.candidate"):
            require((self.base / event).exists(), "missing SOAC " + event)
        if trickle_only:
            require((self.base / "early-offer-candidate").exists(), "trickle-only mode skipped")
        require(accounts.count["room/create"] == 2 and accounts.count["room/join/by_device/host"] == 1,
                "unexpected room lifecycle")
        with self.interrupted():
            (self.base / "leave").touch()
            self.connected(self.generation)
        self.drain()
        second = request(origin, self.http_port)
        exchange(self.binary_port, 12345)
        self.drain()
        require(origin.requests == [path, second] and len(binary.requests) == 3,
                "old application traffic replayed after room departure")
        require(accounts.count["room/create"] == 3 and accounts.count["room/join/by_device/host"] == 2,
                "no fresh grants after room departure")
        require(accounts.count[accounts.registration_op] == 2 and accounts.count["login/by_qrcode"] == 2,
                "unexpected account or registration count")
        # A separate CLI command invalidates the account while run is still connected.
        with self.interrupted():
            accounts.expire = True
            expired = subprocess.run(self.command("client","devices"), timeout=TIMEOUT, capture_output=True)
            require(expired.returncode != 0 and accounts.count["device/list"] == 3,
                    "expired session accepted or not checked")
            wait_until(lambda: self.status("client").get("session") == "waiting_login",
                       "revocation did not stop active client")
        stopped = self.status("client")
        require(stopped["listeners"] == [], "listeners survived revocation")
        require(all(stopped["streams"][k] == 0 for k in ("active", "connecting", "draining")),
                "streams survived revocation")
        require(len(binary.requests) == 4, "unexpected target connection count")
        try:
            socket.create_connection((LO, self.binary_port), timeout=3).close()
        except ConnectionRefusedError:
            pass
        else:
            raise AssertionError("revoked client still listening")
        stop(self.client)
        stop(self.host)
        require(self.client.returncode == 0 and self.host.returncode == 0, "unclean peer exit")
        require(self.cli("client","status")["identity"] == "expired", "expiry was not persistent")
        self.check_state("client")
        attempts = 2 if options.retry_card else 1
        require(accounts.count[CARD_TOKEN] == accounts.count["upload"] == accounts.count[CARD_REPORT] == attempts
                and accounts.card_image == notice and accounts.wallpaper == accounts.image_url,
                "missing or repeated card publication across sessions")
        for record in [self.account_path("host"), self.account_path("client"), *map(Path, self.logs.values())]:
            content = record.read_bytes()
            require(accounts.file_token.encode() not in content and accounts.wallpaper.encode() not in content,
                    "file token or image URL leaked")
        require(not accounts.errors and accounts.count["rejected"] == int(not default_only),
                "HTTPS contract mismatches")
        require(not list(self.base.glob("*.status.*")), "status artifacts left behind")
        return {"passed":True, "path":self.mode, "route":self.route, "contract":accounts.contract,
                "four_process":bool(self.tunnel), "request":path,
                "recovered":second, "origin":origin.instance, "port":self.http_port,
                "origin_port":origin.server_port, "qr_decoded":decode_qr,
                "registered":len(accounts.installs), "reauthorization_required":True,
                "default_only":default_only, "trickle_only":trickle_only,
                "packaged_default":packaged, "configless_login":bool(accounts.issuer_fixture),
                "no_tty_offline":True, "account_excludes_sign_key":True,
                "host_online":True, "room_retry":True, "room_rejoined":True, "card_attempts":attempts,
                "revocation_closed_listener":True, "revocation_closed_stream":True}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", type=Path)
    parser.add_argument("--mode", choices=["direct","udp","tcp","tls"], default="direct")
    parser.add_argument("--tunnel",type=Path)
    parser.add_argument("--native-loopback", action="store_true")
    parser.add_argument("--default-only", action="store_true")
    parser.add_argument("--issuer-fixture", type=Path,
                        help="synthetic HTTPS server directory for a build with bundled test root")
    parser.add_argument("--expect-packaged-default", action="store_true",
                        help="expect a test build with a fixed https://127.0.0.1:18443 issuer "
                             "and the selected contract's packaged signing value")
    parser.add_argument("--trickle-only", action="store_true")
    parser.add_argument("--retry-card", action="store_true",
                        help="fail the initial card report, then pause its retry during TCP forwarding")
    parser.add_argument("--expire-gathering", action="store_true",
                        help="revoke the host during a blocked synthetic relay allocation")
    parser.add_argument("--decode-qr", action="store_true",
                        help="require zbarimg to decode each complete terminal QR before confirmation")
    parser.add_argument("--contract", choices=["loopback", "netease"], default="loopback",
                        help="expected application contract in the built binary")
    args = parser.parse_args()
    if args.expect_packaged_default and not args.default_only:
        parser.error("--expect-packaged-default requires --default-only")
    if args.issuer_fixture and not args.expect_packaged_default:
        parser.error("--issuer-fixture requires --expect-packaged-default")
    if args.expire_gathering and (args.mode != "direct" or args.tunnel or args.trickle_only
                                  or args.native_loopback or args.retry_card):
        parser.error("--expire-gathering requires isolated Linux without a tunnel or other routing options")
    if args.native_loopback:
        require(sys.platform == "darwin" and not args.tunnel, "Mac Rust-only loopback check")
    else:
        require(sys.platform == "linux" and {n for _, n in socket.if_nameindex()} == {"lo"},
                "use an isolated Linux namespace")
    args.tunnel = args.tunnel.resolve() if args.tunnel else None
    for key in list(os.environ):
        if key.startswith(("UU_", "TUNNEL_")) or key == "XDG_STATE_HOME":
            del os.environ[key]
    with tempfile.TemporaryDirectory(prefix="uu-direct-",dir="/tmp") as name, \
            contextlib.ExitStack() as stack, \
            serve(http.server.ThreadingHTTPServer,8080 if args.tunnel else 0,Origin) as origin, \
            serve(socketserver.ThreadingTCPServer,0,TrackedBinary) as binary:
        suite = DirectRun(Path(name),args.binaries,args.mode,stack,args.tunnel)
        os.environ.update(HOME=name, TUNNEL_STATE_DIR=name + "/state", TUNNEL_ENV=name + "/unused")
        try:
            result = suite.verify_direct(origin,binary,args)
        except Exception:
            if hasattr(suite,"accounts"):
                print("HTTPS:",suite.accounts.count,suite.accounts.errors,file=sys.stderr)
            for key, file in suite.logs.items():
                print(key,Path(file).read_text()[-800:],file=sys.stderr)
            raise
    print(json.dumps(result))


if __name__ == "__main__":
    main()
