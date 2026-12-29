"""Exercise the production worker against a datagram socket, never a host TUN."""
import argparse
import contextlib
import ipaddress
import json
import os
from pathlib import Path
import select
import socket
import socketserver
import struct
import subprocess
import sys
import tempfile
import threading
import time
import uuid

UNAVAILABLE = b"local-tun: session unavailable\n"


def checksum(data):
    if len(data) % 2:
        data += b"\0"
    total = sum(v[0] for v in struct.iter_unpack("!H", data))
    while total >> 16:
        total = (total & 65535) + (total >> 16)
    return 65535 ^ total


def packet(src, dst, proto, body):
    src, dst = (ipaddress.ip_address(a).packed for a in (src, dst))
    length = len(body)
    pseudo = src + dst + struct.pack("!HH", proto, length)
    if len(src) == 4:
        header = struct.pack("!BBHHHBBH", 0x45, 0, length + 20, 1, 0, 64, proto, 0) + src + dst
        prefix = struct.pack("!I", 2) + header[:10] + struct.pack("!H", checksum(header)) + header[12:]
    else:
        prefix = struct.pack("!IIHBB", 30, 6 << 28, length, proto, 64) + src + dst
    offset = 16 if proto == 6 else 6
    return prefix + body[:offset] + struct.pack("!H", checksum(pseudo + body)) + body[offset + 2:]


def decode(frame):
    family = int.from_bytes(frame[:4], "big")
    header = frame[4:]
    if family == 2:
        assert checksum(header[:20]) == 0
        src, dst, proto, body = header[12:16], header[16:20], header[9], header[20:]
    else:
        assert family == 30
        src, dst, proto, body = header[8:24], header[24:40], header[6], header[40:]
    assert checksum(src + dst + struct.pack("!HH", proto, len(body)) + body) == 0
    return str(ipaddress.ip_address(src)), str(ipaddress.ip_address(dst)), proto, body


class Socks(socketserver.StreamRequestHandler):
    def handle(self):
        self.connection.settimeout(7)
        assert self.rfile.read(3) == b"\x05\x01\x00"
        self.server.greetings.append(self.client_address[1])
        self.wfile.write(b"\x05\x00")
        if self.server.expect_private:
            self.server.after_hello.append(self.rfile.read(1))
            return
        assert self.rfile.read(3) == b"\x05\x01\x00"
        kind = self.rfile.read(1)[0]
        if kind == 3:
            target = self.rfile.read(self.rfile.read(1)[0]).decode("ascii")
        else:
            target = str(ipaddress.ip_address(self.rfile.read({1: 4, 4: 16}[kind])))
        port = int.from_bytes(self.rfile.read(2), "big")
        self.server.calls.append((target, port))
        self.server.client_ports.append(self.client_address[1])
        if self.server.deny:
            self.wfile.write(b"\x05\x02\x00\x01\0\0\0\0\0\0")
            return
        if delay := getattr(self.server, "delay", 0):
            time.sleep(delay)
        self.wfile.write(b"\x05\x00\x00\x01\0\0\0\0\0\0")
        # Echo only after EOF. A local FIN must not truncate this direction.
        body = self.rfile.read()
        self.server.received.append(body)
        if not self.server.disconnect:
            self.wfile.write(self.server.marker + body)


@contextlib.contextmanager
def endpoint(marker):
    with socketserver.ThreadingTCPServer(("127.0.0.1", 0), Socks) as server:
        server.marker, server.calls, server.received = marker, [], []
        server.client_ports = []
        server.expect_private = False
        server.greetings, server.after_hello = [], []
        server.deny = server.disconnect = False
        server.port = server.server_address[1]
        thread = threading.Thread(target=server.serve_forever, args=(.03,))
        thread.start()
        try:
            yield server
        finally:
            server.shutdown()
            thread.join()


def config(first, second, mode=None):
    value = dict(entries=[dict(id="first", port=first), dict(id="second", port=second)],
                 defaultEntry="first", fakeIP=True, domains=["app.test"], exclude=[],
                 networks=["192.0.2.0/24", "2001:db8::/32"],
                 profile=dict(mode="proxy", rules=[
                     dict(id="six", type="cidr", value="2001:db8::/32", action="proxy", endpointID="second"),
                     dict(id="name", type="suffix", value="app.test", action="proxy", endpointID="second"),
                     dict(id="blocked", type="port", value="25", action="reject"),
                 ]))
    if mode:
        value.update(defaultEntry="group:pair", groups=[
            dict(id="pair", mode=mode, enabled=True, members=["first", "second"])
        ])
    return value


@contextlib.contextmanager
def worker_env(settings):
    with tempfile.NamedTemporaryFile(mode="w", encoding="utf-8") as file:
        json.dump(settings, file)
        file.flush()
        yield {**os.environ, "WATARU_LOCAL_TUN_CONFIG_PATH": str(Path(file.name).resolve())}


def decode_event(line, settings):
    event = json.loads(line)
    if event["event"] in ("flow", "origin", "dnsCache"):
        assert settings.get("activity") is True
        assert not (event.keys() & {"packet", "command", "args", "data", "payload"})
    else:
        assert event["event"] in ("decision", "result", "profile")
        assert not (event.keys() & {"ip", "srcIP", "target", "port", "packet", "host", "process"})
    return event


def eventually(condition):
    """接收端的线程在协议栈关闭连接之后才记录结果，稍等它写完。"""
    deadline = time.monotonic() + 4
    while not condition():
        assert time.monotonic() < deadline, "expected state not reached"
        time.sleep(.01)


def running(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    return True


@contextlib.contextmanager
def worker(args, settings, events=None, expected_events=2):
    dev, client = socket.socketpair(socket.AF_UNIX, socket.SOCK_DGRAM)
    for sock in (dev, client):
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 256 * 1024)
    with dev, client, worker_env(settings) as env, subprocess.Popen(
        [args.core, "local-tun"], stdin=client, stdout=subprocess.PIPE, bufsize=0,
        env=env,
    ) as proc:
        client.close()
        dev.settimeout(6)
        try:
            assert select.select([proc.stdout], [], [], 12)[0], "no ready"
            assert json.loads(proc.stdout.readline()) == {"ready": True}
            yield dev
            # Policy reports are asynchronous. Do not terminate the worker
            # before the expected result has traversed the pipe.
            if events is not None:
                while len(events) < expected_events:
                    assert select.select([proc.stdout], [], [], 4)[0], "missing decision or result"
                    events.append(decode_event(proc.stdout.readline(), settings))
        finally:
            proc.terminate()
            try:
                status = proc.wait(4)
            except subprocess.TimeoutExpired:
                proc.kill()
                raise
            assert status == 0, status
            for line in proc.stdout:
                event = decode_event(line, settings)
                if events is not None:
                    events.append(event)


def query(dev, v6):
    src, dst = (("fd00::2", "fd7a:7761:7461:7275::1") if v6 else ("10.0.0.2", "198.18.0.1"))
    q = struct.pack("!6H", 77, 256, 1, 0, 0, 0) + b"\x03app\x04test\0" + struct.pack("!HH", 28 if v6 else 1, 1)
    udp = struct.pack("!4H", 55100, 53, 8 + len(q), 0) + q
    dev.send(packet(src, dst, 17, udp))
    sender, remote, proto, reply = decode(dev.recv(1600))
    assert (sender, remote, proto) == (dst, src, 17)
    assert struct.unpack_from("!HH", reply) == (53, 55100)
    assert reply[8:10] == q[:2] and reply[14:16] == b"\0\1"
    result = ipaddress.ip_address(reply[-16:] if v6 else reply[-4:])
    assert result in ipaddress.ip_network("fd7a:7761:7461:7275::/64" if v6 else "198.18.0.0/15")
    tcp = Flow(55101 if v6 else 55100, dst, 53)
    exercise(dev, [(tcp, struct.pack("!H", len(q)) + q)])
    assert tcp.received == struct.pack("!H", len(reply) - 8) + reply[8:]
    return str(result)


class Flow:
    def __init__(self, src_port, ip, port=443):
        self.src, self.ip = ("fd00::2" if ":" in ip else "10.0.0.2"), ip
        self.src_port, self.port = src_port, port
        self.seq, self.ack = 2345, 0
        self.received = bytearray()

    def send(self, dev, flags, body=b""):
        header = struct.pack("!HHIIBBHHH", self.src_port, self.port, self.seq, self.ack, 80, flags, 4096, 0, 0)
        frame = packet(self.src, self.ip, 6, header + body)
        dev.send(frame)
        self.seq += len(body) + bool(flags & 3)
        return frame


def exercise(dev, jobs, slow=False):
    """Send distinct bodies concurrently; all responses must preserve stream identity.

    A client whose body is None only completes the handshake and waits for the other side.
    """
    flows = {f.src_port: (f, data) for f, data in jobs}
    for f, _ in jobs:
        syn = f.send(dev, 2)
        dev.send(syn)
    deadline = time.monotonic() + 8
    while flows:
        assert time.monotonic() < deadline, "TCP timed out"
        remote, local, proto, segment = decode(dev.recv(1600))
        port, src_port, seq, ack, size, flags = struct.unpack_from("!HHIIBB", segment)
        if src_port not in flows:
            continue
        f, data = flows[src_port]
        assert (remote, local, port, proto) == (f.ip, f.src, f.port, 6)
        if flags & 2:
            assert flags & 16 and ack == f.seq
            f.ack = (seq + 1) & 0xFFFFFFFF
            f.send(dev, 16)
            if data is None:
                continue
            for i in range(0, len(data), 1024):
                f.send(dev, 24, data[i:i+1024])
            f.send(dev, 17)
            continue
        if flags & 4:
            del flows[src_port]
            continue
        payload = segment[(size >> 4) * 4:]
        if not payload and not flags & 1:
            continue
        if seq == f.ack:
            f.received += payload
            f.ack = (seq + len(payload) + (flags & 1)) & 0xFFFFFFFF
            if flags & 1:
                del flows[src_port]
        if slow:
            time.sleep(.003)
        f.send(dev, 16)


def commands(args):
    """预览与校验各处理标准输入里的一行请求，不需要会话配置，也不查询进程。"""
    settings = config(24001, 24002)
    settings["profile"]["rules"].insert(
        0, dict(id="process", type="process", value="First", action="proxy", endpointID="second"))
    settings["ownerHelper"] = "/nonexistent/owner"
    broken = dict(settings, defaultEntry="missing")

    def run(option, request):
        text = request if isinstance(request, bytes) else json.dumps(request).encode() + b"\n"
        done = subprocess.run([args.core, "local-tun", option], input=text, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, timeout=15, env={"PATH": "/usr/bin:/bin"})
        assert done.stderr == b"", done.stderr
        return done.returncode, done.stdout.decode()

    def plan(**request):
        return run("--preview", dict(config=settings, **request))

    # The console decodes this line; the fields and their order are part of the contract.
    assert plan(host="192.0.2.2", process="First", port=443) == (
        0, '{"action":"proxy","reason":"rule","ruleID":"process","entryID":"second"}\n')
    assert plan(host="192.0.2.2", process="Other", port=25) == (
        0, '{"action":"reject","reason":"rule","ruleID":"blocked"}\n')
    assert plan(host="192.0.2.2", port=443) == (0, '{"action":"reject","reason":"owner_unknown"}\n')
    assert plan(host="unrelated.test", process="First", port=443) == (0, '{"action":"reject","reason":"outside"}\n')
    assert run("--validate", dict(config=settings)) == (0, '{"action":"valid"}\n')
    for request in (dict(config=broken, host="192.0.2.2", port=443), {}, b"{\n", b"\n"):
        assert run("--preview", request) == (1, '{"action":"reject","reason":"invalid"}\n')
        assert run("--validate", request) == (1, '{"ready":false}\n')
    assert run("--preview", b"") == run("--validate", b"") == (0, "")
    print("PASS preview and validation answer one line without a session")


def refusals(args):
    """配置不可信或无效时不开始会话：没有就绪标志，标准错误只有固定的一句。"""
    with tempfile.TemporaryDirectory() as root:
        root = Path(root).resolve()

        def write(name, value, mode=0o600):
            path = root / name
            path.write_text(value if isinstance(value, str) else json.dumps(value))
            path.chmod(mode)
            return path

        settings = config(24001, 24002)
        valid = write("valid", settings)
        link = root / "link"
        link.symlink_to(valid)
        for title, path in {
            "unset": None, "relative": "valid", "missing": root / "missing", "directory": root, "link": link,
            "readable by others": write("shared", settings, 0o644),
            "malformed": write("malformed", "{"),
            "invalid rules": write("rules", dict(settings, defaultEntry="missing")),
            "invalid proof": write("proof", dict(settings, workerProof=None)),
            "revoked lease": write("revoked", dict(settings, leasePath=str(root / "absent-lease"))),
            "empty lease": write("empty", dict(settings, leasePath=str(write("empty-lease", "")))),
            "lease readable by others": write(
                "leased", dict(settings, leasePath=str(write("lease", "one", 0o644)))),
        }.items():
            env = {k: v for k, v in os.environ.items() if k != "WATARU_LOCAL_TUN_CONFIG_PATH"}
            if path:
                env["WATARU_LOCAL_TUN_CONFIG_PATH"] = str(path)
            dev, client = socket.socketpair(socket.AF_UNIX, socket.SOCK_DGRAM)
            with dev, client:
                done = subprocess.run([args.core, "local-tun"], stdin=client, stdout=subprocess.PIPE,
                                      stderr=subprocess.PIPE, timeout=12, env=env, cwd=root)
            assert (done.returncode, done.stdout, done.stderr) == (1, b"", UNAVAILABLE), (title, done)
    print("PASS untrusted, malformed or invalid sessions never become ready and reveal nothing")


def verify(args):
    commands(args)
    refusals(args)
    with endpoint(b"A") as first, endpoint(b"B") as second, tempfile.TemporaryDirectory() as root:
        # A synthetic owner helper sees only our test tuples, never
        # enumerating real processes. Save proof requests to verify direction.
        helper = Path(root) / "owner"
        trace = Path(root) / "proof"
        helper.write_text("""#!/usr/bin/env python3
import json,os,sys,time
from pathlib import Path
if len(sys.argv) > 1:
    sys.exit()
Path(__file__).with_name("pid").write_text(str(os.getpid()))
for request in sys.stdin:
    data = json.loads(request)
    if "verifyPID" in data:
        Path(__file__).with_name("proof").write_text(json.dumps(data))
        if data["verifyPID"] == 10003:
            sys.exit()
        if data["verifyPID"] == 10004:
            continue
        reply = {"verified": data["verifyPID"] == 10001}
    else:
        reply = {"originStatus":"socket","pid":20001,"process":"Example"}
    print(json.dumps(reply),flush=True)
time.sleep(600)  # Outlive the closed pipe: the worker has to terminate us.
""")
        helper.chmod(0o700)
        # macOS inspects a new file before its first launch; keep that out of the helper's time limit.
        subprocess.run([helper, "--warm-up"], env={"PATH": "/usr/bin:/bin"}, check=True)
        settings = config(first.port, second.port, "fallback")
        settings["ownerHelper"] = str(helper)
        for i, pid in enumerate([10001, 10002, 10003, 10004]):
            first.expect_private = i != 0
            settings["protectForwarders"] = i == 0
            settings["workerProof"] = [
                dict(id=e["id"], pid=pid, openedAtMs=int(time.time()*1000)) for e in settings["entries"]
            ]
            with worker(args, settings) as dev:
                f = Flow(55500 + i, "192.0.2.111")
                exercise(dev, [(f, b"secret")])
                assert f.received == (b"Asecret" if i == 0 else b"")
            proof = json.loads(trace.read_text())
            assert proof["verifyPID"] == pid and proof["srcPort"] == first.port
            assert proof["ip"] == proof["srcIP"] == "127.0.0.1" and proof["port"] == first.greetings[i]
            helper_pid = int((Path(root) / "pid").read_text())
            eventually(lambda: not running(helper_pid))
        eventually(lambda: len(first.after_hello) == 3)
        assert first.after_hello == [b""] * 3 and first.calls == [("192.0.2.111", 443)]
        assert first.received == [b"secret"] and not second.greetings
        print("PASS synthetic worker proof; denial, EOF and timeout expose only hello with no failover;",
              "the owner helper never outlives its session")

    with endpoint(b"A") as first, endpoint(b"B") as second:
        with worker(args, config(first.port, second.port)) as dev:
            fake = [query(dev, v6) for v6 in (False, True)]
            jobs = [
                (Flow(50001, "192.0.2.1"), b"slow" * 8192),
                (Flow(50002, "2001:db8::1"), b"second"),
                (Flow(50003, fake[0]), b"domain"),
                (Flow(50004, fake[1]), b"domain6"),
            ]
            exercise(dev, jobs, slow=True)
            for i, (flow, data) in enumerate(jobs):
                assert flow.received == (b"B" if i else b"A") + data, (i, len(flow.received))
            assert first.calls == [("192.0.2.1", 443)]
            assert sorted(second.calls) == sorted([("2001:db8::1", 443), ("app.test", 443), ("app.test", 443)])
            print("PASS dual SOCKS, IPv4/IPv6, concurrent slow read, SYN dedup, FIN, UDP/TCP DNS and domain routing")
        with worker(args, config(first.port, second.port)) as dev:
            for proto in (17, 1):
                dev.send(packet("10.0.0.2", "192.0.2.2", proto, struct.pack("!4H", 44555, 443, 8, 0)))
            assert not select.select([dev], [], [], .1)[0]
            denied = Flow(50005, "192.0.2.1", 25)
            exercise(dev, [(denied, b"blocked")])
            assert not denied.received and len(first.calls) == 1 and len(second.calls) == 3
            print("PASS unsupported UDP, ICMP and policy rejection do not reach either proxy")
        with socket.socket() as offline:
            offline.bind(("127.0.0.1", 0))
            with worker(args, config(offline.getsockname()[1], second.port, "fallback")) as dev:
                f = Flow(50006, "192.0.2.2")
                exercise(dev, [(f, b"fallback")])
                assert f.received == b"Bfallback"
        first.deny = True
        with worker(args, config(first.port, second.port, "fallback")) as dev:
            exercise(dev, [(Flow(50007, "192.0.2.3"), b"denied")])
            assert len(first.calls) == 2 and len(second.calls) == 4
        first.deny = False
        first.disconnect = True
        with worker(args, config(first.port, second.port, "fallback")) as dev:
            exercise(dev, [(Flow(50008, "192.0.2.4"), b"once")])
            assert first.received[-1] == b"once" and len(second.calls) == 4
            print("PASS fallback on listener failure only; SOCKS refusal and post-delivery close not replayed")

    with endpoint(b"A") as first, endpoint(b"B") as second:
        for mode, expected in [("balance", b"ABABAB"), ("auto", b"ABBBBB")]:
            first.delay = .25 if mode == "auto" else 0
            with worker(args, config(first.port, second.port, mode)) as dev:
                for i, marker in enumerate(expected):
                    f = Flow(51000 + i, "192.0.2.6")
                    body = f"{mode}-{i}".encode("ascii")
                    exercise(dev, [(f, body)])
                    assert f.received == bytes([marker]) + body, (mode, i)
            print("PASS group", mode, "verified per-connection landing")

    with endpoint(b"A") as first, endpoint(b"B") as second, tempfile.TemporaryDirectory() as root:
        health = Path(root) / "health.json"
        for mode, expected in [("fallback", b"ABA"), ("auto", b"ABA"), ("stable", b"ABB")]:
            settings = config(first.port, second.port, mode)
            settings.update(healthPath=str(health), health=dict(holdSeconds=0, toleranceMs=1))
            with worker(args, settings) as dev:
                for seq, marker in enumerate(expected, 1):
                    stamp = dict(seq=seq, checkedAtMs=int(time.time() * 1000))
                    health.write_text(json.dumps([
                        dict(**stamp, id="first", ok=seq != 2, available=seq != 2, latencyMs=1),
                        dict(**stamp, id="second", ok=True, available=True, latencyMs=300),
                    ]))
                    f = Flow(51100 + seq, "192.0.2.6")
                    exercise(dev, [(f, b"health")])
                    assert f.received == bytes([marker]) + b"health", (mode, seq)
        print("PASS health samples select real fallback, auto and stable destinations")

    with endpoint(b"A") as first, endpoint(b"B") as second, tempfile.TemporaryDirectory() as root:
        profile = Path(root) / "profile.json"
        profile.write_text(json.dumps({"mode": "proxy", "rules": []}))
        events = []
        settings = config(first.port, second.port, "fallback")
        cache = Path(root) / "control.json"
        settings.update(activity=True, profilePath=str(profile), dnsControlPath=str(cache))
        with worker(args, settings, events, expected_events=7) as dev:
            fake = query(dev, False)
            f = Flow(51010, fake)
            exercise(dev, [(f, b"private")])
            assert f.received == b"Aprivate"
            cache.write_text(json.dumps({"serial": 1, "action": "list"}))
        page = next(e for e in events if e["event"] == "dnsCache")
        assert page["id"] == 0 and page["serial"] == page["total"] == 1
        assert page["entries"][0]["host"] == "app.test" and page["entries"][0]["ip"] == fake
        origin = next(e for e in events if e["event"] == "origin")
        assert origin["host"] == "app.test" and origin["groupID"] == "group:pair"
        assert origin["ip"] == fake and origin["sourceIP"] == f.src and origin["sourcePort"] == 51010
        assert origin["dnsMethod"] == "proxy"
        assert all(e["id"] == origin["id"] for e in events if e["event"] != "dnsCache")
        assert any(e["event"] == "profile" and e["ok"] for e in events)
        opened, closed = [e for e in events if e["event"] == "flow"]
        assert (opened["phase"], closed["phase"]) == ("open", "close")
        assert opened["openedAtMs"] == closed["openedAtMs"] <= closed["sampledAtMs"]
        for flow in [opened, closed]:
            assert (flow["ip"], flow["port"], flow["sourcePort"]) == (fake, 443, 51010)
            assert flow["sourceIP"] == f.src
            assert flow["peerPort"] == first.client_ports[0] and flow["proxyPort"] == first.port
            assert flow["upBytes"] == flow["downBytes"] == 0 and "realIP" not in flow
        print("PASS GUI origin, DNS cache, profile reload and SOCKS correlation without duplicate accounting")

    with endpoint(b"A") as first, endpoint(b"B") as second:
        settings = config(first.port, second.port)
        settings["activity"] = True
        # Leave stdout unread. Rejection can finish before the local ACK if
        # the stack starts policy work too early, stranding the client.
        with worker(args, settings) as dev:
            for i in range(384):
                exercise(dev, [(Flow(20000 + i, "192.0.2.1", 25), b"denied")])
            accepted = Flow(54000, "192.0.2.9")
            exercise(dev, [(accepted, b"verified")])
            assert accepted.received == b"Averified"
            assert first.received == [b"verified"] and not second.calls
            # 拒绝可能快过握手的最后一个 ACK。不先发送数据的应用也必须得知连接已经结束：
            # 端口 25 由规则拒绝，其他解析器的 53 端口不经判定就拒绝。
            for round in range(4):
                silent = [Flow(25000 + 100 * round + i, "192.0.2.1", 53 if i % 2 else 25) for i in range(100)]
                exercise(dev, [(f, None) for f in silent])
                assert not any(f.received for f in silent)
        print("PASS burst of rejected connections and stalled GUI do not block a new SOCKS flow; no client is stranded")

    with endpoint(b"A") as first, endpoint(b"B") as second, tempfile.TemporaryDirectory() as root:
        settings = config(first.port, second.port)
        path = Path(root) / "active.json"
        settings["activePath"] = str(path)
        path.write_text(json.dumps(settings["entries"]))
        with worker(args, settings) as dev:
            exercise(dev, [(Flow(52000, "192.0.2.1"), b"confirmed")])
            path.write_text(json.dumps([{"id": "first", "port": second.port}]))
            exercise(dev, [(Flow(52001, "192.0.2.1"), b"mismatch")])
            path.unlink()
            exercise(dev, [(Flow(52002, "192.0.2.1"), b"gone")])
            assert first.received == [b"confirmed"] and not second.calls
            print("PASS changed or missing runtime manifest cannot redirect a locked flow")

        source_id = str(uuid.uuid4())
        selection = dict(type="MATCH", value="", line=12, noResolve=False, policy="alt")
        source = dict(id=source_id, mapping={"alt": "second"}, rules=[selection],
                      providers=[], allowResolve=False)
        snapshot = Path(root) / "sources.json"
        snapshot.write_text(json.dumps(dict(version=1, revision=str(uuid.uuid4()), sources=[source])))
        settings["subscriptionsPath"] = str(snapshot)
        path.write_text(json.dumps(settings["entries"]))
        events = []
        with worker(args, settings, events) as dev:
            f = Flow(53000, "192.0.2.9")
            exercise(dev, [(f, b"subscription")])
            assert f.received == b"Bsubscription"
        event = next(msg for msg in events if msg["event"] == "decision")
        assert event["sourceID"] == source_id and event["ruleID"] == "12" and event["entryID"] == "second"
        assert any(msg.get("success") and msg["id"] == event["id"] for msg in events)
        print("PASS subscription source and rule IDs match actual SOCKS destination")

        del settings["activePath"]
        lease = Path(root) / "lease"
        with lease.open("x") as handle:
            os.fchmod(handle.fileno(), 0o600)
            handle.write(str(uuid.uuid4()))
        settings["leasePath"] = str(lease)
        dev, client = socket.socketpair(socket.AF_UNIX, socket.SOCK_DGRAM)
        with dev, client, worker_env(settings) as env, subprocess.Popen(
            [args.core, "local-tun"], stdin=client, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, env=env,
        ) as process:
            client.close()
            try:
                assert select.select([process.stdout], [], [], 12)[0]
                assert json.loads(process.stdout.readline()) == {"ready": True}
                lease.unlink()
                assert process.wait(4) == 1
            finally:
                if process.poll() is None:
                    process.kill()
            print("PASS revoked lease terminates stack with GUI parent still alive")

        # A controlled test parent disappears without sending SIGTERM. EOF on
        # the worker's stdout confirms that it did not retain the device.
        del settings["leasePath"]
        dev, client = socket.socketpair(socket.AF_UNIX, socket.SOCK_DGRAM)
        # The parent waits on a private fd, not on the simulated utun device.
        rx, tx = os.pipe()
        owner = ("import os,subprocess,sys; p=subprocess.Popen(sys.argv[1:]); "
                 f"os.read({rx}, 1); os._exit(0)")
        with dev, client, worker_env(settings) as env, subprocess.Popen(
            [sys.executable, "-IB", "-c", owner, args.core, "local-tun"],
            env=env,
            stdin=client, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, pass_fds=(rx,),
        ) as controller:
            os.close(rx)
            client.close()
            try:
                assert select.select([controller.stdout], [], [], 12)[0]
                assert json.loads(controller.stdout.readline()) == {"ready": True}
            finally:
                os.close(tx)
            assert controller.wait(4) == 0
            assert select.select([controller.stdout], [], [], 4)[0]
            assert controller.stdout.read(1) == b""
            print("PASS owner exited without stop request; worker exited")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("core", type=Path)
    verify(parser.parse_args())
