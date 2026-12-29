"""官方 cloudflared 承载内核的全部业务。只有云端边缘和连接器由本地 WebSocket 转发点代替。

只在一次性、无外网的 Docker 容器里运行，完整命令见 .github/workflows/networking.yml。它不能证明公网
Tunnel、真实 Access 登录或 Apple 系统扩展可用。
"""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager, suppress
from ipaddress import ip_address
import json
import os
from pathlib import Path
import secrets
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests/support"))
from bridge import Channel, exactly
from console import Console
from edge import Edge
from tunnel import address

FIXTURES = ROOT / "core/test/fixtures"
LO, EDGE = "127.0.0.1", "edge.wataru.test"
LOCAL = {4: LO, 6: "::1"}
# 都指向本机，但不是回环名称，分流规则会把它们交给出口。
NAMES = {4: "only-at-exit.test", 6: "ip6-localhost"}


def wait_until(what, ready, limit=20):
    deadline = time.monotonic() + limit
    while not (value := ready()):
        assert time.monotonic() < deadline, f"等待超时：{what}"
        time.sleep(0.05)
    return value


def check_socket(pid, protocol, host, port):
    """目标只应有一条已连接的套接字，且由本次启动的出口持有。"""
    ip = ip_address(host)
    table = protocol + ("6" if ip.version == 6 else "")
    # /proc/net 按本机字节序逐个打印 32 位字。
    address = "".join(f"{word:08X}" for (word,) in struct.iter_unpack("=I", ip.packed))
    rows = (line.split() for line in Path(f"/proc/net/{table}").read_text().splitlines()[1:])
    sockets = [f"socket:[{row[9]}]" for row in rows if row[3] == "01" and row[2] == f"{address}:{port:04X}"]
    assert len(sockets) == 1, (protocol, host, port, sockets)
    for descriptor in Path(f"/proc/{pid}/fd").iterdir():
        with suppress(FileNotFoundError):
            if os.readlink(descriptor) == sockets[0]:
                return
    raise AssertionError(f"{protocol} {host}:{port} 的套接字不属于出口 {pid}")


class Lab:
    def __init__(self, args, work, console):
        self.args, self.console, self.revision = args, console, 0
        self.state = work / "state"
        self.token = work / "client.token"
        self.token.write_text(secrets.token_urlsafe(32))
        self.wrong = work / "wrong.token"
        self.wrong.write_text(secrets.token_urlsafe(32))
        self.access = work / "access"

    @contextmanager
    def serve(self):
        args = self.args
        command = [args.core, "server", "--host", LO, "--port", "0", "--token-file", self.token, "--udp", "1",
                   "--tun-helper", args.tun_helper, "--cert-file", FIXTURES / "tls-server.pem",
                   "--key-file", FIXTURES / "tls-server-key.pem"]
        with (
            subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True) as server,
            ThreadPoolExecutor(1) as output,
        ):
            try:
                self.exit_pid = server.pid
                line = next(line for line in server.stdout if "已监听" in line)
                port = int(line.split("已监听 ", 1)[1].split("（")[0].rpartition(":")[2])
                output.submit(server.stdout.read)
                with closing(Edge(args.edge_certificate, args.edge_key, port)) as self.edge:
                    self.edge.start()
                    yield self.edge
            finally:
                server.terminate()
                try:
                    code = server.wait(10)
                except subprocess.TimeoutExpired:
                    server.kill()
                    raise
                assert code == 0, code

    @contextmanager
    def instance(self, capture, token=None):
        identity = {"serverName": "localhost", "caFile": str(FIXTURES / "tls-ca.pem"),
                    "tokenFile": str(token or self.token)}
        cloudflare = {"hostname": EDGE, "helper": str(self.args.cloudflared),
                      "stateDir": str(self.access)}
        config = {
            **identity, "listenHost": LO, "listenPort": 0, "endpointID": "exit", "selectedRouteID": "cf",
            "routes": [{"id": "cf", "endpointID": "exit", "kind": "cloudflare", **identity, "cloudflare": cloudflare}],
            "routePolicy": "locked", "policy": {"mode": "proxy"}, "capture": capture, "networkID": "wifi/a",
            "dnsServers": [LO], "connectTimeoutMs": 10000, "heartbeatTimeoutMs": 30000, "stallTimeoutMs": 30000,
            "maxConnections": 32,
        }
        self.revision += 1
        running = self.console.call("start", routeID="cf", configRevision=str(self.revision), config=config)
        try:
            wait_until("cloudflared 交付回环端点", lambda: self.route()["state"] == "ready")
            if token is None:
                wait_until("出口能力", lambda: self.route().get("healthy"))
            yield running
        finally:
            stopped = self.console.call("stop", expected=self.console.call("snapshot"))
            assert stopped["state"] == "absent", stopped

    def route(self):
        return self.console.call("snapshot")["metrics"]["routes"][0]

    def observe(self, protocol, host, port):
        check_socket(self.exit_pid, protocol, host, port)
        return self.edge.observe()


def wrong_credential(lab):
    """外层接通不等于通过了出口的认证。"""
    with lab.instance({"mode": "manual"}, lab.wrong) as running:
        case = {"caseID": "c", "protocol": "CONNECT", "url": f"https://{LO}:1/"}
        probe = {"probeID": "p", "mode": "quick", "cases": [case]}
        result, = lab.console.call("probe", expected=running, probe=probe)["results"]
        assert (result["outcome"], result["stage"], result["code"]) == ("failed", "AUTH", "ERR_TUNNEL_AUTH"), result


def tcp(lab, running):
    def send(stream, data):
        stream.sendall(data)
        stream.shutdown(socket.SHUT_WR)

    with socket.create_server((LO, 0)) as target, socket.create_connection((LO, running["boundPort"]), timeout=20) as app:
        target.settimeout(20)
        port = target.getsockname()[1]
        app.sendall(b"\x05\x01\x00\x05\x01\x00" + address(NAMES[4], port))
        assert exactly(app, 12)[3] == 0
        with target.accept()[0] as peer, ThreadPoolExecutor(1) as worker:
            peer.settimeout(20)
            verify = lab.observe("tcp", LO, port)
            lab.console.call("networkChanged", networkID="ethernet/b", expected=lab.console.call("snapshot"))
            body = os.urandom(256 * 1024)
            for source, sink in ((app, peer), (peer, app)):
                sending = worker.submit(send, source, body)
                assert exactly(sink, len(body)) == body and sink.recv(1) == b""
                sending.result()
            verify(len(body))


def udp(lab, running, version):
    host = LOCAL[version]
    family = socket.AF_INET if version == 4 else socket.AF_INET6
    with socket.socket(family, socket.SOCK_DGRAM) as target:
        target.bind((host, 0))
        target.settimeout(10)
        port = target.getsockname()[1]
        with closing(Channel(running["bridge"], "udp", host=NAMES[version], port=port)) as session:
            verify = lab.observe("udp", host, port)
            sizes = (0, 1, 1200, 16384, 32000)
            for size in sizes:
                packet = os.urandom(size)
                session.send(packet)
                received, peer = target.recvfrom(65535)
                assert received == packet
                target.sendto(received, peer)
                assert session.receive() == packet
            verify(sum(sizes))
            session.finish()


def streams(lab):
    """TCP 半关闭后仍收回全部数据；双栈 UDP 保持报文边界；切网期间连接不受影响。"""
    with lab.instance({"mode": "transparent", "dnsProxy": False}) as running:
        tcp(lab, running)
        for version in (4, 6):
            udp(lab, running, version)
        # 本机桥结束时，出口的 TLS 收尾仍可能在 WebSocket 回程中。
        wait_until("两端业务会话回收", lambda: not lab.console.call("snapshot")["metrics"]["tunnels"])


def avoided(lab):
    """IP 隧道绕开的地址里始终有正在使用的 WebSocket 对端，切网期间也不临时放掉。"""
    seen, done = [], threading.Event()

    def watch():
        with Console(lab.args.core, lab.state) as console:
            while not done.is_set():
                seen.append(console.call("snapshot").get("outside"))

    with ThreadPoolExecutor(1) as observer:
        watching = observer.submit(watch)
        try:
            for network in ("ethernet/c", "wifi/d"):
                lab.console.call("networkChanged", networkID=network, expected=lab.console.call("snapshot"))
                taken = len(seen)
                wait_until("切网后的快照", lambda: len(seen) > taken + 5)
        finally:
            done.set()
        watching.result()
    assert all(outside == [EDGE, LO] for outside in seen), seen


def run_peer(session, kind, version):
    # 标准输入输出只传送数据报，报告写入第三个描述符。
    with tempfile.TemporaryFile() as report, subprocess.Popen(
            ["bash", "-c", f'exec python3 -IBu "$@" 3>&{report.fileno()}', "--",
             ROOT / "tests/network/quic.py", kind, str(version), "[]"],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, pass_fds=(report.fileno(),)) as peer:
        def deliver(data):
            with suppress(BrokenPipeError):
                peer.stdin.write(data)
                peer.stdin.flush()

        try:
            session.relay(peer.stdout.fileno(), deliver)
            assert peer.wait(30) == 0
        finally:
            if peer.poll() is None:
                peer.terminate()
        report.seek(0)
        return json.load(report)


def quic(lab):
    """QUIC 双端分别经过 UDP 会话和真实 TUN 上的 IP 会话。"""
    for kind, capture in (("udp", {"mode": "transparent"}), ("ip", {"mode": "tun", "mtu": 1280, "dnsProxy": True})):
        with lab.instance(capture) as running:
            for version in (4, 6):
                fields = {"host": NAMES[version], "port": 38443} if kind == "udp" else {}
                with closing(Channel(running["bridge"], kind, **fields)) as session:
                    if kind == "udp":
                        verify = lab.observe("udp", LOCAL[version], fields["port"])
                    else:
                        verify = lab.edge.observe()
                        avoided(lab)
                    result = run_peer(session, kind, version)
                    verify(result["quic"]["bytes"] + (result["tcp"]["bytes"] if kind == "ip" else 0))
                    print(json.dumps(result), flush=True)
                wait_until("IP 会话回收", lambda: not Path("/sys/class/net/wataru0").exists())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("core", "cloudflared", "tun-helper", "edge-certificate", "edge-key"):
        parser.add_argument(f"--{name}", type=lambda text: Path(text).resolve(strict=True), required=True)
    args = parser.parse_args()
    assert Path("/.dockerenv").exists() and os.listdir("/sys/class/net") == ["lo"], "需要一次性的 --network none 容器"
    for version, family in ((4, socket.AF_INET), (6, socket.AF_INET6)):
        assert socket.getaddrinfo(NAMES[version], None, family), f"hosts 中缺少 {NAMES[version]}"
    with tempfile.TemporaryDirectory(prefix="wataru-access-") as work:
        work = Path(work)
        (work / "state").mkdir()
        with Console(args.core, work / "state") as console:
            lab = Lab(args, work, console)
            with lab.serve() as edge:
                for check in (wrong_credential, streams, quic):
                    check(lab)
                    print("通过", check.__doc__.split("。")[0], flush=True)
                wait_until("WebSocket 连接回收", lambda: not edge.active)
                print(f"经过 {edge.upgrades} 条 WebSocket 连接")


if __name__ == "__main__":
    main()
