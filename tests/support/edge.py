"""Cloudflare 边缘的替身：回环 HTTPS 上的 WebSocket，直接转发到本机的出口。

连接它的是未经修改的官方 cloudflared。它不代表真实 Access 授权或公网可用性。
"""

import asyncio
import base64
from dataclasses import dataclass
import hashlib
import ssl
import struct
import threading

GUID = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11"


def frame(payload, opcode=2):
    size = len(payload)
    head = bytes([0x80 | opcode, size]) if size < 126 else bytes([0x80 | opcode, 126]) + struct.pack("!H", size)
    return head + payload


@dataclass(eq=False)
class Traffic:
    up: int = 0
    down: int = 0


class Edge:
    """在自己的线程中运行，方法可以从测试线程直接调用。"""

    def __init__(self, certificate, key, exit_port, hostname="edge.wataru.test"):
        self.context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        self.context.load_cert_chain(certificate, key)
        self.exit_port, self.hostname = exit_port, hostname.encode()
        self.upgrades = 0
        self.writers = set()
        self.transfers = set()
        self.server = None
        self.failures = []
        self.loop = asyncio.new_event_loop()
        self.thread = threading.Thread(target=self._run, daemon=True)
        self.thread.start()

    def _run(self):
        with asyncio.Runner(loop_factory=lambda: self.loop):
            self.loop.run_forever()

    @property
    def active(self):
        return len(self.writers)

    def _call(self, work):
        return asyncio.run_coroutine_threadsafe(work, self.loop).result(10)

    def observe(self):
        """只跟踪此刻在转发的 WSS；同一条连接的双向增量都须覆盖后续业务。"""
        async def sample(transfers):
            return {flow: (flow.up, flow.down) for flow in transfers}

        before = self._call(sample(self.transfers))
        assert before, "没有活动的 WebSocket 转发"

        def verify(size):
            after = self._call(sample(before))
            changes = [(up - before[flow][0], down - before[flow][1]) for flow, (up, down) in after.items()]
            assert any(min(pair) >= size for pair in changes), f"WSS 双向载荷不足 {size} 字节：{changes}"

        return verify

    def start(self):
        async def listen():
            self.server = await asyncio.start_server(self._serve, "127.0.0.1", 443, ssl=self.context)
        self._call(listen())

    def stop(self):
        """端口消失，现有连接立即断开。"""
        async def cut():
            if self.server:
                self.server.close()
                self.server = None
            for writer in list(self.writers):
                writer.transport.abort()
        self._call(cut())
        if self.failures:
            raise self.failures[0]

    def close(self):
        """与可重启的 stop 不同，最终退出时也要回收转发任务和事件循环。"""
        try:
            self.stop()
        finally:
            self.loop.call_soon_threadsafe(self.loop.stop)
            self.thread.join()

    async def _serve(self, reader, writer):
        self.writers.add(writer)
        try:
            await self._upgrade(reader, writer)
        except (OSError, asyncio.IncompleteReadError):
            pass
        except AssertionError as error:
            self.failures.append(error)
        finally:
            self.writers.discard(writer)
            writer.close()

    async def _upgrade(self, reader, writer):
        lines = (await reader.readuntil(b"\r\n\r\n")).split(b"\r\n")[1:]
        pairs = (line.partition(b":") for line in lines)
        headers = {name.strip().lower(): value.strip() for name, _, value in pairs}
        assert headers[b"host"] == self.hostname, headers
        accept = base64.b64encode(hashlib.sha1(headers[b"sec-websocket-key"] + GUID).digest())
        self.upgrades += 1
        writer.write(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n"
                     b"Sec-WebSocket-Accept: " + accept + b"\r\n\r\n")
        upstream, target = await asyncio.open_connection("127.0.0.1", self.exit_port)
        flow = Traffic()
        self.transfers.add(flow)
        returning = asyncio.create_task(self._return(upstream, writer, flow))
        try:
            await self._forward(reader, writer, target, flow)
        finally:
            self.transfers.remove(flow)
            returning.cancel()
            target.close()

    @staticmethod
    async def _return(upstream, writer, flow):
        try:
            while data := await upstream.read(16384):
                writer.write(frame(data))
                flow.down += len(data)
                await writer.drain()
        except OSError:
            pass
        writer.close()

    @staticmethod
    async def _forward(reader, writer, target, flow):
        while True:
            first, second = await reader.readexactly(2)
            assert second & 0x80, "客户端的 WebSocket 帧必须带掩码"
            size = second & 127
            if size == 126:
                size, = struct.unpack("!H", await reader.readexactly(2))
            elif size == 127:
                size, = struct.unpack("!Q", await reader.readexactly(8))
            mask = await reader.readexactly(4)
            data = await reader.readexactly(size)
            key = (mask * (size // 4 + 1))[:size]
            data = (int.from_bytes(data, "big") ^ int.from_bytes(key, "big")).to_bytes(size, "big")
            opcode = first & 15
            if opcode == 8:
                return
            if opcode == 9:
                writer.write(frame(data, 10))
            else:
                assert opcode in (0, 2), "只接受二进制帧和续帧"
                target.write(data)
                flow.up += len(data)
                await target.drain()
