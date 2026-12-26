"""官方 cloudflared 承载内核的全部业务。只有云端边缘和连接器由本地 WebSocket 转发点代替。

只在一次性、无外网的 Docker 容器里运行，完整命令见 .github/workflows/networking.yml。它不能证明公网
Tunnel、真实 Access 登录或 Apple 系统扩展可用。
"""

import argparse
import json
import os
from pathlib import Path
import secrets
import socket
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
# 都指向本机，但不是回环名称，分流规则会把它们交给出口。
NAMES = {4: "only-at-exit.test", 6: "ip6-localhost"}


def wait_until(what, ready, limit=20):
    deadline = time.monotonic() + limit
    while not (value := ready()):
        assert time.monotonic() < deadline, f"等待超时：{what}"
        time.sleep(0.05)
    return value


class Lab:
    def __init__(self, args, work, console):
        self.args, self.console, self.revision = args, console, 0
        self.state = work / "state"
        self.token = work / "client.token"
        self.token.write_text(secrets.token_urlsafe(32))
        self.wrong = work / "wrong.token"
        self.wrong.write_text(secrets.token_urlsafe(32))
        self.access = work / "access"

    def start(self, capture, token=None):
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
        wait_until("cloudflared 交付回环端点", lambda: self.route()["state"] == "ready")
        return running

    def route(self):
        return self.console.call("snapshot")["metrics"]["routes"][0]

    def stop(self):
        assert self.console.call("stop", expected=self.console.call("snapshot"))["state"] == "absent"


def wrong_credential(lab):
    """外层接通不等于通过了出口的认证。"""
    running = lab.start({"mode": "manual"}, lab.wrong)
    case = {"caseID": "c", "protocol": "CONNECT", "url": f"https://{LO}:1/"}
    probe = {"probeID": "p", "mode": "quick", "cases": [case]}
    result, = lab.console.call("probe", expected=running, probe=probe)["results"]
    assert (result["outcome"], result["stage"], result["code"]) == ("failed", "AUTH", "ERR_TUNNEL_AUTH"), result
    lab.stop()


def streams(lab):
    """TCP 半关闭后仍收回全部数据；双栈 UDP 保持报文边界；切网期间连接不受影响。"""
    running = lab.start({"mode": "transparent", "dnsProxy": False})
    wait_until("出口能力", lambda: lab.route().get("healthy"))
    with socket.create_server((LO, 0)) as target:
        def echo():
            connection, _ = target.accept()
            with connection:
                while block := connection.recv(65536):
                    connection.sendall(block)
        threading.Thread(target=echo, daemon=True).start()
        with socket.create_connection((LO, running["boundPort"]), timeout=20) as app:
            app.sendall(b"\x05\x01\x00\x05\x01\x00" + address(NAMES[4], target.getsockname()[1]))
            assert exactly(app, 12)[3] == 0
            lab.console.call("networkChanged", networkID="ethernet/b", expected=lab.console.call("snapshot"))
            body = os.urandom(256 * 1024)
            sending = threading.Thread(target=lambda: (app.sendall(body), app.shutdown(socket.SHUT_WR)))
            sending.start()
            assert exactly(app, len(body)) == body and app.recv(1) == b""
            sending.join()
    for version, family, host in ((4, socket.AF_INET, LO), (6, socket.AF_INET6, "::1")):
        with socket.socket(family, socket.SOCK_DGRAM) as target:
            target.bind((host, 0))
            target.settimeout(10)
            session = Channel(running["bridge"], "udp", host=NAMES[version], port=target.getsockname()[1])
            for size in (0, 1, 1200, 16384, 32000):
                packet = os.urandom(size)
                session.send(packet)
                received, peer = target.recvfrom(65535)
                assert received == packet
                target.sendto(received, peer)
                assert session.receive() == packet
            session.finish()
    tunnels = {row["protocol"] for row in lab.console.call("snapshot")["metrics"]["tunnels"]}
    assert not tunnels, tunnels
    lab.stop()


def avoided(lab):
    """IP 隧道绕开的地址里始终有正在使用的 WebSocket 对端，切网期间也不临时放掉。"""
    seen, done = [], threading.Event()

    def watch():
        with Console(lab.args.core, lab.state) as console:
            while not done.is_set():
                seen.append(console.call("snapshot").get("outside"))
    watching = threading.Thread(target=watch)
    watching.start()
    for network in ("ethernet/c", "wifi/d"):
        lab.console.call("networkChanged", networkID=network, expected=lab.console.call("snapshot"))
        taken = len(seen)
        wait_until("切网后的快照", lambda: len(seen) > taken + 5)
    done.set()
    watching.join()
    assert all(outside == [EDGE, LO] for outside in seen), seen


def quic(lab):
    """QUIC 双端分别经过 UDP 会话和真实 TUN 上的 IP 会话。"""
    for kind, capture in (("udp", {"mode": "transparent"}), ("ip", {"mode": "tun", "mtu": 1280, "dnsProxy": True})):
        running = lab.start(capture)
        wait_until("出口能力", lambda: lab.route().get("healthy"))
        for version in (4, 6):
            fields = {"host": NAMES[version], "port": 38443} if kind == "udp" else {}
            session = Channel(running["bridge"], kind, **fields)
            if kind == "ip":
                avoided(lab)
            # 标准输入输出只传送数据报，报告写入第三个描述符。
            with tempfile.TemporaryFile() as report, subprocess.Popen(
                    ["bash", "-c", f'exec python3 -IBu "$@" 3>&{report.fileno()}', "--",
                     ROOT / "tests/network/quic.py", kind, str(version), "[]"],
                    stdin=subprocess.PIPE, stdout=subprocess.PIPE, pass_fds=(report.fileno(),)) as peer:
                def deliver(data):
                    try:
                        peer.stdin.write(data)
                        peer.stdin.flush()
                    except BrokenPipeError:
                        pass
                session.relay(peer.stdout.fileno(), deliver)
                assert peer.wait(30) == 0
                report.seek(0)
                print(json.dumps(json.load(report)), flush=True)
            wait_until("IP 会话回收", lambda: not Path("/sys/class/net/wataru0").exists())
        lab.stop()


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
            command = [args.core, "server", "--host", LO, "--port", "0", "--token-file", lab.token, "--udp", "1",
                       "--tun-helper", args.tun_helper, "--cert-file", FIXTURES / "tls-server.pem",
                       "--key-file", FIXTURES / "tls-server-key.pem"]
            with subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True) as exit:
                line = next(line for line in exit.stdout if "已监听" in line)
                port = int(line.split("已监听 ", 1)[1].split("（")[0].rpartition(":")[2])
                threading.Thread(target=lambda: exit.stdout.read(), daemon=True).start()
                edge = Edge(args.edge_certificate, args.edge_key, port)
                edge.start()
                try:
                    for check in (wrong_credential, streams, quic):
                        check(lab)
                        print("通过", check.__doc__.split("。")[0], flush=True)
                    wait_until("WebSocket 连接回收", lambda: not edge.active)
                    print(f"经过 {edge.upgrades} 条 WebSocket 连接")
                finally:
                    edge.stop()
                    exit.terminate()
                    assert exit.wait(10) == 0


if __name__ == "__main__":
    main()
