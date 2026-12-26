"""隔离的 QUIC 双端与 Linux TUN 入口；stdin/stdout 是数据报隧道客户端的长度前缀通道。"""

import asyncio
from collections import Counter
from contextlib import contextmanager, ExitStack
import fcntl
import json
import os
from pathlib import Path
import socket
import struct
import subprocess
import sys
import time

from aioquic.asyncio import connect, serve
from aioquic.quic.configuration import QuicConfiguration


ROOT = Path(__file__).resolve().parents[2]
CERTS = ROOT / "core/test/fixtures"
PORT = 38443
MTU = 1280
LEFT = {4: "10.77.0.2", 6: "fd77:7761:7461:7275::2"}
RIGHT = {4: "10.77.0.1", 6: "fd77:7761:7461:7275::1"}
LOCAL = {4: "127.0.0.1", 6: "::1"}


def ip(*args):
    subprocess.run(["ip", *args], check=True)


@contextmanager
def ingress(version):
    # 同一网络命名空间中的两端默认会在内核本机短路。只让本机发出的两个精确目标
    # 优先查各自的 TUN 表，从接口注入的回包仍走 local。离开前恢复初始 rule。
    if not Path("/.dockerenv").exists() or set(os.listdir("/sys/class/net")) != {"lo", "wataru0"}:
        raise RuntimeError("必须仅有容器回环和已协商的出口 TUN")
    family = f"-{version}"
    with ExitStack() as cleanup:
        fd = os.open("/dev/net/tun", os.O_RDWR | os.O_NONBLOCK)
        cleanup.callback(os.close, fd)
        fcntl.ioctl(fd, 0x400454CA, struct.pack("16sH22x", b"wataruclient", 0x9001))  # TUNSETIFF, TUN|NO_PI|TUN_EXCL
        prefix = "/32" if version == 4 else "/128"
        flags = [] if version == 4 else ["nodad"]
        ip(family, "address", "add", LEFT[version] + prefix, "dev", "wataruclient", *flags)
        ip("link", "set", "wataruclient", "mtu", str(MTU), "up")
        for num, device, destination, source in (
            (1, "wataruclient", RIGHT[version], LEFT[version]),
            (2, "wataru0", LEFT[version], RIGHT[version]),
        ):
            table = str(100 + num)
            route = (destination, "dev", device, "src", source, "table", table)
            ip(family, "route", "add", *route)
            cleanup.callback(ip, family, "route", "del", *route)
            rule = ("pref", str(num), "iif", "lo", "to", destination, "table", table)
            ip(family, "rule", "add", *rule)
            cleanup.callback(ip, family, "rule", "del", *rule)
        ip(family, "rule", "add", "pref", "3", "table", "local")
        cleanup.callback(ip, family, "rule", "del", "pref", "3", "table", "local")
        ip(family, "rule", "del", "pref", "0", "table", "local")
        cleanup.callback(ip, family, "rule", "add", "pref", "0", "table", "local")
        yield fd


async def io(fd, operation, *, write=False):
    loop = asyncio.get_running_loop()
    add, remove = (loop.add_writer, loop.remove_writer) if write else (loop.add_reader, loop.remove_reader)
    while True:
        try:
            return operation()
        except BlockingIOError:
            ready = loop.create_future()
            add(fd, lambda: ready.done() or ready.set_result(None))
            try:
                await ready
            finally:
                remove(fd)
        await asyncio.sleep(0)


async def read_exact(size):
    data = b""
    while len(data) < size:
        chunk = await io(0, lambda: os.read(0, size - len(data)))
        if not chunk:
            raise EOFError("数据报隧道意外关闭")
        data += chunk
    return data


class Pump:
    def __init__(self, kind, version, cleanup):
        self.counts = Counter()
        self.version = version
        self.kind = kind
        self.peer = None
        if kind == "ip":
            self.fd = cleanup.enter_context(ingress(version))
            self.destination = RIGHT[version], PORT
        else:
            family = socket.AF_INET if version == 4 else socket.AF_INET6
            self.sock = cleanup.enter_context(socket.socket(family, socket.SOCK_DGRAM))
            self.sock.bind((LOCAL[version], 0))
            self.sock.setblocking(False)
            self.fd = self.sock.fileno()
            self.destination = self.sock.getsockname()[:2]

    def measure(self, direction, data):
        protocol = "udp"
        if self.kind == "ip":
            assert 20 <= len(data) <= MTU
            assert data[0] >> 4 == self.version
            number = data[9 if self.version == 4 else 6]
            protocol = {6: "tcp", 17: "udp"}[number]
        self.counts[f"{direction}_{protocol}"] += len(data)

    def outgoing(self):
        if self.kind == "ip":
            return os.read(self.fd, MTU + 1)
        data, peer = self.sock.recvfrom(65535)
        assert self.peer is None or self.peer == peer
        self.peer = peer
        return data

    async def upload(self):
        while True:
            data = await io(self.fd, self.outgoing)
            if self.kind == "ip" and data[0] >> 4 == 6 and data[24] == 255:
                # 测试接口自己的组播成员声明不是发往出口的业务。
                continue
            self.measure("tx", data)
            remaining = struct.pack("!H", len(data)) + data
            while remaining:
                count = await io(1, lambda: os.write(1, remaining), write=True)
                remaining = remaining[count:]

    async def download(self):
        while True:
            size = int.from_bytes(await read_exact(2), "big")
            data = await read_exact(size)
            self.measure("rx", data)
            if self.kind == "ip":
                count = await io(self.fd, lambda: os.write(self.fd, data), write=True)
            else:
                count = await io(self.fd, lambda: self.sock.sendto(data, self.peer), write=True)
            assert count == len(data)


async def transact(reader, writer, block):
    writer.write(block)
    writer.write_eof()
    assert await reader.read() == block


async def dns(pump, cases):
    family = socket.AF_INET if pump.version == 4 else socket.AF_INET6
    loop = asyncio.get_running_loop()
    with socket.socket(family, socket.SOCK_DGRAM) as client, socket.socket(family, socket.SOCK_DGRAM) as server:
        resolver = RIGHT[pump.version], 53
        server.bind(resolver)
        client.setblocking(False)
        server.setblocking(False)
        for request, response in cases:
            question = bytes.fromhex(request)
            answer = bytes.fromhex(response)
            await loop.sock_sendto(client, question, resolver)
            data, peer = await loop.sock_recvfrom(server, 512)
            assert data == question and peer[0] == LEFT[pump.version]
            await loop.sock_sendto(server, answer, peer)
            data, source = await loop.sock_recvfrom(client, 512)
            assert data == answer and source[:2] == resolver
    assert pump.counts["tx_udp"] and pump.counts["rx_udp"]
    result = dict(pump.counts)
    pump.counts.clear()
    return result


async def exercise(pump, protocol):
    host = RIGHT[pump.version] if pump.kind == "ip" else LOCAL[pump.version]
    blocks = [os.urandom(64 * 1024 + n) for n in range(4)]
    received = []
    start = time.monotonic()

    async def echo(reader, writer):
        data = await reader.read()
        received.append(data)
        writer.write(data)
        writer.write_eof()
        if protocol == "tcp":
            writer.close()

    async with asyncio.TaskGroup() as group:
        def accept(reader, writer):
            group.create_task(echo(reader, writer))

        if protocol == "tcp":
            async def request(block):
                reader, writer = await asyncio.open_connection(host, PORT)
                try:
                    await transact(reader, writer, block)
                finally:
                    writer.close()
                    await writer.wait_closed()

            async with await asyncio.start_server(accept, host, PORT):
                await asyncio.gather(*(request(block) for block in blocks))
        else:
            alpn = ["wataru-quic-test"]
            server = QuicConfiguration(is_client=False, alpn_protocols=alpn)
            server.load_cert_chain(CERTS / "tls-server.pem", CERTS / "tls-server-key.pem")
            client = QuicConfiguration(is_client=True, alpn_protocols=alpn, server_name="localhost")
            client.load_verify_locations(cafile=str(CERTS / "tls-ca.pem"))
            listener = await serve(host, PORT, configuration=server, stream_handler=accept)
            try:
                async with connect(*pump.destination, configuration=client) as session:
                    async def request(block):
                        reader, writer = await session.create_stream()
                        await transact(reader, writer, block)

                    await asyncio.gather(*(request(block) for block in blocks))
                    await session.ping()
            finally:
                listener.close()

    assert sorted(received) == sorted(blocks)
    payload = sum(map(len, blocks))
    for direction in ("tx", "rx"):
        assert pump.counts[f"{direction}_{protocol}"] > payload, "数据没有完整经过数据报隧道"
    return {"bytes": payload, "elapsedMs": round((time.monotonic() - start) * 1000)}


async def main(kind, version, dns_cases):
    if not __debug__:
        raise RuntimeError("必须开启 Python 断言")
    assert kind in ("ip", "udp") and version in (4, 6)
    os.set_blocking(0, False)
    os.set_blocking(1, False)
    with ExitStack() as cleanup:
        pump = Pump(kind, version, cleanup)
        async with asyncio.TaskGroup() as group:
            workers = [group.create_task(pump.upload()), group.create_task(pump.download())]
            result = {"kind": kind, "version": version, "wireBytes": pump.counts}
            if kind == "ip":
                if dns_cases:
                    result["dnsWireBytes"] = await dns(pump, dns_cases)
                result["tcp"] = await exercise(pump, "tcp")
            result["quic"] = await exercise(pump, "udp")
            for worker in workers:
                worker.cancel()
    os.write(3, json.dumps(result).encode())


if __name__ == "__main__":
    asyncio.run(asyncio.wait_for(main(sys.argv[1], int(sys.argv[2]), json.loads(sys.argv[3])), 90))
