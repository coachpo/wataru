"""Isolated binary contract checks. Uses only synthetic identities and loopback sockets.

Run with Python 3.9+ after cargo build --workspace --bins --examples.
--tunnel requires a disposable Linux network namespace containing only lo.
"""
import argparse
import concurrent.futures
import contextlib
import http.client
import http.server
import json
import os
from pathlib import Path
import secrets
import selectors
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading
import time

LO = "127.0.0.1"
TIMEOUT = 25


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


class Binary(socketserver.BaseRequestHandler):
    def handle(self):
        self.request.settimeout(TIMEOUT)
        try:
            self.request.sendall(b"hello")
            data = bytearray()
            while True:
                block = self.request.recv(65536)
                if not block:
                    break
                data.extend(block)
            self.request.sendall(data + b"done")
        except (ConnectionResetError, BrokenPipeError):
            # Deliberate interruption of a live test stream.
            pass


class Origin(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        self.server.requests.append(self.path)
        body = json.dumps({"instance": self.server.instance, "path": self.path}).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


@contextlib.contextmanager
def serve(cls, port, handler):
    with cls((LO, port), handler) as server:
        server.requests = []
        server.instance = secrets.token_hex(16)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield server
        finally:
            server.shutdown()
            thread.join()


def exchange(port, size):
    with socket.create_connection((LO, port), TIMEOUT) as conn:
        with conn.makefile("rb") as reader:
            require(reader.read(5) == b"hello", "server must speak first")
            data = secrets.token_bytes(size)
            conn.sendall(data)
            conn.shutdown(socket.SHUT_WR)
            require(reader.read() == data + b"done", "truncated, reordered or mixed TCP data")


def request(origin, port, available=True):
    path = "/probe/" + secrets.token_hex(16)
    conn = http.client.HTTPConnection(LO, port, timeout=8)
    try:
        conn.request("GET", path)
        response = conn.getresponse()
        require(available, "unexpected response while path was disabled")
        require(response.status == 200 and json.load(response) ==
                {"instance": origin.instance, "path": path}, "wrong origin response")
    except (ConnectionError, http.client.RemoteDisconnected):
        if available:
            raise
    finally:
        conn.close()
    require(origin.requests.count(path) == int(available), "unexpected Linux origin request count")
    return path


class Run:
    def __init__(self, base, binaries, mode, stack, tunnel):
        self.base = base
        self.bin = binaries.resolve()
        self.stack = stack
        self.mode = mode
        self.route = "p2p" if mode == "direct" else "relay"
        self.tunnel = tunnel
        self.logs = {}

    def launch(self, name, args, wait=None, **options):
        log = self.stack.enter_context((self.base / (name + ".log")).open("ab"))
        self.logs[name] = log.name
        proc = subprocess.Popen(args, stdout=subprocess.PIPE if wait else log,
                                stderr=log, stdin=subprocess.DEVNULL, **options)
        self.stack.callback(stop, proc)
        if wait:
            with selectors.DefaultSelector() as selector:
                selector.register(proc.stdout, selectors.EVENT_READ)
                require(selector.select(TIMEOUT), name + " did not start")
                line = proc.stdout.readline()
                require(wait in line, name + " unexpected startup: " + repr(line))
        return proc

    def fixture(self):
        args = [self.bin / "examples/uu-fixture", self.base]
        if self.mode != "direct":
            args.append(self.base / "ice.json")
        self.coordinator = self.launch("fixture", args, b'"ready":true')

    def setup(self, target, binary):
        if self.mode != "direct":
            self.turn = self.launch("turn", [self.bin / "examples/relay-fixture",
                                             self.base, self.mode], b'"ready":true')
        self.fixture()
        for role in ["host", "client"]:
            settings = (f'[identity]\nprofile="{role}"\nprovider="provider.sock"\n'
                        '[limits]\nstall_timeout_ms=4000\n'
                        '[session]\nloopback_only=true\nsignaling_ca="ca.pem"\n')
            if self.mode == "tls":
                settings += 'turn_ca="turn-ca.pem"\n'
            if role == "host":
                settings += (f'[services.tunnel]\ntarget="{LO}:{target}"\n'
                             f'[services.binary]\ntarget="{LO}:{binary}"\n')
            else:
                port = 40512 if self.tunnel else 0
                settings += ('device="host"\n'
                             f'[[mapping]]\nservice="tunnel"\nlisten="{LO}:{port}"\n'
                             f'[[mapping]]\nservice="binary"\nlisten="{LO}:0"\n')
            (self.base / (role + ".toml")).write_text(settings)
            version = subprocess.check_output([self.bin / ("uu-" + role), "--version"], timeout=4)
            require(version.startswith(("uu-" + role + " ").encode()), "wrong program identity")
            require(self.cli(role, "check-config") == {"role": role, "valid": True}, "config")
            require(self.cli(role, "status")["identity"] == "login_required", "initial identity")
            require(self.cli(role, "login") == {"state": "authorized"}, "login")
        self.host = self.start("host")
        wait_until(lambda: self.cli("client", "devices") == [{"id": "host", "online": True}],
                   "online device discovery")
        self.client = self.start("client")
        self.connected()

    def command(self, role, action):
        return [self.bin / ("uu-" + role), action, "--config", self.base / (role + ".toml")]

    def cli(self, role, action):
        return json.loads(subprocess.check_output(self.command(role, action), timeout=TIMEOUT))

    def start(self, role):
        return self.launch(role, self.command(role, "run"))

    def status(self, role):
        proc = getattr(self, role)
        require(proc.poll() is None, role + " process exited")
        try:
            sock = self.base / (role + ".toml.status.sock")
            with socket.socket(socket.AF_UNIX) as conn:
                conn.settimeout(3)
                conn.connect(str(sock))
                with conn.makefile("rb") as reader:
                    return json.load(reader)
        except (ConnectionRefusedError, FileNotFoundError):
            return {}

    def connected(self, after=0):
        for role in ("client", "host"):
            def ready():
                snap = self.status(role)
                return (snap.get("session") == "connected" and snap["route"] == self.route
                        and (role != "client" or snap["generation"] > after))
            wait_until(ready, role + ": " + self.route)
        snap = self.cli("client", "status")
        self.generation = snap["generation"]
        ports = [int(x.split(":")[-1]) for x in snap["listeners"]]
        self.http_port = 18080 if self.tunnel else ports[0]
        self.binary_port = ports[1]
        require(snap["signaling"] == "online" and snap["identity"] == "authorized", "bad status")

    def drain(self):
        for role in ("host", "client"):
            def idle():
                snap = self.status(role)
                return snap.get("session") == "connected" and all(
                    snap["streams"][k] == 0 for k in ("active", "connecting", "draining"))
            wait_until(idle, role + " stream drain")

    def recover(self, origin):
        # A concurrent process must neither acquire the identity nor unlink our live socket.
        duplicate = subprocess.run(self.command("client", "run"), timeout=4,
                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        require(duplicate.returncode != 0, "duplicate client ran")
        self.status("client")
        # Kill while an application has sent data. A fresh TCP flow is required after recovery.
        with socket.create_connection((LO, self.binary_port), TIMEOUT) as sock:
            require(sock.recv(5, socket.MSG_WAITALL) == b"hello", "missing banner")
            sock.sendall(b"must-not-be-replayed")
            self.host.kill()
            self.host.wait()
            wait_until(lambda: self.status("client").get("session") != "connected", "host loss")
            try:
                require(not sock.recv(32), "dead generation sent a successful reply")
            except ConnectionResetError:
                pass
        request(origin, self.http_port, False)
        self.host = self.start("host")
        self.connected(self.generation)
        request(origin, self.http_port)
        exchange(self.binary_port, 12345)
        self.drain()

        # Keep a TCP stream open while signaling dies. RTC can still deliver a tail;
        # another idle connection must not keep the old generation alive indefinitely.
        with socket.create_connection((LO, self.binary_port), TIMEOUT) as tail, \
                socket.create_connection((LO, self.binary_port), TIMEOUT) as idle:
            for stream in (tail, idle):
                require(stream.recv(5, socket.MSG_WAITALL) == b"hello", "missing banner before drain")
            self.coordinator.kill()
            self.coordinator.wait()
            wait_until(lambda: self.status("client").get("session") == "draining", "WSS loss")
            tail.sendall(b"last")
            tail.shutdown(socket.SHUT_WR)
            with tail.makefile("rb") as reader:
                require(reader.read() == b"lastdone", "lost tail during WSS outage")
            for name in ["provider.sock", "ca.pem"]:
                (self.base / name).unlink()
            self.fixture()
            for role in ("client","host"):
                self.cli(role,"login")
            self.connected(self.generation)
            try:
                require(not idle.recv(32), "old stream crossed generations")
            except ConnectionResetError:
                pass
        request(origin, self.http_port)
        self.drain()

    def node(self, role, token, port=18080, target=8080):
        env = dict(os.environ, TUNNEL_TOKEN=token)
        fixtures = self.tunnel / "test/fixtures"
        args = ["node", role + ".js", "--host", LO]
        if role == "server":
            args += ["--port", "39821", "--allow-target", LO + ":8080",
                     "--cert-file", fixtures / "tls-server.pem",
                     "--key-file", fixtures / "tls-server-key.pem"]
        else:
            args += ["--port", str(port), "--target", f"{LO}:{target}",
                     "--server", LO + ":40512", "--ca-file", fixtures / "tls-ca.pem",
                     "--server-name", "localhost"]
        return self.launch("node-" + role + str(port), args, "已监听".encode(), env=env, cwd=self.tunnel)

    def verify(self, origin, binary):
        token = secrets.token_urlsafe(32)
        if self.tunnel:
            self.node("server",token)
        self.setup(39821 if self.tunnel else origin.server_port, binary.server_address[1])
        if self.tunnel:
            self.node("client", token)
            wrong = self.node("client", secrets.token_urlsafe(32), 18081)
            request(origin, 18081, False)
            stop(wrong)
            with http.server.ThreadingHTTPServer((LO, 0), Origin) as rejected:
                rejected.instance, rejected.requests = "forbidden", []
                # A connect (even without a complete request) must not reach this listener.
                restricted = self.node("client", token, 18082, rejected.server_port)
                request(rejected, 18082, False)
                with selectors.DefaultSelector() as sel:
                    sel.register(rejected, selectors.EVENT_READ)
                    require(not sel.select(0), "forbidden TCP dial")
                stop(restricted)

        marker = request(origin, self.http_port)
        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
            list(pool.map(lambda n: exchange(self.binary_port,n), (1, 16384, 65535, 1024*1024)))
        self.drain()
        if self.mode == "direct":
            self.recover(origin)
        stop(self.client)
        require(self.client.returncode == 0, "ungraceful client exit")
        request(origin, self.http_port, False)
        stop(self.host)
        require(self.host.returncode == 0, "ungraceful host exit")
        require(not list(self.base.glob("*.status.*")), "status artifacts left behind")
        print(json.dumps({"passed":True, "path":self.mode, "origin":origin.instance, "request":marker,
                          "port":self.http_port, "origin_port":origin.server_port,
                          "requests":len(origin.requests), "generation":self.generation}))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", type=Path)
    parser.add_argument("mode", choices=["direct","udp","tcp","tls"])
    parser.add_argument("--tunnel",type=Path)
    args = parser.parse_args()
    if args.tunnel:
        require(sys.platform == "linux" and {name for _, name in socket.if_nameindex()} == {"lo"},
                "use an isolated Linux namespace for the Node integration")
        args.tunnel = args.tunnel.resolve()
    with tempfile.TemporaryDirectory(prefix="uupair-",dir="/tmp") as name, \
            contextlib.ExitStack() as stack, \
            serve(http.server.ThreadingHTTPServer,8080 if args.tunnel else 0,Origin) as origin, \
            serve(socketserver.ThreadingTCPServer,0,Binary) as binary:
        suite = Run(Path(name),args.binaries,args.mode,stack,args.tunnel)
        try:
            suite.verify(origin,binary)
        except Exception:
            for key, path in suite.logs.items():
                print(key,Path(path).read_text()[-1400:],file=sys.stderr)
            raise


if __name__ == "__main__":
    main()
