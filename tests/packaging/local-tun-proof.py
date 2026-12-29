"""移出的应用只向已核实的监听进程交付目标。

协议栈、归属工具和两个入口都是包内的签名程序，虚拟 IP 帧经私有数据报套接字往返。业务目标是一个只有测试出口认识
的名称，因此旧 PID、旧启动时间或被占用的端口只要得到了目标，出口就会留下记录。
"""

import argparse
from contextlib import ExitStack, contextmanager
import importlib.util
import ipaddress
import json
import os
from pathlib import Path
import secrets
import select
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time

ROOT = Path(__file__).resolve().parents[2]
CA = ROOT / "core/test/fixtures/tls-ca.pem"
NAME = "only-at-exit.test"
LO = "127.0.0.1"
spec = importlib.util.spec_from_file_location("frames", ROOT / "networking/local-tun/tests/utun.py")
frames = importlib.util.module_from_spec(spec)
spec.loader.exec_module(frames)


# 核验监听进程的请求交给包内的归属工具。它只承认由内核直接启动的自己，所以替身把本进程换成它，由派生的进程居中转发。
# 虚拟数据包没有真实的来源套接字，来源由替身直接应答，不拿合成地址去扫描整个系统。
OWNER = """#!/usr/bin/python3
import json, os, sys
if len(sys.argv) > 1:
    sys.exit()
request, reply = os.pipe(), os.pipe()
if os.fork():
    os.dup2(request[0], 0)
    os.dup2(reply[1], 1)
    os.closerange(3, 16)
    os.execv({tool!r}, [{tool!r}])
os.close(request[0])
os.close(reply[1])
with open(reply[0]) as replies:
    for line in sys.stdin:
        if "verifyPID" in json.loads(line):
            os.write(request[1], line.encode())
            answer = replies.readline()
        else:
            answer = json.dumps(dict(originStatus="socket", pid=os.getpid(), process="Fixture")) + "\\n"
        sys.stdout.write(answer)
        sys.stdout.flush()
"""


def receive(process):
    assert select.select([process.stdout], [], [], 8)[0], "程序没有应答"
    return process.stdout.readline()


class Peer:
    """测试出口与它背后的回传服务。"""

    def __init__(self, process, work):
        self.process, self.resolved = process, work / "resolved"
        ports = self.receipt()
        self.exit, self.target = ports["exit"], ports["target"]

    def receipt(self):
        # 出口的日志也写在标准输出里。
        while not (line := receive(self.process)).startswith(b"{"):
            assert line, "测试出口已经退出"
        return json.loads(line)


@contextmanager
def peer(lab, token, work):
    with subprocess.Popen([lab, "echo", token], cwd=work, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          bufsize=0) as process:
        try:
            yield Peer(process, work)
        finally:
            process.stdin.close()
            status = process.wait(8)
        # 每条到达的业务连接都有一行回执；多出的一行说明被拒绝的连接也交付过目标。
        left = [line for line in process.stdout if line.startswith(b"{")]
        assert status == 0 and not left, "出口收到了多余的业务连接"


class Entry:
    def __init__(self, process, port):
        self.process, self.port, self.opened = process, port, int(time.time() * 1000)

    def stop(self):
        self.process.terminate()
        assert self.process.wait(10) == 0


@contextmanager
def entry(core, exit_port, token, port=0):
    """包内内核的普通入口，与应用启动的监听是同一个角色。"""
    with subprocess.Popen(
        [core, "client", "--server", f"{LO}:{exit_port}", "--token-file", token, "--ca-file", CA,
         "--server-name", "localhost", "--port", str(port)],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, bufsize=0,
    ) as process:
        try:
            while "已监听" not in (line := receive(process).decode()):
                assert line, "入口未能监听"
            yield Entry(process, int(line.split("已监听 ", 1)[1].split()[0].split("（")[0].rpartition(":")[2]))
        finally:
            process.terminate()


@contextmanager
def impostor():
    """占用入口端口的其他程序。它照常应答 SOCKS 问候，记录此后收到的一切。"""
    received = []

    def serve():
        with listener.accept()[0] as app:
            app.settimeout(8)
            received.append(app.recv(3))
            app.sendall(b"\x05\x00")
            while piece := app.recv(4096):
                received.append(piece)

    with socket.create_server((LO, 0)) as listener:
        thread = threading.Thread(target=serve)
        thread.start()
        yield listener.getsockname()[1], received
        thread.join(8)
        assert not thread.is_alive()


def fake_address(dev):
    """向虚拟解析器查询名称，取得合成地址。"""
    name = b"".join(bytes([len(label)]) + label.encode() for label in NAME.split(".")) + b"\0"
    query = struct.pack("!6H", 77, 256, 1, 0, 0, 0) + name + struct.pack("!HH", 1, 1)
    dev.send(frames.packet("10.0.0.2", "198.18.0.1", 17, struct.pack("!4H", 55100, 53, 8 + len(query), 0) + query))
    _, _, protocol, reply = frames.decode(dev.recv(1600))
    assert protocol == 17 and reply[8:10] == query[:2]
    return str(ipaddress.ip_address(reply[-4:]))


def transfer(dev, echo, number, accepted):
    flow = frames.Flow(49000 + number, fake_address(dev), echo.target)
    body = os.urandom(64)
    frames.exercise(dev, [(flow, body)])
    assert flow.received == (b"OK:" + body if accepted else b""), (number, bytes(flow.received))
    if accepted:
        assert echo.receipt() == {"received": len(body)}
        echo.resolved.unlink()
    assert not echo.resolved.exists(), "被拒绝的连接交付了目标"


def verify(bundle, lab, work):
    subprocess.run(["/usr/bin/codesign", "--verify", "--deep", "--strict", bundle], check=True)
    helpers = bundle / "Contents/Helpers"
    core = helpers / "wataru-core"
    args = argparse.Namespace(core=core)
    token = work / "client.token"
    token.write_text(secrets.token_urlsafe(32))
    owner = work / "owner"
    owner.write_text(OWNER.format(tool=str(helpers / "LocalTunOwner")))
    owner.chmod(0o700)
    # 系统在首次运行新文件前先检查它，这段时间不应占用助手的期限。
    subprocess.run([owner, "--warm-up"], check=True)

    def proof(port, pid, opened):
        return dict(entries=[dict(id="proxy", port=port)], defaultEntry="proxy", fakeIP=True, domains=[NAME],
                    protectForwarders=True, workerProof=[dict(id="proxy", pid=pid, openedAtMs=opened)],
                    ownerHelper=str(owner))

    with ExitStack() as stack:
        echo = stack.enter_context(peer(lab, token, work))
        other = stack.enter_context(entry(core, echo.exit, token))
        first = stack.enter_context(entry(core, echo.exit, token))
        events = []
        with frames.worker(args, proof(first.port, first.process.pid, first.opened), events, 4) as dev:
            transfer(dev, echo, 1, True)
            # 会话进行中，同一端口换成了另一个同样由 Wataru 签名的入口。
            first.stop()
            second = stack.enter_context(entry(core, echo.exit, token, first.port))
            assert second.port == first.port
            transfer(dev, echo, 2, False)
        assert [(e["entryID"], e["success"]) for e in events if e["event"] == "result"] == [
            ("proxy", True), ("proxy", False)]
        # PID 正确但记录早于进程启动；PID 属于仍在运行的另一个入口；最后是完整一致的记录。
        for number, pid, opened, accepted in ((3, second.process.pid, first.opened, False),
                                              (4, other.process.pid, second.opened, False),
                                              (5, second.process.pid, second.opened, True)):
            with frames.worker(args, proof(second.port, pid, opened)) as dev:
                transfer(dev, echo, number, accepted)
        with impostor() as (port, received):
            with frames.worker(args, proof(port, os.getpid(), int(time.time() * 1000))) as dev:
                transfer(dev, echo, 6, False)
        assert received == [b"\x05\x01\x00"], "其他程序收到了问候以外的内容"
    print("已核实的签名入口收到目标与正文；换代的 PID、过早的记录、错配的入口和其他程序都只得到 SOCKS 问候")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("bundle", type=Path)
    parser.add_argument("lab", type=Path)
    options = parser.parse_args()
    app, tool = options.bundle.resolve(strict=True), options.lab.resolve(strict=True)
    if sys.platform != "darwin" or os.geteuid() == 0 or app.suffix != ".app" or "Applications" in app.parts:
        parser.error("只检查移到独立目录的 macOS 应用，并以普通用户运行")
    with tempfile.TemporaryDirectory(prefix="wataru-proof.", dir="/private/tmp") as directory:
        verify(app, tool, Path(directory))
