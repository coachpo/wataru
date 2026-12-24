"""TwinFerry core over uu-client and uu-host: four real processes and their supervisor.

application -> client.js -> uu-client <-> uu-host -> server.js -> target

TCP uses desktop.js exactly as the console does. Packet tests drive the
authenticated packet client through the real loopback mapping.
The account service, signaling rooms and optional TURN relay are local fixtures.
"""
import argparse
import contextlib
import http.server
import importlib.util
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
from lab import Client, Lab, Target, everything, exactly, isolated, pattern, reset


REPOSITORY = Path(__file__).resolve().parents[3]
CORE = REPOSITORY / "core"


def copy_runtime(root):
    """Keep process ownership scoped to this test, without copying runtime state."""
    runtime = root / "core"
    runtime.mkdir()
    for name in ("client.js", "server.js", "desktop.js", "daemon.js", "package.json"):
        shutil.copyfile(CORE / name, runtime / name)
    for subtree in ("core/src", "networking", "rules"):
        for source in (REPOSITORY / subtree).rglob("*"):
            if source.suffix in {".js", ".json"} and source.is_file():
                output = root / source.relative_to(REPOSITORY)
                output.parent.mkdir(exist_ok=True, parents=True)
                shutil.copyfile(source, output)
    return runtime


class Bridge:
    """desktop.js, spoken to over its pipes like the console does."""

    def __init__(self, stack, node, tunnel, state):
        self.process = subprocess.Popen([node, tunnel / "desktop.js", "--state-dir", state],
                                        env={"PATH": f"{node.parent}:/usr/bin:/bin", "LANG": "C.UTF-8"},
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

    def __init__(self, address=LO):
        self.seen = []
        self.release = threading.Event()
        self.truncate = threading.Event()
        self.address_family = socket.AF_INET6 if ":" in address else socket.AF_INET
        super().__init__((address, 0), Page)


class Page(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def do_GET(self):
        path = "/" + self.path.split("://", 1)[-1].partition("/")[2]
        self.server.seen.append(path)
        kind, _, size = path[1:].partition("/")
        body = pattern(int(size)) if kind == "bytes" else path.encode()
        self.send_response(503 if kind == "unavailable" else 200)
        self.send_header("Content-Length", str(len(body) + (kind in ("hold", "cut"))))
        self.end_headers()
        self.wfile.write(body)
        if kind == "hold":
            self.server.release.wait(60)
            with contextlib.suppress(OSError):
                self.wfile.write(b".")
        elif kind == "cut":
            self.server.truncate.wait(TIMEOUT)
            self.close_connection = True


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
        self.tun_helper = args.tun_helper
        self.quic = args.quic
        # Pin every subprocess to the same executable even if /usr/local/bin
        # also contains another Node installation.
        self.node = Path(shutil.which("node")).resolve(strict=True)
        self.runtime = subprocess.check_output([self.node, "--version"], text=True).strip()
        # Only the program and its public test certificates; no user files.
        self.tunnel = copy_runtime(root)
        fixtures = CORE / "test/fixtures"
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
        # Only the loopback build loads client.toml. Exercise the binary exactly
        # as the console launches it, without a shell or extra command options.
        self.helper = args.client.resolve(strict=True)
        shutil.copyfile(self.lab.config, self.uu / "client.toml")
        shutil.copyfile(root / "ca.pem", self.uu / "ca.pem")
        if args.route == "tls":
            shutil.copyfile(root / "turn-ca.pem", self.uu / "turn-ca.pem")
        self.bridge = Bridge(stack, self.node, self.tunnel, self.state)
        self.revision = 0

    def abandon(self):
        """A failed check leaves the service running, just as a closed console does."""
        for line in processes(self.root):
            if "supervisor.js" in line:
                os.kill(int(line.split()[0]), signal.SIGTERM)
        wait_until(lambda: not processes(self.root), "the service to end")

    def start_exit(self, *options, port=None):
        """A real exit with this identity, on the UU target port or an alternate route."""
        port = self.exit_port if port is None else port
        with self.server_log.open("ab") as log:
            service = subprocess.Popen(
                [self.node, "server.js", "--host", LO, "--port", str(port), "--token-file", self.token,
                 "--cert-file", self.root / "tls-server.pem", "--key-file", self.root / "tls-server-key.pem",
                 *options], cwd=self.tunnel, stdin=subprocess.DEVNULL, stdout=log, stderr=log,
                env={"PATH": "/usr/bin:/bin"})
        self.stack.callback(stop, service)
        if port == self.exit_port:
            self.exit = service

        def listening():
            with contextlib.suppress(OSError), socket.create_connection((LO, port), 1):
                return True
        wait_until(listening, "server.js: " + self.server_log.read_text()[-300:])
        return service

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
        return self.until(lambda s: s.get("transport", {}).get("session") == "connected"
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


def owns_connection(pid, target_port, version=6):
    """Attribute an established target socket to one of this lab's Linux processes."""
    table = "/proc/net/tcp6" if version == 6 else "/proc/net/tcp"
    records = (line.split() for line in Path(table).read_text().splitlines()[1:])
    sockets = {f"socket:[{row[9]}]" for row in records
               if row[3] == "01" and int(row[2].split(":")[1], 16) == target_port}
    for descriptor in Path(f"/proc/{pid}/fd").iterdir():
        with contextlib.suppress(FileNotFoundError):
            if os.readlink(descriptor) in sockets:
                return True
    return False


def managed(joint, stack):
    """Verify policy and failover against actual socket ownership, not logs alone."""
    site = stack.enter_context(Site("::1"))
    threading.Thread(target=site.serve_forever, daemon=True).start()
    stack.callback(site.shutdown)
    stack.callback(site.release.set)
    stack.callback(site.truncate.set)
    web = site.server_address[1]
    primary = joint.start_exit()
    with socket.create_server((LO, 0)) as spare:
        backup_port = spare.getsockname()[1]
    backup = joint.start_exit(port=backup_port)
    joint.lab.start_host()
    joint.sign_in()
    # Docker's two names for ::1 model a shared address without any external DNS.
    # Only the name is present in a SOCKS5h request. Neither is the reserved "localhost".
    proxied, local = "ip6-localhost", "ip6-loopback"
    rules = [{"id": "proxy-name", "type": "domain", "value": proxied, "action": "proxy"},
             {"id": "local-name", "type": "domain", "value": local, "action": "direct"}]
    config = joint.config()
    identity = {key: config[key] for key in ("caFile", "tokenFile", "serverName")}
    routes = [{"id": "uu", "kind": "uu", "endpointID": "exit", **identity, "uu": config["uu"]},
              {"id": "spare", "kind": "tcp", "endpointID": "exit", **identity,
               "dialHost": LO, "dialPort": backup_port}]
    profile = dict(uu=None, endpointID="exit", selectedRouteID="uu", routes=routes, capture={"mode": "manual"},
                   policy={"mode": "smart", "rules": rules}, networkID="wifi/test",
                   routePolicies={"ethernet": "locked"})
    first = joint.start(routePolicy="preferUU", **profile)
    port = first["boundPort"]
    joint.connected()

    def open_path(route):
        name = local if route is None else proxied
        socket_ = socks(port, name, web)
        owner = {"uu": primary.pid, "spare": backup.pid, None: first["childPID"]}[route]
        require(owns_connection(owner, web), f"wrong socket owner for {route or 'direct'}")
        summary = joint.until(lambda s: any(r["host"] == name for r in s["metrics"]["tunnels"]), "active route")
        row, = [r for r in summary["metrics"]["tunnels"] if r["host"] == name]
        require(row["action"] == ("proxy" if route else "direct") and row.get("routeID") == route, row)
        require(row["ruleID"] == ("proxy-name" if route else "local-name") and row["reason"], row)
        require(not route or row["endpointID"] == "exit", row)
        require("outside" not in summary.get("transport", {}) and
                not any("outside" in r for r in summary["metrics"]["routes"]), "private route hints in snapshot")
        require(summary["runID"] == first["runID"] and summary["boundPort"] == port, "local entry restarted")
        return socket_

    def visit(path, route):
        with open_path(route) as connection:
            require(fetch(connection, path) == (200, path.encode()), path)
        joint.until(lambda s: not s["metrics"]["tunnels"], "request to drain")

    visit("/direct", None)
    authority = f"{proxied}:{web}"
    with socket.create_connection((LO, port), TIMEOUT) as application:
        require(fetch(application, f"http://{authority}/unavailable", authority) == (503, b"/unavailable"),
                "HTTP error replaced or retried")
    # A target that closed cleanly in the middle of its declared body still
    # failed. Wait for the application to receive the prefix before cutting it.
    with socket.create_connection((LO, port), TIMEOUT) as application:
        application.sendall(f"GET http://{authority}/cut/once HTTP/1.1\r\nHost: {authority}\r\n\r\n".encode())
        response = b""
        while b"/cut/once" not in response:
            block = application.recv(4096)
            require(block, "no response prefix before target EOF")
            response += block
        require(owns_connection(primary.pid, web), "HTTP error caused an unrelated route change")
        site.truncate.set()
        reset(application)
    joint.until(lambda s: any(e["kind"] == "tunnel.interrupted" and e.get("code") == "ERR_INCOMPLETE_RESPONSE"
                              for e in s["events"]), "truncated HTTP response reported as a failure")
    visit("/primary", "uu")
    held = open_path("uu")
    held.sendall(b"GET /hold/once HTTP/1.1\r\nHost: site\r\nConnection: close\r\n\r\n")
    response = b""
    while b"/hold/once" not in response:
        part = held.recv(4096)
        require(part, "held request ended early")
        response += part
    joint.lab.kill_host()
    reset(held)
    joint.until(lambda s: s["transport"]["session"] == "reconnecting" and not s["metrics"]["tunnels"],
                "loss of UU without migration of the old request")
    visit("/backup", "spare")
    joint.lab.start_host()
    joint.connected(1)
    visit("/recovered", "uu")
    helper = next(int(p.split()[0]) for p in processes(joint.uu) if " run " in p)
    os.kill(helper, signal.SIGKILL)
    joint.until(lambda s: not s.get("transport"), "UU helper exit")
    visit("/replacement", "spare")
    joint.connected()
    visit("/replaced", "uu")
    joint.bridge.expect("networkChanged", expected=joint.snapshot(), networkID="ethernet/test")
    summary = joint.snapshot()
    require(summary["metrics"]["routePolicy"] == "locked" and summary["metrics"]["networkID"] == "ethernet/test",
            "network policy was not re-evaluated")
    visit("/network", "uu")
    joint.halt()

    # A fixed target is a Linux address even under the global direct policy.
    raw = Target().start(stack)
    stack.callback(raw.release.set)
    fixed = joint.start(routePolicy="locked", fixedTarget=f"{LO}:{raw.port}",
                        **{**profile, "policy": {"mode": "direct"}})
    joint.connected()
    with socket.create_connection((LO, fixed["boundPort"]), TIMEOUT) as connection:
        connection.sendall(b"hold fixed\n")
        require(exactly(connection, 5) == b"held\n", "fixed target")
        require(owns_connection(primary.pid, raw.port, version=4), "fixed target did not use the Linux exit")
        raw.release.set()
        require(everything(connection) == b"released\n", "fixed target did not drain")
    joint.halt()

    joint.lab.kill_host()
    locked = joint.start(routePolicy="locked", connectTimeoutMs=4000, **profile)
    try:
        unexpected = socks(locked["boundPort"], proxied, web)
    except ConnectionRefusedError:
        pass
    else:
        unexpected.close()
        raise AssertionError("a locked, unavailable UU route silently fell back")
    joint.halt()
    require(site.seen == ["/direct", "/unavailable", "/cut/once", "/primary", "/hold/once", "/backup", "/recovered",
                          "/replacement", "/replaced", "/network"], site.seen)


def packet_command(joint, port, request):
    script = Path(__file__).resolve().with_name("packet-peer.js")
    return [joint.node, script, str(port), joint.ca, joint.token, json.dumps(request)]


@contextlib.contextmanager
def packet_session(joint, port, **request):
    with contextlib.ExitStack() as stack:
        peer, app = socket.socketpair()
        stack.enter_context(peer)
        stack.enter_context(app)
        app.settimeout(TIMEOUT)
        node = subprocess.Popen(packet_command(joint, port, request),
                                cwd=joint.tunnel, stdin=peer, stdout=peer, env=joint.lab.bare)
        stack.callback(stop, node)
        peer.close()
        yield app
        app.shutdown(socket.SHUT_WR)
        require(node.wait(10) == 0, "packet client failed")


def frame(payload):
    return struct.pack("!H", len(payload)) + payload


def receive(stream):
    return exactly(stream, struct.unpack("!H", exactly(stream, 2))[0])


def cancel_packet(joint, client, port, **request):
    """The UU protocol does not carry TCP FIN, so check both endpoints after CANCEL."""
    for mode in ("destroy", "abort"):
        command = packet_command(joint, port, {**request, "cancel": mode})
        subprocess.run(command, cwd=joint.tunnel, env=joint.lab.bare, timeout=TIMEOUT, check=True)
        client.idle()
        wait_until(lambda: not joint.lab.host_status()["streams"]["active"], "host streams to close")
        if request["kind"] == "ip":
            wait_until(lambda: not Path("/sys/class/net/twinferry0").exists(), "cancelled TUN to close")


def quic(joint, client, port):
    """Re-use the network lab's actual QUIC peers, targeting this UU listener."""
    before = client.current()["streams"]
    command = [joint.node, REPOSITORY / "tests/network/quic.js", str(port), "--token-file", joint.token]
    if joint.tun_helper:
        command.append("--ip")
    result = subprocess.run(command, env=joint.lab.bare, check=True, stdout=subprocess.PIPE,
                            timeout=480, text=True)
    reports = [json.loads(line) for line in result.stdout.splitlines()]
    kinds = ("udp", "ip") if joint.tun_helper else ("udp",)
    require([(r["kind"], r["version"]) for r in reports] == [(k, v) for k in kinds for v in (4, 6)],
            "missing QUIC result")
    total = sum(r["quic"]["bytes"] + r.get("tcp", {}).get("bytes", 0) for r in reports)
    after = client.current()["streams"]
    for counter in ("bytes_sent", "bytes_received"):
        require(after[counter] - before[counter] > total, "QUIC traffic did not traverse the UU mapping")
    print(result.stdout, end="")


def packets(joint, stack):
    """UDP and IP are business protocols inside the mapping, not TURN choices."""
    options = ["--udp", "1"]
    if joint.tun_helper:
        options.extend(["--tun-helper", joint.tun_helper.resolve(strict=True), "--mtu", "1280"])
    joint.start_exit(*options)
    joint.lab.start_host()
    joint.sign_in()
    client = Client(joint.lab, "--device", "host", "--target", f"{LO}:{joint.exit_port}", directory=joint.uu)
    session = client.connected()
    require(session["route"] == joint.lab.route, session)
    port = int(session["listen"].rpartition(":")[2])
    for family, address in ((socket.AF_INET, LO), (socket.AF_INET6, "::1")):
        with socket.socket(family, socket.SOCK_DGRAM) as target:
            target.bind((address, 0))
            target.settimeout(TIMEOUT)
            endpoint = {"host": address, "port": target.getsockname()[1]}
            with packet_session(joint, port, kind="udp", target=endpoint) as app:
                # Empty, tiny, QUIC-sized, and larger than a single UU DATA message.
                data = [secrets.token_bytes(n) for n in (0, 1, 1200, 32769)]
                wire = b"".join(map(frame, data))
                app.sendall(wire[:1])
                app.sendall(wire[1:])
                for payload in data:
                    received, sender = target.recvfrom(65535)
                    require(received == payload, f"UDP boundary or data at {address}")
                    target.sendto(received, sender)
                    require(receive(app) == payload, f"UDP response at {address}")
            if family == socket.AF_INET:
                cancel_packet(joint, client, port, kind="udp", target=endpoint)
    if joint.tun_helper:
        spec = importlib.util.spec_from_file_location("echo", REPOSITORY / "tests/network/linux-echo.py")
        echo = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(echo)
        with packet_session(joint, port, kind="ip", mtu=1280) as app:
            for version, size in ((4, 1252), (6, 1232)):
                data = secrets.token_bytes(size)
                packet = echo.request(version, data)
                require(len(packet) == 1280, "not at the negotiated MTU")
                app.sendall(frame(packet))
                echo.verify(receive(app), version, data)
                require(Path("/sys/class/net/twinferry0").exists(), "no Linux TUN")
        wait_until(lambda: not Path("/sys/class/net/twinferry0").exists(), "the tunnel device to close")
        cancel_packet(joint, client, port, kind="ip", mtu=1280)
    client.idle()
    stats = client.current()["streams"]
    require(min(stats["bytes_sent"], stats["bytes_received"]) > 65536, "datagrams did not cross the UU mapping")
    if joint.quic:
        quic(joint, client, port)
        client.idle()
    require(client.current()["generation"] == session["generation"], "UU replaced the packet session")
    client.finish()
    print("verified UDP4/UDP6" + (" + ICMP4/ICMP6 via Linux TUN" if joint.tun_helper else ""))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    groups = {"proxy": proxy, "recovery": recovery, "packets": packets, "managed": managed}
    parser.add_argument("group", choices=groups)
    parser.add_argument("--host", type=Path, required=True)
    parser.add_argument("--client", type=Path, required=True)
    parser.add_argument("--relay", type=Path)
    parser.add_argument("--tun-helper", type=Path, help="real Linux TUN helper for the packets group")
    parser.add_argument("--quic", action="store_true", help="run aioquic through the mapping as well")
    parser.add_argument("--route", choices=["direct", "udp", "tcp", "tls"], default="direct")
    args = parser.parse_args()
    if (args.tun_helper or args.quic) and (args.group != "packets" or sys.platform != "linux"):
        parser.error("--tun-helper and --quic require the packets group in an isolated Linux container")
    if args.group == "managed" and sys.platform != "linux":
        parser.error("managed requires Linux socket accounting")
    isolated()
    with tempfile.TemporaryDirectory(prefix="uu-") as work, contextlib.ExitStack() as stack:
        joint = Joint(stack, Path(work), args)
        started = time.monotonic()
        groups[args.group](joint, stack)
        require(not joint.lab.accounts.errors and not joint.lab.rooms.errors,
                f"service: {joint.lab.accounts.errors} {joint.lab.rooms.errors}")
        versions = [subprocess.check_output([args.host, "version"], text=True).strip(),
                    f"{joint.node} {joint.runtime}"]
        print(f"PASS {args.group} {args.route} with {', '.join(versions)} in {time.monotonic() - started:.1f}s")


if __name__ == "__main__":
    main()
