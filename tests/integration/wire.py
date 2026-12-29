"""内核与独立实现的隧道协议互通，两个方向都逐字节核对。只使用回环地址和公开夹具。

用法: python3 -IB tests/integration/wire.py --core wataru-core --lab wataru-lab
"""

import argparse
import asyncio
from contextlib import contextmanager
import json
import os
from pathlib import Path
import secrets
import socket
import ssl
import struct
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests/support"))
from tunnel import (AUTH_VERSION, CANCEL, END, HEARTBEAT, PACKET_ALPN, TCP_ALPN, Exit, address, authenticated, data, dial,
                    exact, frame, receive, secret)

FIXTURES = ROOT / "core/test/fixtures"
CERTIFICATE, KEY, CA = (str(FIXTURES / name) for name in ("tls-server.pem", "tls-server-key.pem", "tls-ca.pem"))
LO = "127.0.0.1"


class Lab:
    def __init__(self, args, work):
        self.core, self.lab = args.core.resolve(strict=True), args.lab.resolve(strict=True)
        self.token_file = work / "client.token"
        self.token_file.write_text(secrets.token_urlsafe(32))
        self.token = secret(self.token_file.read_text())

    @contextmanager
    def role(self, *args):
        with subprocess.Popen([self.core, *args, "--token-file", self.token_file, "--port", "0"], text=True,
                              env={"PATH": "/usr/bin:/bin"}, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE) as process:
            try:
                line = next(line for line in process.stdout if "已监听" in line)
                yield int(line.split("已监听 ", 1)[1].split()[0].split("（")[0].rpartition(":")[2])
            finally:
                process.terminate()
                process.communicate(timeout=10)
        assert process.returncode == 0

    def client(self, port, *options):
        return self.role("client", "--server", f"{LO}:{port}", "--ca-file", CA, "--server-name", "localhost", *options)


def socks(port, host, target):
    app = socket.create_connection((LO, port), timeout=10)
    app.sendall(b"\x05\x01\x00")
    assert exact(app, 2) == b"\x05\x00"
    app.sendall(b"\x05\x01\x00" + address(host, target))
    return app, exact(app, 10)[1]


def client_speaks_tcp(lab):
    """入口发出的字节与文档一致；应答无论怎样分段都按序还原，半关闭保留反方向。"""
    seen = []
    body = os.urandom(70000)

    async def script(session):
        assert session.alpn == TCP_ALPN
        assert await session.greet(lab.token, 1500) == 4000
        opening = address("exit.test", 443) if not seen else address("2001:db8::7", 8443)
        assert await session.read(len(opening)) == opening
        seen.append(opening)
        # RESULT 与业务字节跨任意边界，逐字节写入也必须还原。
        wire = data(b"") + data(b"\0" + body[:5]) + frame(HEARTBEAT) + data(body[5:300])
        for byte in wire:
            session.writer.write(bytes([byte]))
        await session.write(data(body[300:16684]) + data(body[16684:]))
        assert await session.rest() == b"upload" * 5000
        await session.write(data(b"after the client ended") + frame(END))
        assert await session.reader.read() == b"", "双向 END 之后只应关闭 TLS"

    body = body[:32000]
    with Exit(CERTIFICATE, KEY, script) as exit, lab.client(exit.port, "--heartbeat-timeout", "4000") as port:
        for host, target in (("exit.test", 443), ("2001:db8::7", 8443)):
            app, reply = socks(port, host, target)
            with app:
                assert reply == 0
                assert exact(app, len(body)) == body
                app.sendall(b"upload" * 5000)
                app.shutdown(socket.SHUT_WR)
                assert exact(app, 22) == b"after the client ended" and app.recv(1) == b""
    assert len(seen) == 2


def client_reports_refusals(lab):
    """目标状态原样交给应用；截断必须表现为错误；错误的服务端得不到凭据。"""
    for code in range(1, 9):
        async def refuse(session):
            await session.greet(lab.token)
            await session.read(len(address("exit.test", 80)))
            # 出口写完状态和 END 就关闭，不等客户端。
            await session.write(data(bytes([code])) + frame(END))

        with Exit(CERTIFICATE, KEY, refuse) as exit, lab.client(exit.port) as port:
            app, reply = socks(port, "exit.test", 80)
            app.close()
            assert reply == code, (reply, code)
            assert exit.sessions == 1

    async def truncate(session):
        await session.greet(lab.token)
        await session.read(len(address("exit.test", 80)))
        await session.write(data(b"\0partial"))
        # 应用确认已经接通之后才截断。
        assert await session.read(2) == b"go"

    with Exit(CERTIFICATE, KEY, truncate) as exit, lab.client(exit.port) as port:
        app, reply = socks(port, "exit.test", 80)
        with app:
            assert reply == 0
            app.sendall(b"go")
            try:
                while app.recv(100):
                    pass
            except ConnectionResetError:
                pass
            else:
                raise AssertionError("截断的响应被当成正常结束")
        assert exit.sessions == 1, "已交接的业务被重放"

    async def reject(session):
        assert len(await session.reader.readexactly(37)) == 37
        await session.write(b"\x01")

    async def silent(session):
        # 握手本身可以完成，但没有协商出隧道协议。
        assert session.alpn is None and await session.reader.read() == b"", "协议不符时仍收到数据"

    for script, protocols in ((reject, (TCP_ALPN,)), (silent, ("wataru/tcp-2",))):
        with Exit(CERTIFICATE, KEY, script, protocols) as exit, lab.client(exit.port) as port:
            app, reply = socks(port, "exit.test", 80)
            app.close()
            assert reply == 1 and exit.sessions <= 1, (reply, exit.sessions)


def client_beats(lab):
    """心跳按双方较短期限的三分之一发送，数据方向繁忙也不停。"""
    async def script(session):
        await session.greet(lab.token, 900)
        await session.read(len(address("exit.test", 80)))
        await session.write(data(b"\0"))
        loop = asyncio.get_running_loop()
        began = loop.time()
        reading = asyncio.create_task(session.next())
        while session.beats < 5:
            await session.write(frame(HEARTBEAT))
            await asyncio.sleep(0.05)
            assert loop.time() - began < 6, session.beats
        assert loop.time() - began > 1.1, "心跳过密"
        reading.cancel()

    with Exit(CERTIFICATE, KEY, script) as exit, lab.client(exit.port, "--heartbeat-timeout", "60000") as port:
        app, reply = socks(port, "exit.test", 80)
        with app:
            assert reply == 0
            try:
                app.recv(1)
            except ConnectionResetError:
                pass


def client_speaks_packets(lab):
    """数据报客户端的线上字节、报文边界、取消，以及不支持数据报的出口。"""
    datagrams = [b"", b"x", os.urandom(40000)]
    wire = b"".join(struct.pack("!H", len(packet)) + packet for packet in datagrams)
    request = {"kind": "udp", "target": {"host": "exit.test", "port": 53}}

    def run(port, request, payload=b""):
        return subprocess.run([lab.lab, "stream", str(port), CA, lab.token_file, json.dumps(request)], input=payload,
                              capture_output=True, timeout=30)

    async def script(session):
        assert session.alpn == PACKET_ALPN
        await session.greet(lab.token)
        kind = await session.read(1)
        assert await session.read(2) == b"\0\0"
        if kind == b"\0":
            await session.write(data(b"\0\x03\x05\0"))
            assert await session.rest() == b""
            seen.append("probe")
            return await session.write(frame(END))
        assert kind == b"\x01", kind
        opening = address("exit.test", 53)
        assert await session.read(len(opening)) == opening
        seen.append("udp")
        await session.write(data(b"\0\x03\x05\0" + wire[:1]))
        if cancelled:
            assert await session.next() == (CANCEL, b"")
            seen.append("cancel")
            return
        await session.write(data(wire[1:16000]) + data(wire[16000:30000]) + data(wire[30000:]))
        assert await session.rest() == wire
        await session.write(frame(END))
        assert await session.reader.read() == b""
        seen.append("end")

    for cancelled in (None, "destroy", "abort"):
        seen = []
        with Exit(CERTIFICATE, KEY, script) as exit:
            result = run(exit.port, {**request, "cancel": cancelled}, wire)
            assert result.returncode == 0, result.stderr.decode()
            assert result.stdout == (b"" if cancelled else wire)
        assert seen == ["probe", "udp", "cancel" if cancelled else "end"], (cancelled, seen)
        assert exit.sessions == 2, (cancelled, exit.sessions)

    async def closes(session):
        assert session.alpn is None and await session.reader.read() == b"", "没有协商出数据报协议时不得发送凭据"

    with Exit(CERTIFICATE, KEY, closes, (TCP_ALPN,)) as exit:
        result = run(exit.port, request)
        assert result.returncode != 0 and b"ERR_TUNNEL_ALPN" in result.stderr, result.stderr.decode()
    assert exit.sessions == 1, "协议不符后重新拨号"


def exit_answers(lab):
    """独立客户端连接内核出口：两种协议的业务、拒绝和认证失败。"""
    options = ("--cert-file", CERTIFICATE, "--key-file", KEY, "--host", LO, "--udp", "1")
    with lab.role("server", *options) as port:
        profile = {"address": LO, "port": port, "caFile": CA, "serverName": "localhost", "tokenFile": lab.token_file}
        payload = os.urandom(100000)
        with socket.create_server((LO, 0)) as target, authenticated(profile, packet=False) as tunnel:
            target.settimeout(10)
            for byte in data(address(LO, target.getsockname()[1])):
                tunnel.sendall(bytes([byte]))
            assert receive(tunnel, 1) == b"\0"
            with target.accept()[0] as upstream:
                for start in range(0, len(payload), 16384):
                    tunnel.sendall(data(payload[start:start + 16384]))
                tunnel.sendall(frame(HEARTBEAT) + frame(END))
                assert exact(upstream, len(payload)) == payload and upstream.recv(1) == b""
                upstream.sendall(payload)
                upstream.shutdown(socket.SHUT_WR)
                assert receive(tunnel, len(payload)) == payload
        with socket.socket(type=socket.SOCK_DGRAM) as target, authenticated(profile, packet=True) as tunnel:
            target.bind((LO, 0))
            target.settimeout(10)
            tunnel.sendall(data(b"\x01\0\0" + address(*target.getsockname())))
            assert receive(tunnel, 4) == b"\0\x01\0\0"
            tunnel.sendall(data(b"\0\0\0") + data(b"\x03abc"))
            for expected in (b"", b"abc"):
                message, peer = target.recvfrom(100)
                assert message == expected
                target.sendto(message[::-1], peer)
            assert receive(tunnel, 7) == b"\0\0\0\x03cba"
            tunnel.sendall(frame(END))
        with authenticated(profile, packet=False) as tunnel, socket.create_server((LO, 0)) as closed:
            unused = closed.getsockname()[1]
            closed.close()
            tunnel.sendall(data(address(LO, unused)))
            assert receive(tunnel, 1) == b"\x05"
        for alpn in (TCP_ALPN, PACKET_ALPN):
            for version, token, reply in ((AUTH_VERSION, bytes(32), b"\x01"), (b"\x02", lab.token, b"")):
                with dial(LO, port, CA, "localhost", alpn) as tunnel:
                    tunnel.sendall(version + token + b"\0\0\x10\0")
                    try:
                        assert tunnel.recv(10) == reply
                    except ssl.SSLEOFError:
                        assert not reply


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--core", type=Path, required=True)
    parser.add_argument("--lab", type=Path, required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="wataru-wire-") as work:
        lab = Lab(args, Path(work))
        for check in (client_speaks_tcp, client_reports_refusals, client_beats, client_speaks_packets, exit_answers):
            check(lab)
            print("通过", check.__doc__.split("。")[0], flush=True)


if __name__ == "__main__":
    main()
