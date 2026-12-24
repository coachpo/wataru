"""simple-tunnel over uu-client and uu-host: four real processes and their supervisor.

application -> client.js -> uu-client <-> uu-host -> server.js -> target

The client side runs exactly as the macOS console runs it, through desktop.js.
Only the account service is synthetic.
"""
import argparse
import contextlib
import http.server
import json
import os
from pathlib import Path
import queue
import secrets
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from direct import LO, NAME, OTHER, TIMEOUT, require, stop, wait_until
from lab import Lab, Target, everything, exactly, isolated, pattern, reset


class Bridge:
    """desktop.js, spoken to over its pipes like the console does."""

    def __init__(self, stack, node, tunnel, state):
        self.process = subprocess.Popen([node, tunnel / "desktop.js", "--state-dir", state],
                                        env={"PATH": "/usr/local/bin:/usr/bin:/bin", "LANG": "C.UTF-8"},
                                        stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        stack.callback(self.close)
        self.replies = {}
        self.number = 0
        threading.Thread(target=self.read, daemon=True).start()

    def read(self):
        for line in self.process.stdout:
            packet = json.loads(line)
            self.replies[packet["requestID"]].put(packet)

    def request(self, action, on_progress=None, **fields):
        self.number += 1
        name = f"request-{self.number}"
        inbox = self.replies[name] = queue.Queue()
        self.process.stdin.write(json.dumps({"requestID": name, "action": action, **fields}).encode() + b"\n")
        self.process.stdin.flush()
        while True:
            packet = inbox.get(timeout=100)
            if "progress" not in packet:
                return packet
            if on_progress:
                on_progress(packet["progress"])

    def expect(self, action, **fields):
        packet = self.request(action, **fields)
        require(packet["outcome"] == "succeeded", f"{action}: {packet}")
        return packet["data"]

    def close(self):
        self.process.stdin.close()
        self.process.wait(10)


class Site(http.server.ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self):
        self.seen = []
        self.release = threading.Event()
        super().__init__((LO, 0), Page)


class Page(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def do_GET(self):
        path = "/" + self.path.split("://", 1)[-1].partition("/")[2]
        self.server.seen.append(path)
        kind, _, size = path[1:].partition("/")
        body = pattern(int(size)) if kind == "bytes" else path.encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body) + (kind == "hold")))
        self.end_headers()
        self.wfile.write(body)
        if kind == "hold":
            self.server.release.wait(60)
            with contextlib.suppress(OSError):
                self.wfile.write(b".")


def socks(port, host, target):
    connection = socket.create_connection((LO, port), timeout=TIMEOUT)
    connection.sendall(b"\x05\x01\x00")
    require(exactly(connection, 2) == b"\x05\x00", "SOCKS5 method")
    name = host.encode()
    connection.sendall(b"\x05\x01\x00\x03" + bytes([len(name)]) + name + struct.pack(">H", target))
    reply = exactly(connection, 10)
    if reply[1]:
        connection.close()
        raise ConnectionRefusedError(reply[1])
    return connection


def connect(port, host, target):
    connection = socket.create_connection((LO, port), timeout=TIMEOUT)
    connection.sendall(f"CONNECT {host}:{target} HTTP/1.1\r\nHost: {host}:{target}\r\n\r\n".encode())
    head = b""
    while not head.endswith(b"\r\n\r\n"):
        head += exactly(connection, 1)
    if not head.startswith(b"HTTP/1.1 200"):
        connection.close()
        raise ConnectionRefusedError(head.split(b"\r\n")[0].decode())
    return connection


def fetch(connection, path, host="site"):
    connection.sendall(f"GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n".encode())
    head, _, body = everything(connection).partition(b"\r\n\r\n")
    return int(head.split()[1]), body


class Joint:
    def __init__(self, stack, root, args):
        self.stack = stack
        self.root = root
        stack.callback(self.abandon)
        self.lab = Lab(stack, root, args.host, args.client, args.relay, args.route)
        self.node = shutil.which("node")
        # Only the program and its public test certificates; no user files.
        self.tunnel = root / "tunnel"
        fixtures = args.tunnel / "test/fixtures"
        shutil.copytree(args.tunnel, self.tunnel, ignore=shutil.ignore_patterns("test", "apps", ".*", "*.env"))
        self.ca = root / "tunnel-ca.pem"
        shutil.copyfile(fixtures / "tls-ca.pem", self.ca)
        for name in ("tls-server.pem", "tls-server-key.pem"):
            shutil.copyfile(fixtures / name, root / name)
        self.token = root / "client.token"
        self.token.write_text(secrets.token_urlsafe(32))
        self.server_log = root / "server.log"
        self.exit = None
        # Known before the service runs, and never the one of a real service.
        with socket.create_server((LO, 0)) as spare:
            self.exit_port = spare.getsockname()[1]
        self.state = root / "console state"
        self.uu = self.state / "uu"
        self.uu.mkdir(parents=True, mode=0o700)
        # The packaged helper needs no settings. This build has a test issuer.
        self.helper = root / "uu-client"
        self.helper.write_text(f"#!/bin/sh\nexec '{args.client}' --config '{self.lab.config}' \"$@\"\n")
        self.helper.chmod(0o755)
        self.bridge = Bridge(stack, self.node, self.tunnel, self.state)
        self.revision = 0

    def abandon(self):
        """A failed check leaves the service running, just as a closed console does."""
        for line in processes(self.root):
            if "supervisor.js" in line:
                os.kill(int(line.split()[0]), signal.SIGTERM)
        wait_until(lambda: not processes(self.root), "the service to end")

    def start_exit(self, *options):
        """server.js, unchanged, on the port the host's viewer asks for."""
        with self.server_log.open("ab") as log:
            self.exit = subprocess.Popen(
                [self.node, "server.js", "--host", LO, "--port", str(self.exit_port), "--token-file", self.token,
                 "--cert-file", self.root / "tls-server.pem", "--key-file", self.root / "tls-server-key.pem",
                 *options], cwd=self.tunnel, stdin=subprocess.DEVNULL, stdout=log, stderr=log,
                env={"PATH": "/usr/bin:/bin"})
        self.stack.callback(stop, self.exit)

        def listening():
            with contextlib.suppress(OSError), socket.create_connection((LO, self.exit_port), 1):
                return True
        wait_until(listening, "server.js: " + self.server_log.read_text()[-300:])

    def uu_command(self, command, **fields):
        return self.bridge.request("uu", uu={"command": command, "helper": str(self.helper),
                                             "stateDir": str(self.uu)}, **fields)

    def sign_in(self):
        self.lab.accounts.confirm.clear()

        def confirm(event):
            if event["event"] == "qr":
                self.lab.accounts.confirm.set()
        reply = self.uu_command("login", on_progress=confirm)
        require(reply["outcome"] == "succeeded", reply)

    def config(self, **changes):
        return {"listenHost": LO, "listenPort": 0, "serverName": "localhost", "caFile": str(self.ca),
                "tokenFile": str(self.token), "connectTimeoutMs": 15000, "heartbeatTimeoutMs": 6000,
                "stallTimeoutMs": 300000, "maxConnections": 1024,
                "uu": {"helper": str(self.helper), "stateDir": str(self.uu), "deviceID": "host",
                       "exitHost": LO, "exitPort": self.exit_port}, **changes}

    def start(self, **changes):
        self.revision += 1
        return self.bridge.expect("start", routeID="uu", configRevision=f"v{self.revision}",
                                  config=self.config(**changes))

    def snapshot(self):
        return self.bridge.expect("snapshot")

    def until(self, check, note):
        def ready():
            current = self.snapshot()
            return check(current) and current
        try:
            return wait_until(ready, note)
        except AssertionError as error:
            log = (self.state / "client.log").read_text()[-1500:]
            raise AssertionError(f"{error}: {self.snapshot().get('transport')}\n{log}") from None

    def interrupted(self):
        """What the console says about the last tunnel that was cut off."""
        events = [e for e in self.snapshot()["events"] if e["kind"] == "tunnel.interrupted"]
        return events and (events[-1]["stage"], events[-1]["code"])

    def connected(self, after=0):
        return self.until(lambda s: s["transport"]["session"] == "connected"
                          and s["transport"]["generation"] > after, "UU session")

    def halt(self):
        current = self.snapshot()
        started = time.monotonic()
        require(self.bridge.expect("stop", expected=current)["state"] == "absent", "stop")
        require(time.monotonic() - started < 5, "a child had to be killed")

    def probe(self, *cases):
        items = [{"caseID": protocol, "protocol": protocol, "url": url} for protocol, url in cases]
        mode = {"mode": "fixed", "cases": [{"caseID": "TCP", "protocol": "TCP"}]} if not items else {
            "mode": "full" if len(items) == 3 else "quick", "cases": items}
        reply = self.bridge.expect("probe", expected=self.snapshot(), probe={"probeID": "check", **mode})
        return {r["caseID"]: r for r in reply["results"]}


def processes(root):
    """Command lines of everything running below `root`, except the console's own bridge."""
    running = subprocess.check_output(["ps", "-eww", "-o", "pid=,args="], text=True).splitlines()
    return [line.strip() for line in running
            if str(root) in line and "four_process.py" not in line and "desktop.js" not in line]


def proxy(joint, stack):
    """Every entrance, identity checks, concurrency, slow readers and half closes."""
    site = stack.enter_context(Site())
    threading.Thread(target=site.serve_forever, daemon=True).start()
    stack.callback(site.shutdown)
    web = site.server_address[1]
    raw = Target().start(stack)
    denied = Target().start(stack)
    joint.start_exit()
    joint.lab.start_host()
    joint.sign_in()
    devices = joint.uu_command("devices")["data"]["devices"]
    require(devices == [{"id": "host", "name": NAME, "online": True}, OTHER], devices)
    first = joint.start()
    port = first["boundPort"]
    state = joint.connected()
    require(state["transport"]["route"] == joint.lab.route and state["runID"] == first["runID"], state)

    require(fetch(socks(port, "localhost", web), "/socks") == (200, b"/socks"), "SOCKS5 by name")
    require(fetch(connect(port, LO, web), "/connect") == (200, b"/connect"), "CONNECT")
    plain = socket.create_connection((LO, port), TIMEOUT)
    require(fetch(plain, f"http://{LO}:{web}/plain", f"{LO}:{web}") == (200, b"/plain"), "plain HTTP")
    require(site.seen == ["/socks", "/connect", "/plain"], site.seen)
    # Many at once share the one session.
    failures = []

    def one(index):
        try:
            size = 200_000 + index
            require(fetch(socks(port, LO, web), f"/bytes/{size}")[1] == pattern(size), "body")
        except Exception as error:
            failures.append(repr(error))
    threads = [threading.Thread(target=one, args=(i,)) for i in range(40)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    require(not failures, failures[:3])
    # The application ends its side first. The answer must still arrive whole.
    with socks(port, LO, raw.port) as connection:
        connection.sendall(b"send half 5242880 3\n")
        connection.shutdown(socket.SHUT_WR)
        require(everything(connection) == pattern(5 << 20, 3), "truncated after a half close")
    # Slower than any buffer on the way, across several heartbeats.
    size = 48 << 20
    with socks(port, LO, raw.port) as connection:
        connection.sendall(f"send slow {size} 4\n".encode())
        data = bytearray()
        while block := connection.recv(1 << 20):
            data += block
            time.sleep(0.15)
        require(bytes(data) == pattern(size, 4), "truncated slow response")
    with connect(port, LO, raw.port) as connection:
        connection.sendall(b"sink upload 16777216 0\n" + pattern(16 << 20, 5))
        require(everything(connection) == b"16777216\n", "upload")
    state = joint.snapshot()
    require(state["transport"]["generation"] == 1 and state["runID"] == first["runID"], state["transport"])

    # A credential or identity that does not match reaches no target.
    untouched = stack.enter_context(socket.create_server((LO, 0)))
    untouched.setblocking(False)
    joint.halt()
    wrong = joint.root / "wrong.token"
    wrong.write_text(secrets.token_urlsafe(32))
    for change, stage in (({"serverName": "other.invalid"}, "TCP/TLS"), ({"tokenFile": str(wrong)}, "AUTH")):
        joint.start(**change)
        joint.connected()
        result = joint.probe(("CONNECT", f"https://{LO}:{untouched.getsockname()[1]}/"))["CONNECT"]
        require(result["outcome"] == "failed" and result["stage"] == stage, result)
        joint.halt()
    with contextlib.suppress(BlockingIOError):
        raise AssertionError(f"a rejected client reached the target: {untouched.accept()}")

    # The fixed entrance forwards bytes without a proxy protocol, and the exit
    # may allow a single target whatever its clients ask for.
    stop(joint.exit)
    joint.start_exit("--allow-target", f"{LO}:{raw.port}")
    joint.start(fixedTarget=f"{LO}:{denied.port}")
    joint.connected()
    result = joint.probe()["TCP"]
    require((result["stage"], result.get("resultByte")) == ("OPEN/RESULT", 2) and not denied.requests, result)
    joint.halt()
    port = joint.start(fixedTarget=f"{LO}:{raw.port}")["boundPort"]
    joint.connected()
    require(joint.probe()["TCP"]["outcome"] == "succeeded", "fixed check")
    with socket.create_connection((LO, port), TIMEOUT) as connection:
        connection.sendall(b"echo fixed 5\nfixed")
        require(exactly(connection, 5) == b"fixed", "fixed target")
    joint.halt()


def recovery(joint, stack):
    """Interruptions, expired logins, crashed processes, restarts and a clean end."""
    site = stack.enter_context(Site())
    threading.Thread(target=site.serve_forever, daemon=True).start()
    stack.callback(site.shutdown)
    web = site.server_address[1]
    url = f"http://localhost:{web}"
    joint.lab.start_host()
    joint.sign_in()
    # The service behind the host is not running yet.
    first = joint.start()
    port = first["boundPort"]
    joint.connected()
    result = joint.probe(("CONNECT", "https://localhost:1/"))["CONNECT"]
    require((result["stage"], result["code"], result["retryable"]) == ("UU", "ERR_UU_TARGET_REFUSED", True), result)
    joint.start_exit()

    def works(path):
        require(fetch(socks(port, LO, web), path) == (200, path.encode()), path)

    def hold(name):
        connection = socks(port, LO, web)
        connection.sendall(f"GET /hold/{name} HTTP/1.1\r\nHost: site\r\n\r\n".encode())
        seen = b""
        while f"/hold/{name}".encode() not in seen:
            block = connection.recv(4096)
            require(block, f"held response: {seen}")
            seen += block
        return connection

    works("/one")
    held = hold("lost")
    joint.lab.kill_host()
    reset(held)
    wait_until(lambda: joint.interrupted() == ("UU", "ERR_UU_SESSION_LOST"), "the reason for a lost tunnel")
    lost = joint.until(lambda s: s["transport"]["session"] == "reconnecting", "loss")
    require(lost["runID"] == first["runID"] and lost["transport"]["problem"].startswith("ERR_UU_"), lost["transport"])
    joint.lab.start_host()
    joint.connected(1)
    works("/two")

    # An expired login stops the session. Signing in again brings it back.
    held = hold("expired")
    joint.lab.accounts.expired.add("client")
    joint.lab.rooms.tell("client", "expired", {})
    joint.until(lambda s: s["transport"].get("problem") == "ERR_UU_LOGIN_EXPIRED", "expiry")
    reset(held)
    wait_until(lambda: joint.interrupted() == ("UU", "ERR_UU_LOGIN_EXPIRED"), "the reason for a revoked tunnel")
    result = joint.probe(("CONNECT", "https://localhost:1/"))["CONNECT"]
    require((result["stage"], result["code"], result["retryable"]) == ("UU", "ERR_UU_LOGIN_EXPIRED", False), result)
    joint.lab.accounts.expired.clear()
    joint.sign_in()
    current = joint.connected(2)
    require(current["runID"] == first["runID"], "a login restarted the service")
    works("/three")

    # The client process alone is replaced; the UU session stays.
    subprocess.run(["kill", "-9", str(current["childPID"])], check=True)
    current = joint.until(lambda s: s["state"] == "listening" and s["runID"] != first["runID"], "client restart")
    require(current["transport"]["generation"] == 3, current["transport"])
    port = current["boundPort"]
    works("/four")
    # Without its helper the client starts over on a new endpoint.
    helper = next(int(p.split()[0]) for p in processes(joint.uu) if " run " in p)
    subprocess.run(["kill", "-9", str(helper)], check=True)
    before = current["runID"]
    current = joint.until(lambda s: s["state"] == "listening" and s["runID"] != before
                          and s["transport"]["session"] == "connected", "helper restart")
    port = current["boundPort"]
    works("/five")
    results = joint.probe(("SOCKS5", url + "/s"), ("HTTP", url + "/h"), ("CONNECT", "https://localhost:1/"))
    require(results["SOCKS5"]["outcome"] == results["HTTP"]["outcome"] == "succeeded", results)

    # The console may go away and come back while everything keeps running.
    joint.bridge.close()
    works("/six")
    joint.bridge = Bridge(stack, joint.node, joint.tunnel, joint.state)
    require(joint.snapshot()["runID"] == current["runID"], "the running instance was not found again")
    joint.halt()
    # The supervisor answers just before it ends itself.
    # Neither it nor the client names the state directory on its command line.
    wait_until(lambda: not processes(joint.state) + processes(joint.tunnel), "the processes to end")
    with contextlib.closing(socket.socket()) as probe:
        require(probe.connect_ex((LO, port)) != 0, "the proxy port is still open")
    # A saved login needs no code, and the old port is free again.
    logins = joint.lab.accounts.count["login/by_qrcode"]
    require(joint.start(listenPort=port)["boundPort"] == port, "restart on the same port")
    joint.connected()
    works("/seven")
    require(joint.lab.accounts.count["login/by_qrcode"] == logins, "another login")
    # A changed route is restarted and checked at once. The device is offline
    # until the host has opened its room again, which is no reason to fail.
    joint.halt()
    joint.start(listenPort=port)
    results = joint.probe(("SOCKS5", url + "/s"), ("HTTP", url + "/h"), ("CONNECT", "https://localhost:1/"))
    require(results["SOCKS5"]["outcome"] == results["HTTP"]["outcome"] == "succeeded", results)
    joint.halt()
    paths = [p for p in site.seen if p not in ("/s", "/h")]
    require(paths == ["/one", "/hold/lost", "/two", "/hold/expired", "/three", "/four", "/five", "/six", "/seven"],
            f"repeated or missing requests: {paths}")
    log = (joint.state / "client.log").read_text() + (joint.state / "client.events.ndjson").read_text()
    material = [joint.token.read_text(), "qr.invalid", *(t for pair in joint.lab.accounts.tokens.values() for t in pair)]
    require(not any(secret in log for secret in material), "account or tunnel secrets in a log")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    groups = {"proxy": proxy, "recovery": recovery}
    parser.add_argument("group", choices=groups)
    parser.add_argument("--host", type=Path, required=True)
    parser.add_argument("--client", type=Path, required=True)
    parser.add_argument("--relay", type=Path)
    parser.add_argument("--route", choices=["direct", "udp", "tcp", "tls"], default="direct")
    parser.add_argument("--tunnel", type=Path, required=True, help="simple-tunnel source tree")
    args = parser.parse_args()
    isolated()
    with tempfile.TemporaryDirectory(prefix="uu-") as work, contextlib.ExitStack() as stack:
        joint = Joint(stack, Path(work), args)
        started = time.monotonic()
        groups[args.group](joint, stack)
        require(not joint.lab.accounts.errors and not joint.lab.rooms.errors,
                f"service: {joint.lab.accounts.errors} {joint.lab.rooms.errors}")
        versions = [subprocess.check_output([args.host, "version"], text=True).strip(),
                    "node " + subprocess.check_output([joint.node, "--version"], text=True).strip()]
        print(f"PASS {args.group} {args.route} with {', '.join(versions)} in {time.monotonic() - started:.1f}s")


if __name__ == "__main__":
    main()
