"""系统扩展一侧的本机通道。用 Python 的 TLS 独立实现，不与内核共用代码；需要支持 TLS 1.3 的 OpenSSL。"""

import base64
import ipaddress
import json
import os
import select
import socket
import ssl
import struct


def exactly(stream, length):
    data = bytearray()
    while len(data) < length:
        block = stream.recv(length - len(data))
        if not block:
            raise EOFError(f"通道提前结束：{len(data)}/{length}")
        data += block
    return bytes(data)


def connect(settings, timeout=10):
    """只信任这一代的叶证书。尚未出示令牌。"""
    certificate = base64.b64decode(settings["certificate"])
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    context.minimum_version = ssl.TLSVersion.TLSv1_3
    context.verify_flags |= ssl.VERIFY_X509_PARTIAL_CHAIN
    context.load_verify_locations(cadata=certificate)
    context.set_alpn_protocols(["wataru/local-1"])
    raw = socket.create_connection(("127.0.0.1", settings["bridgePort"]), timeout)
    channel = context.wrap_socket(raw, server_hostname="127.0.0.1")
    assert channel.selected_alpn_protocol() == "wataru/local-1"
    assert channel.cipher()[0] == "TLS_CHACHA20_POLY1305_SHA256"
    assert channel.getpeercert(True) == certificate
    return channel


def authenticate(settings, timeout=10):
    """令牌得到接受之后才返回。"""
    channel = connect(settings, timeout)
    channel.sendall(base64.b64decode(settings["token"]))
    # 确认必须单独到达，不能截下首字节再把同批内容当作请求的应答。
    if channel.recv(65536) != b"\0":
        channel.close()
        raise AssertionError("令牌被拒绝或确认夹带数据")
    return channel


class Channel:
    """一条已得到应答的请求。`reply` 是首行应答，之后的字节由请求类型决定。"""

    def __init__(self, settings, kind, *, accept=True, **fields):
        self.tls = authenticate(settings)
        self.tls.sendall(json.dumps({"kind": kind, **fields}).encode() + b"\n")
        self.reply = self.line()
        if accept:
            assert self.reply["ok"], self.reply

    def line(self):
        data = bytearray()
        while not data.endswith(b"\n"):
            data += exactly(self.tls, 1)
        return json.loads(data)

    def send(self, packet):
        self.tls.sendall(struct.pack("!H", len(packet)) + packet)

    def receive(self):
        return exactly(self.tls, struct.unpack("!H", exactly(self.tls, 2))[0])

    def ended(self, *, updates=False):
        """对端结束或复位通道时返回。期间不得再有数据，`updates` 允许还有已经排好的整行更新。"""
        data = b""
        try:
            while block := self.tls.recv(65536):
                data += block
        except (ConnectionError, ssl.SSLError):
            pass
        rest = data.split(b"\n") if updates else [data]
        assert not rest.pop(), "通道结束前仍有数据"
        assert all(json.loads(line)["ok"] for line in rest), data
        self.close()

    def relay(self, source, sink):
        """把描述符 `source` 的字节送入通道，并把回来的字节交给 `sink`，直到双方都正常结束。

        同一个 TLS 对象不能由两个线程同时读写，两个方向在这里轮流推进。
        """
        self.tls.setblocking(False)
        waiting, sending = b"", True
        while True:
            readable, _, _ = select.select([self.tls, *([source] if sending and not waiting else [])],
                                           [self.tls] if waiting else [], [])
            if source in readable:
                waiting = os.read(source, 65536)
                if not waiting:
                    sending = False
                    try:
                        # 只发出 close_notify。先结束发送，已经在途的回包仍须送达。
                        self.tls.unwrap()
                    except (ssl.SSLWantReadError, ssl.SSLWantWriteError):
                        pass
                    else:
                        # 对端的结束已经先到，不会再有回包。
                        return self.close()
            if waiting:
                try:
                    waiting = waiting[self.tls.send(waiting):]
                except (ssl.SSLWantReadError, ssl.SSLWantWriteError):
                    pass
            try:
                while data := self.tls.recv(65536):
                    sink(data)
            except ssl.SSLWantReadError:
                continue
            except ssl.SSLZeroReturnError:
                pass
            assert not sending, "对端提前结束会话"
            self.close()
            return

    def finish(self):
        """正常结束会话，等对端也结束。"""
        with open(os.devnull, "rb") as nothing:
            self.relay(nothing.fileno(), lambda data: None)

    def close(self):
        self.tls.close()


def covers(prefixes, address):
    """地址是否落在给定的路由前缀之内。"""
    address = ipaddress.ip_address(address)
    networks = map(ipaddress.ip_network, prefixes)
    return any(address in network for network in networks if network.version == address.version)
