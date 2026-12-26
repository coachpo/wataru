"""Offline end-to-end host test. Use a disposable Linux network namespace only."""
import argparse
import contextlib
import http.server
import json
import os
import re
from pathlib import Path
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading
import urllib.parse

sys.path.insert(0, str(Path(__file__).resolve().parent))
from direct import CARD_REPORT, CARD_TOKEN, OTHER, Accounts, LO, TIMEOUT, login, require, stop, wait_until


class Echo(socketserver.BaseRequestHandler):
    def handle(self):
        self.server.connections.append(self.client_address)
        self.request.settimeout(TIMEOUT)
        while block := self.request.recv(65536):
            self.request.sendall(block)


def serve(stack, server):
    stack.enter_context(server)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    stack.callback(thread.join)
    stack.callback(server.shutdown)
    return server.server_address[1]


def fixture(stack, program, *args):
    child = subprocess.Popen([program, *args], stdout=subprocess.PIPE)
    stack.callback(stop, child)
    ready = json.loads(child.stdout.readline())
    require(ready["ready"], "fixture failed to start")
    return ready


def browser(root, chromium, ws, status, route, count, size, flags, lan, stun, after_drain=None):
    with contextlib.ExitStack() as stack:
        done = threading.Event()
        results = []
        script = Path(__file__).with_name("viewer.js").read_bytes()
        echo = socketserver.ThreadingTCPServer((LO, 0), Echo)
        echo.connections = []
        port = serve(stack, echo)
        refused = stack.enter_context(socket.socket())
        refused.bind((LO, 0))

        class Page(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_GET(self):
                if self.path == "/drained":
                    state = status()
                    ready = (state.get("session") == "connected" and state["route"] == route
                             and all(state["streams"][k] == 0 for k in ("active", "draining", "connecting")))
                    if ready and after_drain:
                        ready = after_drain()
                    reply = json.dumps(ready).encode()
                else:
                    reply = b"<!doctype html><script>" + script + b"</script>"
                self.send_response(200)
                self.send_header("Content-Type", "application/json" if self.path == "/drained" else "text/html")
                self.end_headers()
                self.wfile.write(reply)

            def do_POST(self):
                results.append(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
                self.send_response(204)
                self.end_headers()
                done.set()

        http_port = serve(stack, http.server.ThreadingHTTPServer((LO, 0), Page))
        params = dict(ws=ws, stun=stun, port=port, refused=refused.getsockname()[1], count=count, size=size)
        if lan and count >= 2:
            params["lan"] = lan
        params.update({name: 1 for name in flags})
        url = f"http://{LO}:{http_port}/?" + urllib.parse.urlencode(params)
        profile = stack.enter_context(tempfile.TemporaryDirectory(dir=root))
        child = subprocess.Popen([chromium, "--headless", "--no-first-run",
                                  "--allow-loopback-in-peer-connection",
                                  "--disable-features=WebRtcHideLocalIpsWithMdns",
                                  "--force-webrtc-ip-handling-policy=default",
                                  "--user-data-dir=" + profile, url],
                                 stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        stack.callback(stop, child)
        if not done.wait(timeout=90):
            stop(child)
            raise AssertionError("browser timeout: " + child.stderr.read().decode(errors="replace")[-600:])
        result, = results
        require("error" not in result, "viewer: " + str(result) + " host: " + str(status()))
        if "bad" in flags:
            require(result.get("rejected") and not echo.connections, "fingerprint mismatch passed")
        else:
            require(result["bytes"] == count * size, "short transfer")
            require(len(echo.connections) == count - int("lan" in params), "unexpected TCP connections")
        print(json.dumps({"route": route, "scenario": flags, **result}), flush=True)


def exercise(args, root, stack):
    env = dict(os.environ, XDG_STATE_HOME=str(root / "state"))
    env.pop("WATARU_UU_SIGN_KEY", None)
    examples = args.bin / "examples"
    # Chromium does not advertise host candidates in a network namespace
    # without a default route. A local STUN binding supplies a reachable pair.
    (root / "stun").mkdir()
    stun = fixture(stack, examples / "relay-fixture", root / "stun", "udp")["address"]
    ice = []
    if args.route != "direct":
        fixture(stack, examples / "relay-fixture", root, args.route)
        ice = [root / "ice.json"]
    if args.issuer:
        for name in ("server.pem", "key.pem"):
            (root / name).symlink_to(args.issuer / name)
    room = fixture(stack, examples / "direct-fixture", root, *ice)
    accounts = Accounts(root, room["url"], args.decode_qr, args.issuer, retry_card=args.retry_card)
    issuer = accounts.start(stack)
    host = args.bin / "uu-host"
    settings = []
    if args.issuer:
        bundled = (args.issuer / "application.json").read_bytes()
        require(json.loads(bundled)["issuer"] == {"https": issuer} and bundled in host.read_bytes(),
                "expected the locally generated fixed loopback issuer")
    else:
        config = root / "host.toml"
        config.write_text(f'[identity.direct]\napi_base="{issuer}"\napi_ca="ca.pem"\n'
                          '[session]\nloopback_only=true\nsignaling_ca="ca.pem"\n'
                          + ('turn_ca="turn-ca.pem"\n' if args.route == "tls" else ''))
        settings = ["--config", config]

    def command(*actions):
        return [host, *actions, *settings]

    def cli(action):
        return json.loads(subprocess.check_output(command(action), env=env, timeout=TIMEOUT))

    def status():
        return cli("status")

    def online():
        return status().get("signaling") == "online"

    require(cli("check-config") == {"role": "host", "valid": True}, "configuration")
    require(status()["identity"] == "login_required", "existing test state")
    denied = subprocess.run(command("login"), env=env, capture_output=True,
                            start_new_session=True, timeout=TIMEOUT)
    require(denied.returncode and not accounts.count, "non-tty login contacted issuer")
    login(command("login"), accounts, denied=True, override="wrong-key", environment=env)
    proc = login(command(), accounts, environment=env, foreground=stack)
    wait_until(online, "automatic login and publication")
    require(cli("devices") == [{"id": OTHER["id"], "online": True}], "the other devices of the account")
    account = root / "state/wataru-uu/host.account.json"
    require(account.stat().st_mode & 0o777 == 0o600, "account permissions")
    saved = account.read_bytes()
    receipt = account.with_name(account.name + ".card.sha256")
    route = "p2p" if args.route == "direct" else "relay"
    if args.retry_card:
        require(accounts.upload_pending.wait(4) and accounts.count[CARD_REPORT] == 1
                and not receipt.read_bytes(), "failed card report was cached or not retried")

        def finish_card():
            # Release the file server only after the browser verified a full TCP echo.
            # Keep the room alive until the host persists the acknowledgement.
            accounts.release_upload.set()
            return bool(receipt.read_bytes())

        browser(root, args.chromium, room["browser"], status, route, 1, 32768, [], None, stun,
                after_drain=finish_card)
    require(accounts.wallpaper and re.fullmatch(rb"[0-9a-f]{64}", receipt.read_bytes()),
            "missing card confirmation: " + str(accounts.errors))
    stop(proc)
    require(proc.returncode == 0, "foreground shutdown")
    for record in (saved, receipt.read_bytes(), proc.stdout.read(), proc.stderr.read()):
        require(accounts.file_token.encode() not in record and accounts.wallpaper.encode() not in record,
                "file token or image URL leaked")
    wait_until(lambda: not list(root.glob("online-*")), "old room closed")

    daemon = subprocess.Popen(command("run"), env=env, stdin=subprocess.DEVNULL,
                              start_new_session=True)
    stack.callback(stop, daemon)
    wait_until(online, "headless restart")
    require(saved == account.read_bytes() and accounts.count["login/by_qrcode"] == 1,
            "restart changed device or login")

    def run(count, size, *flags):
        generation = status()["generation"]
        browser(root, args.chromium, room["browser"], status, route, count, size, flags, args.lan, stun)
        if "expire" in flags:
            wait_until(lambda: status()["session"] == "waiting_login", "expiration")
            require(accounts.count["login/by_qrcode"] == 1, "unexpected automatic re-login")
            login(command("login"), accounts, environment=env)
        wait_until(lambda: online() and status()["generation"] > generation, "new room")

    run(5, 4 * 1024 * 1024, "trickle")
    run(1, 200000, "media", "trickle", "expire")
    run(1, 32768, "bad")
    run(1, 131072)
    require(accounts.count[accounts.registration_op] == 1 and not accounts.errors,
            "unexpected registration or HTTPS failure: " + str(accounts.errors))
    stop(daemon)
    require(daemon.returncode == 0, "unclean daemon exit")
    require(not list(account.parent.glob("*.status.*")), "status resources retained")
    attempts = 2 if args.retry_card else 1
    require(accounts.count[CARD_TOKEN] == accounts.count["upload"] == accounts.count[CARD_REPORT] == attempts,
            "unexpected card publication count across rooms, restart or reauthorization")
    print(f"PASS: QR, card ({attempts} uploads), restart, WSS, libwebrtc, transfer, expiry, "
          "fingerprint rejection, reconnect")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("bin", type=Path)
    parser.add_argument("--chromium", required=True)
    parser.add_argument("--route", choices=["direct", "udp", "tcp", "tls"], default="direct")
    parser.add_argument("--issuer", type=Path, help="fixed loopback test issuer, never a production build")
    parser.add_argument("--lan", help="isolated second TCP echo host on port 18081")
    parser.add_argument("--decode-qr", action="store_true")
    parser.add_argument("--retry-card", action="store_true",
                        help="fail the initial card report and hold the retry during TCP forwarding")
    args = parser.parse_args()
    require(set(os.listdir("/sys/class/net")) == {"lo"} or
            (args.issuer and not any(row.split()[1] == "00000000"
                                     for row in Path("/proc/net/route").read_text().splitlines()[1:])),
            "run in an isolated container without a default route")
    with tempfile.TemporaryDirectory(prefix="uu-") as work, contextlib.ExitStack() as stack:
        exercise(args, Path(work), stack)


if __name__ == "__main__":
    main()
