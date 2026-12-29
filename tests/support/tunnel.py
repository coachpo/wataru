"""TCP 与数据报隧道协议的独立实现，按 core/docs/tcp.md 和 docs/packet.md 编写，不与内核共用代码。

TLS 由 OpenSSL 提供，与内核使用的 TLS 库相互独立。
"""

import asyncio
import base64
from contextlib import contextmanager
import ipaddress
import socket
import ssl
import struct
import threading

TCP_ALPN, PACKET_ALPN = "wataru/tcp-1", "wataru/packet-1"
AUTH_VERSION = b"\x01"
CIPHER = "TLS_CHACHA20_POLY1305_SHA256"
DATA, END, HEARTBEAT, CANCEL = range(4)


def frame(kind, payload=b""):
    return struct.pack("!BH", kind, len(payload)) + payload


def data(payload):
    return frame(DATA, payload)


def secret(text):
    return base64.urlsafe_b64decode(text.strip() + "=")


def address(host, port):
    """OPEN 中的目标。"""
    try:
        packed = ipaddress.ip_address(host).packed
        kind = b"\x01" if len(packed) == 4 else b"\x04"
    except ValueError:
        kind, packed = b"\x03", bytes([len(host.encode())]) + host.encode()
    return kind + packed + struct.pack("!H", port)


def exact(stream, length):
    result = bytearray()
    while len(result) < length:
        chunk = stream.recv(length - len(result))
        if not chunk:
            raise EOFError(f"{len(result)}/{length}")
        result.extend(chunk)
    return bytes(result)


def receive(tunnel, length):
    """读取一段应用字节，跳过心跳。"""
    payload = bytearray()
    while len(payload) < length:
        kind, size = struct.unpack("!BH", exact(tunnel, 3))
        if kind == HEARTBEAT:
            assert not size
            continue
        assert kind == DATA and size <= 16384, (kind, size)
        payload.extend(exact(tunnel, size))
    assert len(payload) == length
    return bytes(payload)


def dial(host, port, ca, name, alpn):
    """核对证书、TLS 版本、套件与 ALPN 之后的连接，尚未发送凭据。"""
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    context.minimum_version = ssl.TLSVersion.TLSv1_3
    context.load_verify_locations(cafile=ca)
    context.set_alpn_protocols([alpn])
    raw = socket.create_connection((host, port), timeout=8)
    tunnel = context.wrap_socket(raw, server_hostname=name)
    assert tunnel.selected_alpn_protocol() == alpn
    assert tunnel.cipher()[0] == CIPHER
    return tunnel


@contextmanager
def authenticated(profile, *, packet):
    """以客户端身份连接出口。离开时双方都必须已经结束应用数据。"""
    with open(profile["tokenFile"], encoding="ascii") as file:
        token = secret(file.read())
    alpn = PACKET_ALPN if packet else TCP_ALPN
    with dial(profile["address"], profile["port"], profile["caFile"], profile["serverName"], alpn) as tunnel:
        tunnel.sendall(AUTH_VERSION + token + struct.pack("!I", 90000))
        assert exact(tunnel, 5)[0] == 0
        yield tunnel
        assert exact(tunnel, 3) == frame(END)
        tunnel.unwrap().close()


class Session:
    """出口一侧的一条连接，供脚本逐字节控制。"""

    def __init__(self, reader, writer):
        self.reader, self.writer = reader, writer
        self.alpn = writer.get_extra_info("ssl_object").selected_alpn_protocol()
        self.buffer = b""
        self.beats = 0
        self.ended = False

    async def write(self, payload):
        self.writer.write(payload)
        await self.writer.drain()

    async def greet(self, token, lifetime=30000):
        """核对客户端的 AUTH，返回它声明的存活期限。"""
        hello = await self.reader.readexactly(37)
        assert hello[:33] == AUTH_VERSION + token, hello
        await self.write(b"\0" + struct.pack("!I", lifetime))
        return struct.unpack("!I", hello[33:])[0]

    async def next(self):
        """下一个非心跳帧，对端直接结束 TLS 时返回 `None`。"""
        while True:
            try:
                head = await self.reader.readexactly(3)
            except asyncio.IncompleteReadError as error:
                assert not error.partial, "帧头被截断"
                return None
            kind, size = struct.unpack("!BH", head)
            body = await self.reader.readexactly(size)
            assert size <= 16384 and (kind == DATA or not size), (kind, size)
            assert not self.ended or kind == HEARTBEAT, "END 之后仍有数据"
            if kind != HEARTBEAT:
                self.ended = kind == END
                return kind, body
            self.beats += 1

    async def read(self, length):
        while len(self.buffer) < length:
            kind, body = await self.next()
            assert kind == DATA, kind
            self.buffer += body
        taken, self.buffer = self.buffer[:length], self.buffer[length:]
        return taken

    async def rest(self):
        """客户端 END 之前的全部剩余字节。"""
        while (item := await self.next())[0] == DATA:
            self.buffer += item[1]
        assert item[0] == END, item
        taken, self.buffer = self.buffer, b""
        return taken


class Exit:
    """用脚本应答的出口，在自己的线程中运行。`script` 收到每条已完成 TLS 握手的连接。"""

    def __init__(self, certificate, key, script, protocols=(PACKET_ALPN, TCP_ALPN)):
        self.context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        self.context.minimum_version = ssl.TLSVersion.TLSv1_3
        self.context.load_cert_chain(certificate, key)
        self.context.set_alpn_protocols(protocols)
        # 不发会话票据：客户端在握手后立即关闭时，在途的票据会让这一端收到复位，读不到正常结尾。
        self.context.num_tickets = 0
        self.script = script
        self.sessions, self.failures, self.running = 0, [], set()
        self.loop = asyncio.new_event_loop()

    def __enter__(self):
        self.thread = threading.Thread(target=self.loop.run_forever, daemon=True)
        self.thread.start()
        listening = asyncio.start_server(self._serve, "127.0.0.1", 0, ssl=self.context)
        self.server = asyncio.run_coroutine_threadsafe(listening, self.loop).result(10)
        self.port = self.server.sockets[0].getsockname()[1]
        return self

    def __exit__(self, failure, *_):
        async def drain():
            self.server.close()
            await asyncio.gather(*self.running)
        asyncio.run_coroutine_threadsafe(drain(), self.loop).result(30)
        self.loop.call_soon_threadsafe(self.loop.stop)
        self.thread.join()
        if self.failures and failure is None:
            raise self.failures[0]

    async def _serve(self, reader, writer):
        self.sessions += 1
        self.running.add(asyncio.current_task())
        try:
            await asyncio.wait_for(self.script(Session(reader, writer)), 20)
        except Exception as error:
            self.failures.append(error)
        finally:
            writer.close()
