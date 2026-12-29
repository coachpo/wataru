"""Long-lived application traffic through the real worker. No routes or real users."""
import argparse
import base64
import contextlib
import hashlib
import ipaddress
import os
from pathlib import Path
import json
import socket
import socketserver
import ssl
import struct
import subprocess
import sys
import tempfile
import threading
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
import utun

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "tests/support"))
import tunnel

FIXTURES = ROOT / "core/test/fixtures"
MAGIC = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
HTTP = b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n"
RESPONSE = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK"
WS = b"GET /ws HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
UPGRADE = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"


def exact(recv, n):
    body = bytearray()
    while len(body) < n:
        part = recv(n - len(body))
        assert part, ("unexpected EOF", len(body), n)
        body += part
    return bytes(body)


def xor(mask, data):
    return bytes(n ^ mask[i % 4] for i, n in enumerate(data))


class Service(socketserver.BaseRequestHandler):
    """Terminate the application protocols at our SOCKS test peer, not the internet."""
    def handle(self):
        conn = self.request
        conn.settimeout(65)
        take = lambda n: exact(conn.recv, n)
        assert take(3) == b"\x05\x01\x00"
        conn.sendall(b"\x05\x00")
        assert take(3) == b"\x05\x01\x00"
        ip = str(ipaddress.ip_address(take({1: 4, 4: 16}[take(1)[0]])))
        port = int.from_bytes(take(2), "big")
        assert ip == self.server.ip
        self.server.calls.append(port)
        if port in (7001, 7002):
            # Withhold the SOCKS reply until reset by the app or timed out by the worker.
            started = time.monotonic()
            self.server.waiting[port].set()
            try:
                data = conn.recv(1)
            except ConnectionResetError:
                self.server.elapsed[port] = time.monotonic() - started
                self.server.closed[port].set()
                return
            raise AssertionError(("expected RST during CONNECT", port, data))
        conn.sendall(b"\x05\x00\x00\x01\0\0\0\0\0\0")
        if port == 80:
            assert take(len(HTTP)) == HTTP
            conn.sendall(RESPONSE)
        elif port == 443:
            context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            context.load_cert_chain(str(FIXTURES / "tls-server.pem"), str(FIXTURES / "tls-server-key.pem"))
            with context.wrap_socket(conn, server_side=True) as secure:
                self.websocket(secure)
        elif port == 7003:
            assert take(4) == b"once"
            conn.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
            conn.close()
        elif port == 7004:
            data = bytearray()
            while chunk := conn.recv(8192):
                data.extend(chunk)
                time.sleep(.0006)  # Apply real receiver backpressure.
            digest = hashlib.sha256(data).digest()
            conn.sendall(digest)
            for i in range(0, len(data), 8192):
                conn.sendall(data[i:i + 8192])
                time.sleep(.0003)
        else:
            raise AssertionError("unexpected service")

    def websocket(self, conn):
        take = lambda n: exact(conn.recv, n)
        for _ in range(3):
            assert take(len(HTTP)) == HTTP
            conn.sendall(RESPONSE)
        header = b""
        while not header.endswith(b"\r\n\r\n"):
            header += take(1)
            assert len(header) < 1024
        assert header.startswith(WS) and b"Sec-WebSocket-Version: 13\r\n" in header
        key = header.split(b"Sec-WebSocket-Key: ")[1].split(b"\r\n")[0]
        accept = base64.b64encode(hashlib.sha1(key + MAGIC).digest())
        conn.sendall(UPGRADE + b"Sec-WebSocket-Accept: " + accept + b"\r\n\r\n")
        while True:
            opcode, size = take(2)
            assert size & 128 and (size & 127) < 126 and opcode in (130, 136)
            message = xor(take(4), take(size & 127))
            conn.sendall(bytes([opcode, len(message)]) + message)
            if opcode == 136:
                return


@contextlib.contextmanager
def endpoint(ip):
    with socketserver.ThreadingTCPServer(("127.0.0.1", 0), Service) as server:
        server.port = server.server_address[1]
        server.ip, server.calls, server.errors = ip, [], []
        server.waiting = {n: threading.Event() for n in (7001, 7002)}
        server.closed = {n: threading.Event() for n in (7001, 7002)}
        server.elapsed = {}
        server.handle_error = lambda *_: server.errors.append(sys.exc_info()[1])
        thread = threading.Thread(target=server.serve_forever, args=(.03,))
        thread.start()
        try:
            yield server
        finally:
            server.shutdown()
            thread.join()
    assert not server.errors, server.errors


class Stream(utun.Flow):
    """Test TCP sender for lossless frame pairs, driven by ACK and advertised window."""
    def __init__(self, dev, channels, ip, port):
        super().__init__(30000 + len(channels), ip, port)
        self.dev, self.channels = dev, channels
        channels[self.src_port] = self
        self.eof, self.slow = False, False
        self.acked, self.limit = self.seq, self.seq
        self.send(dev, 2)
        while self.acked < self.seq:
            self.pump()
        self.send(dev, 16)

    def pump(self):
        remote, local, proto, segment = utun.decode(self.dev.recv(1600))
        port, src_port, seq, ack, size, flags, credit = struct.unpack_from("!HHIIBBH", segment)
        flow = self.channels[src_port]
        assert (remote, local, port, proto) == (flow.ip, flow.src, flow.port, 6)
        if flags & 4:
            flow.eof = True
            return
        assert flags & 16 and ack <= flow.seq
        if ack >= flow.acked:
            flow.acked, flow.limit = ack, ack + credit
        if flags & 2:
            flow.ack = (seq + 1) & 0xFFFFFFFF
            return
        payload = segment[(size >> 4) * 4:]
        if not payload and not flags & 1:
            return
        if seq == flow.ack:
            flow.received.extend(payload)
            flow.eof = bool(flags & 1)
            flow.ack = (seq + len(payload) + flow.eof) & 0xFFFFFFFF
        if flow.slow:
            time.sleep(.0003)
        flow.send(flow.dev, 16)

    def write(self, data):
        offset = 0
        while offset < len(data):
            room = min(self.limit, self.acked + 16384) - self.seq
            assert not self.eof
            if room <= 0:
                self.pump()
                continue
            chunk = data[offset:offset + min(room, 1024)]
            self.send(self.dev, 24, chunk)
            offset += len(chunk)

    def read(self, n):
        while not self.received and not self.eof:
            self.pump()
        data = bytes(self.received[:n])
        del self.received[:len(data)]
        return data


class TLS:
    """A real certificate-checked TLS session over raw IP, not a local TCP shortcut."""
    def __init__(self, stream):
        self.stream = stream
        # 默认上下文从 Python 3.13 起还要求 AKI 等扩展，公开夹具没有。证书链和主机名照常校验。
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        context.load_verify_locations(FIXTURES / "tls-ca.pem")
        self.input, self.output = ssl.MemoryBIO(), ssl.MemoryBIO()
        self.tls = context.wrap_bio(self.input, self.output, server_hostname="localhost")
        self.transfer(self.tls.do_handshake)

    def transfer(self, operation):
        while True:
            try:
                result = operation()
            except ssl.SSLWantReadError:
                self.stream.write(self.output.read())
                self.input.write(exact(self.stream.read, 1))
                if self.stream.received:
                    self.input.write(self.stream.read(16384))
            else:
                self.stream.write(self.output.read())
                return result

    def request(self, data, expected):
        assert self.transfer(lambda: self.tls.write(data)) == len(data)
        assert exact(lambda n: self.transfer(lambda: self.tls.read(n)), len(expected)) == expected

    def frame(self, payload, opcode=130):
        mask = os.urandom(4)
        self.request(bytes([opcode, 128 + len(payload)]) + mask + xor(mask, payload),
                     bytes([opcode, len(payload)]) + payload)


def reload(profile, secure, connect):
    """重新编译很大的规则表只占用引擎线程：新连接等待判定期间，已有的连接照常往返。"""
    # 编译挡住协议栈时，不论规则多少都只有一两次往返。机器慢时加大规则表，给往返留出时间。
    for count in (20000, 40000, 80000):
        frames, slowest, waited = compile_rules(count, profile, secure, connect)
        if frames >= 20:
            break
    assert frames >= 20, (frames, slowest, waited)
    print(f"PASS {frames} round trips on an open connection while {count} rules compile in {waited:.2f} s;",
          f"slowest {slowest * 1000:.0f} ms")


def compile_rules(count, profile, secure, connect):
    rules = [dict(id=str(i), type="suffix", value=f"n{i}.example.test", action="proxy", endpointID="first")
             for i in range(count)]
    staged = profile.with_suffix(".next")
    staged.write_text(json.dumps(dict(mode="proxy", rules=rules)))
    staged.replace(profile)
    fresh = connect(80)
    fresh.write(HTTP)
    started, frames, slowest = time.monotonic(), 0, 0
    while not fresh.received:
        before = time.monotonic()
        assert before - started < 15, "the new connection was never decided"
        secure.frame(b"meanwhile")
        frames, slowest = frames + 1, max(slowest, time.monotonic() - before)
    waited = time.monotonic() - started
    assert exact(fresh.read, len(RESPONSE)) == RESPONSE
    return frames, slowest, waited


@contextlib.contextmanager
def entry(args, upstream, token):
    command = [args.core, "client", "--server", f"127.0.0.1:{upstream}", "--port", "0",
               "--ca-file", FIXTURES / "tls-ca.pem", "--server-name", "localhost"]
    env = {"TUNNEL_TOKEN": base64.urlsafe_b64encode(token).rstrip(b"=").decode()}
    with subprocess.Popen(command, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True) as client:
        try:
            line = next(line for line in client.stdout if "已监听" in line)
            port = int(line.split("已监听 ", 1)[1].split()[0].split("（")[0].rpartition(":")[2])
            yield port
        finally:
            client.terminate()
            client.communicate(timeout=10)
    assert client.returncode == 0


def pending_auth(args):
    """真实入口已经收到 CONNECT，但出口还没有允许它提交 OPEN。"""
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    if not ssl.HAS_TLSv1_3 or not ssl.HAS_ALPN or not any(c["name"] == tunnel.CIPHER for c in context.get_ciphers()):
        raise SystemExit(f"{sys.executable}: 验证内核需要支持 TLS 1.3、ALPN 和 {tunnel.CIPHER} 的 Python")
    context.minimum_version = ssl.TLSVersion.TLSv1_3
    context.load_cert_chain(FIXTURES / "tls-server.pem", FIXTURES / "tls-server-key.pem")
    context.set_alpn_protocols([tunnel.TCP_ALPN])
    context.num_tickets = 0
    token = os.urandom(32)
    accepted = b"\0" + struct.pack("!I", 30000)
    opening = tunnel.address("192.0.2.1", 443)
    with socket.create_server(("127.0.0.1", 0)) as listener, entry(args, listener.getsockname()[1], token) as port:
        listener.settimeout(6)
        settings = dict(entries=[dict(id="entry", port=port)], defaultEntry="entry", networks=["192.0.2.0/24"])
        with utun.worker(args, settings) as dev:
            channels = {}
            for reset in (True, False):
                app = Stream(dev, channels, "192.0.2.1", 443)
                raw, _ = listener.accept()
                raw.settimeout(3)
                with context.wrap_socket(raw, server_side=True, suppress_ragged_eofs=False) as session:
                    assert session.selected_alpn_protocol() == tunnel.TCP_ALPN
                    assert tunnel.exact(session, 37)[:33] == tunnel.AUTH_VERSION + token
                    if reset:
                        app.send(dev, 20)
                        try:
                            assert session.recv(1) == b"", "expected TLS close_notify before AUTH reply"
                        except socket.timeout:
                            session.sendall(accepted)
                            raise AssertionError(("late OPEN after RST", tunnel.receive(session, len(opening))))
                        continue

                    app.write(b"request")
                    app.send(dev, 17)
                    while app.acked < app.seq:
                        app.pump()
                    session.sendall(accepted)
                    assert tunnel.receive(session, len(opening)) == opening
                    session.sendall(tunnel.data(b"\0"))
                    assert tunnel.receive(session, 7) == b"request"
                    assert tunnel.exact(session, 3) == tunnel.frame(tunnel.END)
                    session.sendall(tunnel.data(b"reply") + tunnel.frame(tunnel.END))
                    assert exact(app.read, 5) == b"reply" and app.read(1) == b""
                    session.unwrap().close()
    print("PASS real SOCKS entry during AUTH: RST cancels before OPEN, FIN preserves the reply")


def verify(args):
    pending_auth(args)
    with tempfile.TemporaryDirectory() as root, \
            endpoint("192.0.2.1") as first, endpoint("2001:db8::1") as second, \
            utun.worker(args, dict(utun.config(first.port, second.port), profilePath=root + "/profile")) as dev:
        channels = {}
        def connect(port, target=first):
            return Stream(dev, channels, target.ip, port)

        http = connect(80)
        http.write(HTTP)
        assert exact(http.read, len(RESPONSE)) == RESPONSE
        secure = TLS(connect(443, second))
        for _ in range(3):
            secure.request(HTTP, RESPONSE)
        key = base64.b64encode(os.urandom(16))
        accept = base64.b64encode(hashlib.sha1(key + MAGIC).digest())
        secure.request(WS + b"Sec-WebSocket-Key: " + key + b"\r\nSec-WebSocket-Version: 13\r\n\r\n",
                       UPGRADE + b"Sec-WebSocket-Accept: " + accept + b"\r\n\r\n")
        secure.frame(b"start")
        started = time.monotonic()
        print("PASS HTTP, verified HTTPS, persistent WebSocket over", secure.tls.version())

        stalled = connect(7001)
        assert first.waiting[7001].wait(4)
        reset = connect(7003)
        reset.write(b"once")
        assert reset.read(1) == b"" and first.calls.count(7003) == 1
        cancelled = connect(7002)
        assert first.waiting[7002].wait(4)
        cancelled.send(dev, 20)
        assert first.closed[7002].wait(3), "local cancellation did not release pending SOCKS socket"
        secure.frame(b"after reset")
        print("PASS server reset, no replay, immediate cancellation during SOCKS negotiation")

        # All flows share one packet pump. Interleave WSS echoes on this thread
        # so a slow bulk transfer cannot trip the test server's idle timeout.
        frames = 0
        next_frame = time.monotonic()

        def pulse():
            nonlocal frames, next_frame
            if time.monotonic() >= next_frame:
                secure.frame(os.urandom(64))
                frames += 1
                next_frame = time.monotonic() + .25

        data = os.urandom(args.mib * 1024 * 1024)
        digest = hashlib.sha256(data).digest()
        stream = connect(7004)
        stream.slow = True
        for offset in range(0, len(data), 8192):
            stream.write(data[offset:offset + 8192])
            pulse()
            time.sleep(.0003)
        stream.send(dev, 17)

        def read_bulk(n):
            pulse()
            return stream.read(n)

        assert exact(read_bulk, 32) == digest
        assert hashlib.sha256(exact(read_bulk, len(data))).digest() == digest
        assert stream.read(1) == b""
        secure.frame(b"after bulk")
        print("PASS", args.mib, "MiB each direction, SHA-256, slow sender/receiver, half-close")

        reload(Path(root) / "profile", secure, connect)
        while time.monotonic() - started < args.seconds:
            pulse()
            time.sleep(max(0, next_frame - time.monotonic()))
        assert first.closed[7001].wait(3), "SOCKS negotiation deadline missed"
        assert 45 <= first.elapsed[7001] <= 50, first.elapsed[7001]
        assert stalled.read(1) == b""
        secure.frame(b"after timeout")
        secure.frame(struct.pack("!H", 1000), opcode=136)
        assert second.calls == [443] and first.calls.count(7001) == first.calls.count(7002) == 1
        print("PASS SOCKS timeout", round(first.elapsed[7001], 2), "s and independent WSS session:", frames,
              "periodic messages,", round(time.monotonic() - started, 2), "seconds")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("core", type=Path)
    parser.add_argument("--mib", type=int, default=8)
    parser.add_argument("--seconds", type=int, default=50)
    args = parser.parse_args()
    if args.mib < 1 or args.seconds < 47:
        parser.error("Use --mib >= 1 and --seconds >= 47 to cover the real SOCKS timeout.")
    verify(args)
