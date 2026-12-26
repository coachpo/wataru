"""系统扩展的本机桥，经完整的监管者、入口与出口核对。扩展一侧是独立的 Python 实现。

在断网的一次性 Linux 容器里以 root 运行：DNS 用例要占用回环地址的 53 端口。
用法: python3 -IB tests/integration/bridge.py --core wataru-core
"""

import argparse
import asyncio
import base64
from contextlib import contextmanager
import json
import os
from pathlib import Path
import secrets
import signal
import socket
import ssl
import struct
import subprocess
import sys
import tempfile
import threading
import time

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests/support"))
from bridge import Channel, authenticate, connect, exactly
from console import Console
import dns
from tunnel import CANCEL, END, TCP_ALPN, Exit, data, frame, secret

FIXTURES = ROOT / "core/test/fixtures"
CERTIFICATE, KEY, CA = (str(FIXTURES / name) for name in ("tls-server.pem", "tls-server-key.pem", "tls-ca.pem"))
LO = "127.0.0.1"
APP = "org.test.proxy"


def wait_until(what, ready, limit=15):
    deadline = time.monotonic() + limit
    while not (value := ready()):
        assert time.monotonic() < deadline, f"等待超时：{what}"
        time.sleep(0.02)
    return value


class Lab:
    def __init__(self, core, work):
        self.core, self.work, self.revision = core, work, 0
        self.token = work / "client.token"
        self.token.write_text(secrets.token_urlsafe(32))
        (work / "state").mkdir()
        self.console = Console(core, work / "state")

    @contextmanager
    def exit(self):
        command = [self.core, "server", "--host", LO, "--port", "0", "--udp", "1", "--token-file", self.token,
                   "--cert-file", CERTIFICATE, "--key-file", KEY]
        with subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True) as process:
            try:
                line = next(line for line in process.stdout if "已监听" in line)
                process.port = int(line.split("已监听 ", 1)[1].split("（")[0].rpartition(":")[2])
                yield process
            finally:
                process.terminate()
                process.communicate(timeout=10)

    def route(self, name, port):
        return {"id": name, "endpointID": "exit", "kind": "tcp", "dialHost": LO, "dialPort": port,
                "serverName": "localhost", "caFile": CA, "tokenFile": str(self.token)}

    @contextmanager
    def instance(self, *routes, **changes):
        first = routes[0]
        config = {
            "listenHost": LO, "listenPort": 0, "endpointID": "exit", "selectedRouteID": first["id"],
            **{key: first[key] for key in ("serverName", "caFile", "tokenFile")}, "routes": list(routes),
            "routePolicy": "locked", "policy": {"mode": "direct"}, "networkID": "wifi/a",
            "capture": {"mode": "transparent", "dnsProxy": True}, "dnsServers": [LO], "connectTimeoutMs": 9000,
            "heartbeatTimeoutMs": 30000, "stallTimeoutMs": 30000, "maxConnections": 32, **changes,
        }
        self.revision += 1
        running = self.console.call("start", routeID=first["id"], configRevision=str(self.revision), config=config)
        try:
            yield running
        finally:
            assert self.console.call("stop", expected=self.snapshot())["state"] == "absent"

    def snapshot(self):
        return self.console.call("snapshot")


def owners(port, table):
    """连向本机某端口的套接字属于哪些进程。"""
    rows = [line.split() for line in Path(f"/proc/net/{table}").read_text().splitlines()[1:]]
    inodes = {f"socket:[{row[9]}]" for row in rows if int(row[2].rpartition(":")[2], 16) == port}
    found = set()
    for process in Path("/proc").iterdir():
        if process.name.isdigit():
            try:
                if any(os.readlink(entry) in inodes for entry in (process / "fd").iterdir()):
                    found.add(int(process.name))
            except (FileNotFoundError, PermissionError):
                pass
    return found


def admission(lab):
    """令牌核对之前不读取请求，也不接触目标；令牌截断、不符或与请求同批都得不到服务。"""
    with socket.create_server((LO, 0)) as target, lab.instance(lab.route("a", 1)) as running:
        target.setblocking(False)
        settings = running["bridge"]
        token = base64.b64decode(settings["token"])
        stale = bytes([token[0] ^ 1]) + token[1:]
        request = json.dumps({"kind": "tcp", "host": LO, "port": target.getsockname()[1]}).encode() + b"\n"
        for sent in (stale, token + request):
            channel = connect(settings)
            channel.sendall(sent)
            assert exactly(channel, 1) == b"\1"
            assert not channel.recv(1)
        channel = connect(settings)
        channel.sendall(token[:31])
        try:
            channel.unwrap()
        except ssl.SSLError as error:
            # 只能直接断开。对端若先回复了内容，会在这里表现为结束之后的应用数据。
            assert error.reason != "APPLICATION_DATA_AFTER_CLOSE_NOTIFY"
        except ConnectionError:
            pass
        try:
            raise AssertionError(f"未认证的扩展到达了目标 {target.accept()}")
        except BlockingIOError:
            target.setblocking(True)
        session = Channel(settings, "tcp", host=LO, port=target.getsockname()[1])
        with target.accept()[0] as peer:
            session.tls.sendall(data(b"hello") + frame(END))
            assert exactly(peer, 5) == b"hello" and peer.recv(1) == b""
            peer.sendall(b"bye")
        assert exactly(session.tls, 9) == data(b"bye") + frame(END)
        session.finish()


def applications(lab):
    """应用标识决定同一目标走哪条路，实际套接字与记录一致；指定线路失败时不换线、不直连。"""
    rule = {"id": "named", "type": "app", "value": APP, "action": "proxy", "routeID": "b"}
    # 回环地址一律直连，因此给本机加一个普通地址作为目标。
    site = "198.51.100.7"
    subprocess.run(["ip", "address", "replace", f"{site}/32", "dev", "lo"], check=True)
    with lab.exit() as a, lab.exit() as b, lab.instance(
            lab.route("a", a.port), lab.route("b", b.port), routePolicy="automatic",
            policy={"mode": "direct", "rules": [rule]}) as running:
        settings, client = running["bridge"], running["childPID"]
        with socket.create_server((site, 0)) as stream, socket.socket(type=socket.SOCK_DGRAM) as datagram:
            datagram.bind((site, 0))
            datagram.settimeout(10)
            for app, owner in (("org.test.other", client), (APP, b.pid)):
                for kind, target in (("tcp", stream), ("udp", datagram)):
                    host, port = target.getsockname()
                    session = Channel(settings, kind, host=host, port=port, app=app)
                    row, = lab.snapshot()["metrics"]["tunnels"]
                    proxied = app == APP
                    assert row["action"] == ("proxy" if proxied else "direct") and row["app"] == app, row
                    assert (row.get("ruleID"), row.get("routeID")) == (("named", "b") if proxied else (None, None)), row
                    assert row["capture"] == "transparent", row
                    if kind == "tcp":
                        with target.accept()[0] as peer:
                            assert owner in owners(port, "tcp")
                            session.tls.sendall(data(b"1234") + frame(END))
                            assert exactly(peer, 4) == b"1234"
                            peer.sendall(b"56")
                        assert exactly(session.tls, 8) == data(b"56") + frame(END)
                    else:
                        assert owner in owners(port, "udp")
                        session.send(b"1234")
                        message, peer = target.recvfrom(100)
                        assert message == b"1234"
                        target.sendto(b"56", peer)
                        assert session.receive() == b"56"
                    session.finish()
                    wait_until("业务结束", lambda: not lab.snapshot()["metrics"]["tunnels"])
            b.terminate()
            b.wait(10)
            for kind in ("tcp", "udp"):
                refused = Channel(settings, kind, accept=False, host=site, port=9, app=APP)
                assert refused.reply == {"ok": False, "code": "ECONNREFUSED"}, refused.reply
                refused.close()
        snapshot = lab.snapshot()
        metrics = snapshot["metrics"]
        assert [metrics[key] for key in ("directUpBytes", "directDownBytes", "proxyUpBytes", "proxyDownBytes")] == [
            8, 4, 8, 4], metrics
        failures = [event for event in snapshot["events"] if event["kind"] == "tunnel.failed"][-2:]
        for event in failures:
            assert (event["app"], event["routeID"], event["action"], event["ruleID"]) == (APP, "b", "proxy", "named")
    subprocess.run(["ip", "address", "del", f"{site}/32", "dev", "lo"], check=True)


def abandoned(lab):
    """等待授权或目标时扩展离开，立即撤销对端，不等建链期限。"""
    token = secret(lab.token.read_text())
    for kind in ("tcp", "udp", "ip"):
        entered, released, opened = threading.Event(), threading.Event(), []

        async def script(session):
            if session.alpn == TCP_ALPN:
                await session.reader.readexactly(37)
                entered.set()
                # 一直不回应 AUTH，客户端撤销后不得再收到 OPEN。
                opened.append(await session.reader.read())
                return released.set()
            await session.greet(token)
            if (await session.read(3))[0] == 0:
                await session.write(data(b"\0\3\5\0") + frame(END))
                return await session.reader.read()
            if kind == "udp":
                session.buffer = b""
            entered.set()
            assert await asyncio.wait_for(session.next(), 5) == (CANCEL, b"")
            released.set()

        capture = {"mode": "tun", "mtu": 1280, "dnsProxy": True} if kind == "ip" else {"mode": "transparent"}
        with Exit(CERTIFICATE, KEY, script) as exit, lab.instance(
                lab.route("a", exit.port), capture=capture, policy={"mode": "proxy"}) as running:
            channel = authenticate(running["bridge"])
            channel.sendall(json.dumps({"kind": kind, "host": "github.com", "port": 80}).encode() + b"\n")
            assert entered.wait(8), kind
            channel.close()
            assert released.wait(2), f"{kind}：没有及时撤销"
            assert not any(opened), opened
            wait_until("记录释放", lambda: not lab.snapshot()["metrics"]["activeCount"])


def identity(lab):
    """入口换代沿用监管者的身份，重新启动后全部更换；快照和事件不含私钥与令牌。"""
    probe = lambda settings: Channel(settings, "probe").close()
    with lab.instance(lab.route("a", 1)) as first:
        assert sorted(first["bridge"]) == ["bridgePort", "certificate", "token"]
        probe(first["bridge"])
        os.kill(first["childPID"], signal.SIGKILL)
        following = wait_until("入口重新监听", lambda: (now := lab.snapshot())["state"] == "listening"
                               and now["runID"] != first["runID"] and now)
        assert (following["supervisorID"], following["bridge"]) == (first["supervisorID"], first["bridge"])
        probe(first["bridge"])
    with lab.instance(lab.route("a", 1)) as fresh:
        assert all(fresh["bridge"][key] != first["bridge"][key] for key in ("certificate", "token"))
        try:
            probe({**fresh["bridge"], "token": first["bridge"]["token"]})
        except AssertionError:
            pass
        else:
            raise AssertionError("旧令牌仍然有效")
        probe(fresh["bridge"])
    for snapshot in (first, following, fresh):
        assert "PRIVATE KEY" not in json.dumps(snapshot)
        assert snapshot["bridge"]["token"] not in json.dumps(snapshot["events"])


class Resolver(threading.Thread):
    """出口一侧的 DNS over TCP 服务。`hold` 时收到查询后一直不应答。"""

    def __init__(self):
        super().__init__(daemon=True)
        self.queries, self.hold = [], False
        self.held = threading.Event()
        self.dropped = threading.Event()
        self.server = socket.create_server((LO, 53))
        self.start()

    def run(self):
        while True:
            peer, _ = self.server.accept()
            with peer:
                size, = struct.unpack("!H", exactly(peer, 2))
                query = exactly(peer, size)
                self.queries.append(query)
                if self.hold:
                    self.held.set()
                    peer.settimeout(10)
                    try:
                        assert not peer.recv(1)
                    except ConnectionResetError:
                        pass
                    self.dropped.set()
                    continue
                answer = dns.response(query, [dns.address(4 if query[-3] == 1 else 6)])
                peer.sendall(struct.pack("!H", len(answer)) + answer)


def names(lab):
    """DNS 按域名和应用分流：代理的由出口查询并缓存，切网后重查，出口失败时绝不许可直连。"""
    resolver = Resolver()
    rules = [{"id": "site", "type": "suffix", "value": "overseas.test", "action": "proxy"},
             {"id": "viewer", "type": "app", "value": APP, "action": "proxy"}]
    with lab.exit() as exit, lab.instance(lab.route("a", exit.port), policy={"mode": "direct", "rules": rules}) as running:
        def ask(packet, **fields):
            fields = {"host": LO, "port": 53, "protocol": "udp", **fields}
            channel = Channel(running["bridge"], "dns", accept=False,
                              query=base64.b64encode(packet).decode(), **fields)
            channel.close()
            return channel.reply

        for host in ("domestic.test", "printer.local"):
            assert ask(dns.query(host)) == {"ok": True, "direct": True}
        assert not resolver.queries
        a, aaaa, viewed = dns.query("www.overseas.test"), dns.query("www.overseas.test", 28), dns.query("domestic.test")
        for packet, version, fields in ((a, 4, {}), (aaaa, 6, {}), (viewed, 4, {"app": APP, "protocol": "tcp"})):
            answer = base64.b64decode(ask(packet, **fields)["answer"])
            assert answer == dns.response(packet, [dns.address(version)]), answer
        # 同一问题命中缓存，只换事务标识。
        again = base64.b64decode(ask(dns.query("www.overseas.test", identifier=567))["answer"])
        assert again[:2] == struct.pack("!H", 567) and resolver.queries == [a, aaaa, viewed]
        lab.console.call("networkChanged", networkID="ethernet/b", expected=lab.snapshot())
        assert "answer" in ask(a) and resolver.queries == [a, aaaa, viewed, a]

        resolver.hold = True
        channel = authenticate(running["bridge"])
        pending = base64.b64encode(dns.query("pending.overseas.test")).decode()
        channel.sendall(json.dumps({"kind": "dns", "host": LO, "port": 53, "protocol": "udp",
                                    "query": pending}).encode() + b"\n")
        assert resolver.held.wait(8)
        channel.close()
        assert resolver.dropped.wait(2), "扩展离开后远端查询没有撤销"
        resolver.hold = False

        exit.terminate()
        exit.wait(10)
        refused = ask(dns.query("new.overseas.test"))
        assert not refused["ok"] and refused["code"] and not {"direct", "answer"} & set(refused), refused


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--core", type=lambda text: Path(text).resolve(strict=True), required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="wataru-bridge-") as work:
        lab = Lab(args.core, Path(work))
        with lab.console:
            for check in (admission, applications, abandoned, identity, names):
                check(lab)
                print("通过", check.__doc__.split("；")[0].split("。")[0], flush=True)


if __name__ == "__main__":
    main()
