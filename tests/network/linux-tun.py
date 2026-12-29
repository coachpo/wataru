"""隔离 Linux 的真实 TUN、内核分片重组、路由、NAT 和断开恢复。"""

import contextlib
import fcntl
import importlib
import os
from pathlib import Path
import select
import shutil
import signal
import socket
import struct
import subprocess
import sys
import time


echo = importlib.import_module("linux-echo")
# 实验对端与受管实例都承载 IP 会话，标准输入输出与 TUN 组件的格式相同。
CLIENTS = {
    "managed": [sys.executable, "-IB", "tests/network/managed-tun.py"],
    "direct": [os.environ.get("WATARU_LAB", "wataru-lab"), "tun"],
}
NETWORK = "networking/packet/linux/tun-network"
INTERFACE = Path("/sys/class/net/wataru0")
UNPRIVILEGED = dict(user=65534, group=65534, extra_groups=[])


def command(*args, success=True):
    p = subprocess.run(args, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    assert (p.returncode == 0) == success, (args, p.returncode, p.stdout, p.stderr)
    return p.stdout if success else p.stderr


def frame(data):
    return struct.pack("!H", len(data)) + data


def receive(proc):
    head = proc.stdout.read(2)
    assert len(head) == 2, "unexpected EOF"
    length = int.from_bytes(head, "big")
    data = proc.stdout.read(length)
    assert len(data) == length
    return data


def check_released():
    deadline = time.monotonic() + 3
    while INTERFACE.exists() and time.monotonic() < deadline:
        time.sleep(0.01)
    assert not INTERFACE.exists()
    for version in (4, 6):
        routes = command("ip", f"-{version}", "route", "show", "table", "all")
        assert "wataru0" not in routes


@contextlib.contextmanager
def session(*args, rejection=None):
    with subprocess.Popen(args, **UNPRIVILEGED, start_new_session=True,
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE if rejection else None) as proc:
        try:
            assert receive(proc) == b""
            yield proc
            if rejection:
                # 必须在 stdin 仍打开时观察到拒绝，否则 EOF 本身会触发计划中的 SIGKILL。
                deadline = time.monotonic() + 5
                log = bytearray()
                while rejection not in log:
                    if not select.select([proc.stderr], [], [], max(0, deadline - time.monotonic()))[0]:
                        break
                    chunk = os.read(proc.stderr.fileno(), 4096)
                    if not chunk:
                        break
                    log.extend(chunk)
                assert rejection in log, log
            proc.stdin.close()
            status = proc.wait(timeout=5)
            assert (status > 0 if rejection else status == 0), status
        finally:
            if proc.poll() is None:
                os.killpg(proc.pid, signal.SIGKILL)
    check_released()


def helper_lifecycle(helper):
    args = [helper, "--mtu", "1280"]
    # 不能只在检查后看接口是否存在；用链路通知排除短暂创建再删除。
    with socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, socket.NETLINK_ROUTE) as watch:
        watch.bind((0, 1))  # RTMGRP_LINK
        plain = Path(helper).with_name("without-cap")
        try:
            shutil.copyfile(helper, plain)
            plain.chmod(0o755)
            p = subprocess.run([plain, "--check"], **UNPRIVILEGED, capture_output=True)
            assert p.returncode == 1 and b"CAP_NET_ADMIN" in p.stderr
        finally:
            plain.unlink(missing_ok=True)
        p = subprocess.run([helper, "--check"], **UNPRIVILEGED, capture_output=True)
        assert p.returncode == 0 and not p.stdout and not p.stderr, p
        while select.select([watch], [], [], 0)[0]:
            assert b"wataru0" not in watch.recv(65535)
    for bad_mtu in ("1279", "9001"):
        p = subprocess.run([helper, "--mtu", bad_mtu], **UNPRIVILEGED, capture_output=True)
        assert p.returncode == 2 and b"invalid MTU" in p.stderr and not p.stdout
    # 不能在授予能力后的收包循环中保留管理能力。首包直接送 IPv6，不等 DAD。
    with session(*args) as proc:
        body = os.urandom(1232)
        proc.stdin.write(frame(echo.request(6, body)))
        proc.stdin.flush()
        echo.verify(receive(proc), 6, body)
        status = Path(f"/proc/{proc.pid}/status").read_text()
        for field in ("CapEff", "CapPrm", "CapAmb"):
            assert f"{field}:\t0000000000000000" in status
        assert "NoNewPrivs:\t1" in status

    p = subprocess.Popen(args, **UNPRIVILEGED, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    with p:
        assert receive(p) == b""
        p.kill()
        assert p.wait(timeout=3) == -signal.SIGKILL
    check_released()

    wrong_source = echo.packet("10.77.0.3", echo.SERVER[4], 17, b"")
    for data, reason in [
        (b"\x00", b"truncated IP frame"),
        (struct.pack("!H", 1281), b"invalid IP frame length"),
        (frame(wrong_source), b"invalid IP packet or source"),
    ]:
        p = subprocess.run(args, **UNPRIVILEGED, input=data, capture_output=True, timeout=5)
        assert p.returncode != 0 and reason in p.stderr, (p.returncode, p.stderr)
        check_released()
    print("helper: IPv6 first packet, privilege drop, EOF, SIGKILL, malformed and spoofed frames OK")


def udp(source, dest, sport, dport, payload):
    length = 8 + len(payload)
    header = struct.pack("!HHHH", sport, dport, length, 0)
    check = echo.checksum(echo.pseudo(source, dest, 17, length) + header + payload)
    return header[:6] + struct.pack("!H", check or 65535) + payload


def backpressure(helper):
    with session(helper, "--mtu", "9000") as proc, socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as receiver:
        # 写满下行管道（最小容量取决于内核页大小）后，上行仍须能访问另一目标。
        size = fcntl.fcntl(proc.stdout, fcntl.F_SETPIPE_SZ, 4096)
        payloads = [os.urandom(8952) for _ in range(size // 9002 + 1)]
        for payload in payloads:
            proc.stdin.write(frame(echo.request(6, payload)))
        proc.stdin.flush()
        assert select.select([proc.stdout], [], [], 3)[0]
        source, dest = echo.CLIENT[4], echo.SERVER[4]
        receiver.bind((dest, 0))
        receiver.settimeout(3)
        data = udp(source, dest, 40001, receiver.getsockname()[1], b"new packet")
        proc.stdin.write(frame(echo.packet(source, dest, 17, data)))
        proc.stdin.flush()
        assert receiver.recvfrom(1024) == (b"new packet", (source, 40001))
        for payload in payloads:
            echo.verify(receive(proc), 6, payload)
    print("helper: full duplex with blocked output and partial writes, MTU=9000 OK")


def drain_after_eof(helper, version):
    # socketpair 可将写缓冲限制在单帧以下，不依赖 Linux 架构的最小管道页大小。
    sender, receiver = socket.socketpair()
    with sender, receiver, receiver.makefile("rb") as reader:
        sender.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 1024)
        assert sender.getsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF) < 9000
        with subprocess.Popen([helper, "--mtu", "9000"], **UNPRIVILEGED,
                              stdin=subprocess.PIPE, stdout=sender) as proc:
            sender.close()
            assert reader.read(2) == b"\x00\x00"
            body = os.urandom(9000 - (28 if version == 4 else 48))
            proc.stdin.write(frame(echo.request(version, body)))
            proc.stdin.flush()
            assert select.select([receiver], [], [], 3)[0]
            proc.stdin.close()
            # 原输出仍被阻塞时，即使已经收到 EOF 也不能报告成功退出。
            with contextlib.suppress(subprocess.TimeoutExpired):
                proc.wait(timeout=0.25)
            data = reader.read()
            assert len(data) == 9002 and int.from_bytes(data[:2], "big") == 9000
            echo.verify(data[2:], version, body)
            assert proc.wait(timeout=3) == 0
    check_released()


def fragments(proc, version):
    family = socket.AF_INET if version == 4 else socket.AF_INET6
    source, dest = echo.CLIENT[version], echo.SERVER[version]
    with socket.socket(family, socket.SOCK_DGRAM) as receiver:
        receiver.bind((dest, 0))
        receiver.settimeout(3)
        payload = os.urandom(1800)
        body = udp(source, dest, 40000, receiver.getsockname()[1], payload)
        # 逆序送入，同时检查流上一批写入多个 IP 帧时的边界。
        frames = []
        for offset, more, part in [(1024, 0, body[1024:]), (0, 1, body[:1024])]:
            if version == 4:
                ip = echo.packet(source, dest, 17, part, flags_offset=(more << 13) | (offset // 8))
            else:
                header = struct.pack("!BBHI", 17, 0, offset | more, 123)
                ip = echo.packet(source, dest, 44, header + part)
            frames.append(frame(ip))
        proc.stdin.write(b"".join(frames))
        proc.stdin.flush()
        data, peer = receiver.recvfrom(2048)
        assert peer[:2] == (source, 40000) and data == payload


@contextlib.contextmanager
def wan():
    # 第二个真实 TUN 充当隔离的出口网卡，可直接核对线上的 NAT 地址和回程。
    with open("/dev/net/tun", "r+b", buffering=0) as dev:
        fcntl.ioctl(dev, 0x400454CA, struct.pack("16sH22x", b"wanlab", 0x9001))
        command("ip", "link", "set", "wanlab", "up")
        command("ip", "address", "add", "192.0.2.1/24", "dev", "wanlab")
        command("ip", "-6", "address", "add", "2001:db8:7::1/64", "dev", "wanlab", "nodad")
        yield dev


def forwarded(dev, version):
    deadline = time.monotonic() + 3
    while select.select([dev], [], [], max(0, deadline - time.monotonic()))[0]:
        data = dev.read(2048)
        if data[0] >> 4 == 6 and data[24] == 255:  # Linux 邻居发现和 MLD。
            continue
        return echo.unpack(data, version)
    raise TimeoutError("no packet at wanlab")


def nat(proc, dev, version, client_port):
    source = echo.CLIENT[version]
    wan_ip, dest = ("192.0.2.1", "192.0.2.2") if version == 4 else ("2001:db8:7::1", "2001:db8:7::2")
    payload = os.urandom(1200)
    body = udp(source, dest, client_port, 5353, payload)
    proc.stdin.write(frame(echo.packet(source, dest, 17, body)))
    proc.stdin.flush()
    src, dst, proto, data = forwarded(dev, version)
    assert (src, dst, proto) == (wan_ip, dest, 17)
    sport = int.from_bytes(data[:2], "big")
    assert data == udp(wan_ip, dest, sport, 5353, payload)
    reply = udp(dest, wan_ip, 5353, sport, payload[::-1])
    dev.write(echo.packet(dest, wan_ip, 17, reply))
    src, dst, proto, data = echo.unpack(receive(proc), version)
    assert (src, dst, proto) == (dest, source, 17)
    assert data == udp(dest, source, 5353, client_port, payload[::-1])


def recovery(helper):
    # 先排除误报，再强制终止真实出口，随后新建会话并正常完成双向关闭。
    for mode, rejection in (("crash", "IP 会话提前中断".encode()), ("crash", None), ("finish", None)):
        with session(*CLIENTS["direct"], helper, mode, rejection=rejection) as proc:
            body = os.urandom(64)
            proc.stdin.write(frame(echo.request(4, body)))
            proc.stdin.flush()
            echo.verify(receive(proc), 4, body)
            if rejection:
                # 在 EOF 触发 SIGKILL 之前发出非法长度，协议失败不能冒充预期的出口崩溃。
                proc.stdin.write(b"\x00\x13")
                proc.stdin.flush()
    print("Wataru packet: server SIGKILL, reconnect and orderly close OK")


def tunnel(helper, dev, entry, client_port):
    with session(*CLIENTS[entry], helper) as proc:
        assert int((INTERFACE / "mtu").read_text()) == 1280
        assert "正在使用" in command(NETWORK, "down", success=False)
        for version in (4, 6):
            payload = os.urandom(1252 if version == 4 else 1232)
            request = frame(echo.request(version, payload))
            proc.stdin.write(request[:1])
            proc.stdin.flush()
            proc.stdin.write(request[1:])
            proc.stdin.flush()
            echo.verify(receive(proc), version, payload)
            fragments(proc, version)
            nat(proc, dev, version, client_port)
            print(f"{entry} / Wataru packet / IPv{version}: ICMP MTU=1280, fragment reassembly, UDP NAT round trip OK")
        assert "MTU 1280" in command(NETWORK, "status")


def require_lab():
    if not __debug__ or not Path("/.dockerenv").exists() or os.listdir("/sys/class/net") != ["lo"]:
        raise SystemExit("requires an isolated Docker --network none with assertions enabled")


def main(helper):
    require_lab()
    assert "wataru" not in command("nft", "list", "tables")
    helper_lifecycle(helper)
    backpressure(helper)
    for version in (4, 6):
        drain_after_eof(helper, version)
    with wan() as dev:
        # 同名外部表不得合并或覆盖。
        command("nft", "create", "table", "inet", "wataru")
        before = command("nft", "-a", "list", "table", "inet", "wataru")
        command(NETWORK, "up", "wanlab", success=False)
        assert before == command("nft", "-a", "list", "table", "inet", "wataru")
        command("nft", "delete", "table", "inet", "wataru")

        # 防火墙重载删除了专属表后，up 可重建，down 也应能清理旧记录。
        command(NETWORK, "up", "wanlab")
        command("nft", "delete", "table", "inet", "wataru")
        command(NETWORK, "up", "wanlab")
        command("nft", "delete", "table", "inet", "wataru")
        command(NETWORK, "down")

        command(NETWORK, "up", "wanlab")
        try:
            recovery(helper)
            # 不复用上一条会话的 conntrack 映射。
            tunnel(helper, dev, "direct", 40123)
            tunnel(helper, dev, "managed", 40124)
            command("nft", "add", "chain", "inet", "wataru", "changed")
            assert "已被修改" in command(NETWORK, "down", success=False)
            command("nft", "delete", "chain", "inet", "wataru", "changed")
        finally:
            command(NETWORK, "down")
        assert "wataru" not in command("nft", "list", "tables")
    assert os.listdir("/sys/class/net") == ["lo"]
    print("network: unrelated/changed rules preserved; session, routes and NAT released")


if __name__ == "__main__":
    main(sys.argv[1])
