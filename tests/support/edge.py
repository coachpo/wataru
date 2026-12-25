"""Cloudflare 边缘的替身：回环 HTTPS 上的 WebSocket，直接转发到本机的出口。

连接它的是未经修改的官方 cloudflared。它不代表真实 Access 授权或公网可用性。
"""

import asyncio
import base64
import hashlib
import ssl
import struct
import threading

GUID = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11"


def frame(payload, opcode=2):
    size = len(payload)
    head = bytes([0x80 | opcode, size]) if size < 126 else bytes([0x80 | opcode, 126]) + struct.pack("!H", size)
    return head + payload


class Edge:
    """在自己的线程中运行，方法可以从测试线程直接调用。"""

    def __init__(self, certificate, key, exit_port, hostname="edge.twinferry.test"):
        self.context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        self.context.load_cert_chain(certificate, key)
        self.exit_port, self.hostname = exit_port, hostname.encode()
        self.upgrades = 0
        self.writers = set()
        self.server = None
        self.failures = []
        self.loop = asyncio.new_event_loop()
        threading.Thread(target=self.loop.run_forever, daemon=True).start()

    @property
    def active(self):
        return len(self.writers)

    def _call(self, work):
        return asyncio.run_coroutine_threadsafe(work, self.loop).result(10)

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
        returning = asyncio.create_task(self._return(upstream, writer))
        try:
            await self._forward(reader, writer, target)
        finally:
            returning.cancel()
            target.close()

    @staticmethod
    async def _return(upstream, writer):
        try:
            while data := await upstream.read(16384):
                writer.write(frame(data))
                await writer.drain()
        except OSError:
            pass
        writer.close()

    @staticmethod
    async def _forward(reader, writer, target):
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
                await target.drain()
