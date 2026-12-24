"""An offline account service, one real uu-host and one real uu-client.

The host may be any build. Nothing here depends on either end sharing its
source with the other. Use a disposable Linux network namespace only.
"""
import contextlib
import hashlib
import json
import os
from pathlib import Path
import selectors
import signal
import socket
import socketserver
import subprocess
import sys
import threading
import time

from direct import LO, TIMEOUT, Accounts, login, require, stop, wait_until
from room import Rooms


def isolated():
    # macOS has no network namespaces. The loopback application, which these
    # tests require, reaches nothing beyond the machine there either.
    if sys.platform != "darwin":
        require(set(os.listdir("/sys/class/net")) == {"lo"}, "run in an isolated container without a network")


def pattern(size, seed=0):
    block = bytes((i * 31 + seed) % 251 for i in range(251 * 64))
    return (block * (size // len(block) + 1))[:size]


class Target(socketserver.ThreadingTCPServer):
    """Each connection starts with one line that says how the target behaves."""

    allow_reuse_address = True
    daemon_threads = True
    request_queue_size = 256

    def __init__(self, port=0):
        self.requests = []
        self.received = {}
        self.release = threading.Event()
        super().__init__((LO, port), Behavior)

    @property
    def port(self):
        return self.server_address[1]

    def start(self, stack):
        thread = threading.Thread(target=self.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        thread.start()
        stack.callback(self.halt)
        return self

    def halt(self):
        self.shutdown()
        self.server_close()


class Behavior(socketserver.StreamRequestHandler):
    def handle(self):
        line = self.rfile.readline().decode().strip()
        if not line:  # A check of the port alone
            return
        self.server.requests.append(line)
        verb, name, *rest = line.split()
        with contextlib.suppress(ConnectionError):
            getattr(self, verb)(name, *map(int, rest))

    def echo(self, _, size):
        while size and (block := self.rfile.read1(65536)):
            self.connection.sendall(block)
            size -= len(block)

    def send(self, _, size, seed):
        self.connection.sendall(pattern(size, seed))

    def hold(self, name):
        """Answer without an end until released, then finish normally."""
        self.connection.sendall(b"held\n")
        self.server.release.wait(60)
        self.connection.sendall(b"released\n")

    def sink(self, name, size, delay):
        """Take an upload, reading only after a delay in milliseconds."""
        time.sleep(delay / 1000)
        digest, total = hashlib.sha256(), 0
        while total < size and (block := self.rfile.read1(65536)):
            digest.update(block)
            total += len(block)
        self.server.received[name] = (total, digest.hexdigest())
        if total == size:
            self.connection.sendall(b"%d\n" % total)


def distant(stack, server, delay):
    """The address of a UDP server that answers as if it were `delay` seconds away."""
    front = stack.enter_context(socket.socket(socket.AF_INET, socket.SOCK_DGRAM))
    front.bind((LO, 0))
    ready = selectors.DefaultSelector()
    ready.register(front, selectors.EVENT_READ)
    clients, flying = {}, []

    def carry():
        while front.fileno() >= 0:
            wait = max(0, flying[0][0] - time.monotonic()) if flying else 0.2
            for key, _ in ready.select(wait):
                data, address = key.fileobj.recvfrom(2048)
                if key.fileobj is front:
                    if address not in clients:
                        clients[address] = stack.enter_context(socket.socket(socket.AF_INET, socket.SOCK_DGRAM))
                        ready.register(clients[address], selectors.EVENT_READ, address)
                    route = (clients[address], server)
                else:
                    route = (front, key.data)
                flying.append((time.monotonic() + delay, data, route))
            while flying and flying[0][0] <= time.monotonic():
                _, data, (sender, to) = flying.pop(0)
                with contextlib.suppress(OSError):  # Closed at the end of the test
                    sender.sendto(data, to)

    threading.Thread(target=carry, daemon=True).start()
    return front.getsockname()


class Forward(socketserver.ThreadingTCPServer):
    """A path to a TCP server that can silently go away below open connections."""

    allow_reuse_address = True
    daemon_threads = True

    def __init__(self):
        super().__init__((LO, 0), None, bind_and_activate=False)
        # Hold little, so that a sender soon has to wait.
        self.socket.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
        self.server_bind()
        self.server_activate()
        self.path = threading.Event()

    def to(self, server):
        self.server = server
        return self.server_address

    def start(self, stack):
        threading.Thread(target=self.serve_forever, args=(0.05,), daemon=True).start()
        stack.callback(self.server_close)
        stack.callback(self.shutdown)
        return self

    def freeze(self):
        """Open connections move no more bytes and never close. New ones work."""
        self.path.set()
        self.path = threading.Event()

    def finish_request(self, client, _):
        gone = self.path

        def carry(source, sink):
            with contextlib.suppress(OSError):
                while (data := source.recv(16384)) and not gone.is_set():
                    sink.sendall(data)
            gone.wait()

        with socket.create_connection(self.server) as server:
            threading.Thread(target=carry, args=(server, client), daemon=True).start()
            carry(client, server)
            threading.Event().wait()


class Client:
    """uu-client run, driven through its machine interface."""

    def __init__(self, lab, *options, directory=None):
        self.lab = lab
        self.states = []
        self.asked = self.answered = 0
        self.fault = None
        self.log = lab.root / f"client-{time.monotonic_ns()}.log"
        with self.log.open("wb") as log:
            self.process = subprocess.Popen(lab.client("run", *options, directory=directory),
                                            env=lab.bare, stdin=subprocess.PIPE,
                                            stdout=subprocess.PIPE, stderr=log)
        lab.stack.callback(self.kill)
        self.reader = threading.Thread(target=self.read, daemon=True)
        self.reader.start()

    def read(self):
        for line in self.process.stdout:
            event = json.loads(line)
            if event["event"] == "state":
                self.states.append(event["state"])
                self.answered = event["asked"]
            else:
                self.fault = event

    @property
    def state(self):
        return self.states[-1] if self.states else None

    def wait(self, check, note):
        def ready():
            require(self.process.poll() is None, f"client exited: {self.fault} {self.log.read_text()[-400:]}")
            return self.state and check(self.state) and self.state
        try:
            return wait_until(ready, note)
        except AssertionError as error:
            raise AssertionError(f"{error}: {self.state} {self.log.read_text()[-600:]}") from None

    def current(self):
        """The state as of now, asked for the way a supervisor does."""
        self.asked += 1
        self.process.stdin.write(b"\n")
        self.process.stdin.flush()
        return self.wait(lambda s: self.answered >= self.asked, "an answer")

    def connected(self, after=0):
        state = self.wait(lambda s: s["session"] == "connected" and s["generation"] > after, "data session")
        require(state["identity"] == "authorized" and not state["error"], state)
        return state

    def failed(self, code):
        return self.wait(lambda s: s["error"] and s["error"]["code"] == code, code)

    def dial(self, line=None, timeout=TIMEOUT):
        port = wait_until(lambda: self.state, "local listener")["listen"].rpartition(":")[2]
        connection = socket.create_connection((LO, int(port)), timeout=timeout)
        if line:
            connection.sendall(line.encode() + b"\n")
        return connection

    def refused(self, name):
        """Fail a connection at once, before or after the application wrote to it."""
        started = time.monotonic()
        with contextlib.suppress(ConnectionError):
            reset(self.dial(f"echo {name} 1"))
        require(time.monotonic() - started < 1, "a connection waited although no session was expected")

    def fds(self):
        if sys.platform == "darwin":
            listing = subprocess.check_output(["lsof", "-p", str(self.process.pid), "-a", "-d", "0-99999", "-Ff"])
            return listing.count(b"\nf")
        return len(os.listdir(f"/proc/{self.process.pid}/fd"))

    def memory(self):
        """Peak resident size in MiB, or the current one on macOS."""
        if sys.platform == "darwin":
            return int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(self.process.pid)])) // 1024
        status = Path(f"/proc/{self.process.pid}/status").read_text()
        return int(status.split("VmHWM:")[1].split()[0]) // 1024

    def idle(self):
        return self.wait(lambda s: not any(s["streams"][k] for k in ("connecting", "active", "draining")),
                         "streams to end")

    def finish(self):
        """Close stdin, as a supervisor that ends does, and expect a clean exit."""
        started = time.monotonic()
        self.process.stdin.close()
        self.process.wait(timeout=8)
        self.reader.join(2)
        require(self.process.returncode == 0, f"unclean exit: {self.fault}")
        return time.monotonic() - started

    def kill(self):
        if self.process.poll() is None:
            self.process.kill()
        self.process.wait()


class Lab:
    def __init__(self, stack, root, host, client, relay=None, route="direct", decode_qr=False):
        self.stack = stack
        self.root = root
        self.host_binary = host
        self.client_binary = client
        # Longer than a socket address allows, as below a home directory.
        self.directory = root / ("client-" * 20)
        self.env = dict(os.environ, XDG_STATE_HOME=str(root / "state"))
        self.env.pop("UU_SIGN_KEY", None)
        # A supervised client gets neither HOME nor a runtime directory.
        self.bare = {"PATH": self.env["PATH"], "LANG": "C.UTF-8"}
        self.host = None
        certificate, key = root / "ca.pem", root / "https-key.pem"
        # LibreSSL, as on macOS, writes the curve in a form rustls rejects unless told to name it.
        subprocess.run(["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt",
                        "ec_paramgen_curve:prime256v1", "-pkeyopt", "ec_param_enc:named_curve",
                        "-nodes", "-keyout", key, "-out", certificate,
                        "-days", "1", "-subj", "/CN=offline.invalid", "-addext",
                        "subjectAltName=IP:127.0.0.1", "-addext", "basicConstraints=critical,CA:FALSE"],
                       check=True, capture_output=True)
        ice = {"iceServers": [], "force_relay": False}
        turn_ca = ""
        if route != "direct":
            self.turn = subprocess.Popen([relay, root, route], stdout=subprocess.PIPE)
            stack.callback(stop, self.turn)
            require(json.loads(self.turn.stdout.readline())["ready"], "TURN fixture")
            ice = json.loads((root / "ice.json").read_text())
            turn_ca = 'turn_ca="turn-ca.pem"\n' if route == "tls" else ""
        self.route = "p2p" if route == "direct" else "relay"
        self.rooms = Rooms(root, certificate, key, ice)
        self.accounts = Accounts(root, self.rooms.start(stack), decode_qr)
        self.accounts.patient = True
        issuer = self.accounts.start(stack)
        self.config = root / "settings.toml"
        settings = (f'api_base="{issuer}"\napi_ca="ca.pem"\n[session]\n'
                    f'loopback_only=true\nsignaling_ca="ca.pem"\n{turn_ca}')
        self.config.write_text("[identity.direct]\n" + settings)
        # The host's status socket is next to its state file. This path fits a
        # socket address below the long temporary directory of macOS.
        self.host_state = root / "host.json"
        self.host_config = root / "host.toml"
        # The host ends an upload that is more than this ahead of its target. By
        # default a busy machine gets there, which says nothing about the client.
        limits = "[limits]\nbuffer_bytes=33554432\n"
        self.host_config.write_text(f'[identity.direct]\nstate_file="{self.host_state.name}"\n' + settings + limits)
        self.accounts.names["uu-transport"] = "host"

    def client(self, *arguments, directory=None):
        return [self.client_binary, "--json", "--state-dir", directory or self.directory,
                "--config", self.config, *arguments]

    def command(self, *arguments, directory=None):
        """One client command: its events and exit code."""
        # A login ends when its stdin does, so keep the other end open meanwhile.
        reader, writer = os.pipe()
        with open(reader, "rb") as stdin, open(writer, "wb"):
            done = subprocess.run(self.client(*arguments, directory=directory), env=self.bare,
                                  stdin=stdin, capture_output=True, timeout=TIMEOUT)
        return [json.loads(line) for line in done.stdout.splitlines()], done.returncode

    def result(self, *arguments):
        (event,), code = self.command(*arguments)
        require(code == 0 and event["event"] == "result", f"{arguments}: {event}")
        return event["data"]

    def start_host(self):
        if not self.host_state.exists():
            login([self.host_binary, "login", "--config", self.host_config], self.accounts, environment=self.env)
        with (self.root / "host.log").open("ab") as log:
            self.host = subprocess.Popen([self.host_binary, "run", "--config", self.host_config], env=self.env,
                                         stdin=subprocess.DEVNULL, stdout=log, stderr=log)
        self.stack.callback(stop, self.host)
        self.published()

    def published(self, after=0):
        wait_until(lambda: self.rooms.generation > after and any(self.root.glob("online-*")),
                   "the host to publish its room")

    def host_status(self):
        return json.loads(subprocess.check_output([self.host_binary, "status", "--config", self.host_config],
                                                  env=self.env, timeout=TIMEOUT))

    def kill_host(self):
        self.host.send_signal(signal.SIGKILL)
        self.host.wait()

    def sign_in(self, directory=None):
        """The whole interactive login through pipes. Returns its events."""
        self.accounts.confirm.clear()
        process = subprocess.Popen(self.client("login", directory=directory), env=self.bare,
                                   stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        events = []
        for line in process.stdout:
            events.append(json.loads(line))
            if events[-1]["event"] == "qr":
                self.accounts.confirm.set()
        require(process.wait(TIMEOUT) == 0, f"login failed: {events[-1]}")
        return events


def exactly(connection, size):
    data = bytearray()
    while len(data) < size:
        block = connection.recv(min(262144, size - len(data)))
        require(block, f"ended after {len(data)} of {size} bytes")
        data += block
    return bytes(data)


def everything(connection):
    data = bytearray()
    while block := connection.recv(262144):
        data += block
    return bytes(data)


def reset(connection):
    """The connection must fail, never end like a complete stream."""
    try:
        while connection.recv(65536):
            pass
    except ConnectionError:
        return
    raise AssertionError("an interrupted connection ended normally")
