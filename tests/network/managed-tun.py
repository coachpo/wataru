"""以受管实例承载 IP 会话。调用方经标准输入输出提交真实 IP 帧，这里代替系统的 packetFlow。

控制桥、TLS、监管者、入口、出口与 Linux 内核都在路径上。由 linux-tun.py 以普通用户启动。
"""

import contextlib
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests/support"))
from bridge import Channel, covers
from console import Console

FIXTURES = ROOT / "core/test/fixtures"
CORE = os.environ["WATARU_CORE"]
LO = "127.0.0.1"


@contextlib.contextmanager
def exit_service(token, helper):
    with subprocess.Popen(
        [CORE, "server", "--host", LO, "--port", "0", "--token-file", token, "--tun-helper", helper,
         "--cert-file", FIXTURES / "tls-server.pem", "--key-file", FIXTURES / "tls-server-key.pem"],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True, env={"PATH": "/usr/bin:/bin"},
    ) as process:
        try:
            line = next(line for line in process.stdout if "已监听" in line)
            yield int(line.split("已监听 ", 1)[1].split("（")[0].rpartition(":")[2])
        finally:
            process.terminate()
            process.communicate(timeout=10)
    assert process.returncode == 0


@contextlib.contextmanager
def instance(console, config, route, revision):
    snapshot = console.call("start", routeID=route, configRevision=revision, config=config)
    try:
        yield snapshot
    finally:
        assert console.call("stop", expected=console.call("snapshot"))["state"] == "absent"


def closed_snapshot(console, tunnel_id):
    """本机数据与订阅通道关闭时，出口 TLS 可能还在收尾。等本次 IP 会话的关闭回执。"""
    deadline = time.monotonic() + 3
    while True:
        snapshot = console.call("snapshot")
        metrics = snapshot["metrics"]
        if metrics["activeCount"] == 0:
            receipt, = metrics["recentClosed"]
            assert receipt["tunnelID"] == tunnel_id, receipt
            return snapshot, receipt
        current, = metrics["tunnels"]
        assert current["tunnelID"] == tunnel_id and time.monotonic() < deadline, current
        time.sleep(0.01)


def check_lock(console, config, route):
    """换到锁定线路的网络后，原先经备用线承载的 IP 会话不能继续，也不能悄悄换线。"""
    with socket.create_server((LO, 0)) as unavailable:
        # 只监听、从不完成握手的线路。
        locked = {**route, "id": "locked", "dialPort": unavailable.getsockname()[1]}
        unavailable.listen(0)
        candidate = {**config, "selectedRouteID": "locked", "routes": [locked, route], "connectTimeoutMs": 1500,
                     "routePolicy": "automatic", "routePolicies": {"metered": "locked"}}
        with instance(console, candidate, "locked", "0") as running:
            session = Channel(running["bridge"], "ip")
            routes = Channel(running["bridge"], "routes")
            assert routes.line() == session.reply
            row, = console.call("snapshot")["metrics"]["tunnels"]
            assert row["routeID"] == route["id"], row
            console.call("networkChanged", networkID="metered/latest", expected=console.call("snapshot"))
            session.ended()
            routes.ended(updates=True)
            snapshot, _ = closed_snapshot(console, row["tunnelID"])
            metrics = snapshot["metrics"]
            assert (metrics["routePolicy"], metrics["activeCount"]) == ("locked", 0), metrics
            refused = Channel(running["bridge"], "ip", accept=False)
            assert not refused.reply["ok"] and refused.reply["code"] == "ETIMEDOUT", refused.reply
            refused.close()


def main(helper):
    assert os.getuid() != 0
    with tempfile.TemporaryDirectory(prefix="wataru-bridge-") as work:
        state, token = Path(work) / "state", Path(work) / "client.token"
        state.mkdir()
        token.write_text(secrets.token_urlsafe(32))
        with exit_service(token, helper) as port, Console(CORE, state) as console:
            identity = {"serverName": "localhost", "caFile": str(FIXTURES / "tls-ca.pem"), "tokenFile": str(token)}
            route = {"id": "plain", "endpointID": "exit", "kind": "tcp", "dialHost": LO, "dialPort": port, **identity}
            config = {
                **identity, "listenHost": LO, "listenPort": 0, "endpointID": "exit", "selectedRouteID": route["id"],
                "routePolicy": "locked", "routes": [route], "policy": {"mode": "smart", "rules": []},
                "networkID": "wifi/a", "capture": {"mode": "tun", "mtu": 1500},
                "bypass": ["2001:db8:20::/64", "192.0.2.33"], "dnsServers": ["10.0.0.4", "fd12::45"],
                "maxConnections": 16, "connectTimeoutMs": 3000, "heartbeatTimeoutMs": 5000, "stallTimeoutMs": 5000,
            }
            check_lock(console, config, route)
            with instance(console, config, route["id"], "1") as running:
                exchange(console, config, running)


# 应用连接的两端与真实目标。
ENDS = {"peerHost", "peerPort", "localHost", "localPort", "realIP"}


def exchange(console, config, running):
    session = Channel(running["bridge"], "ip")
    routes = Channel(running["bridge"], "routes")
    plan = session.reply
    assert routes.line() == plan
    assert plan["mtu"] == 1280 and plan["dnsServers"] == config["dnsServers"], plan
    assert plan["includedRoutes"] == ["0.0.0.0/0", "::/0"]
    for address in (LO, "::1", "192.0.2.33", "2001:db8:20::7", "223.5.5.5", "fd12::46"):
        assert covers(plan["excludedRoutes"], address), address
    for address in ("8.8.8.8", "2606:4700:4700::1111", *config["dnsServers"]):
        assert not covers(plan["excludedRoutes"], address), address
    console.call("networkChanged", networkID="wired/b", expected=console.call("snapshot"))
    assert routes.line() == plan
    snapshot = console.call("snapshot")
    row, = snapshot["metrics"]["tunnels"]
    assert snapshot["metrics"]["networkID"] == "wired/b" and (row["protocol"], row["routeID"]) == ("IP", "plain")
    # 桥上只有扩展自己的回环连接，不能当成应用的地址报告出去。
    assert not ENDS & row.keys(), row
    for secret in ("token", "certificate"):
        assert running["bridge"][secret] not in json.dumps(snapshot["events"])

    def deliver(data):
        sys.stdout.buffer.write(data)
        sys.stdout.buffer.flush()

    # 空帧表示会话就绪，与 TUN 组件自己的就绪信号相同。
    deliver(b"\0\0")
    session.relay(sys.stdin.fileno(), deliver)
    routes.ended()
    snapshot, receipt = closed_snapshot(console, row["tunnelID"])
    metrics = snapshot["metrics"]
    assert metrics["proxyUpBytes"] > 0 and metrics["proxyDownBytes"] > 0 and metrics["directUpBytes"] == 0, metrics
    assert receipt["protocol"] == "IP" and not ENDS & receipt.keys(), receipt
    assert not any(ENDS & event.keys() for event in snapshot["events"])


if __name__ == "__main__":
    main(sys.argv[1])
