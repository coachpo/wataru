"""系统扩展的本机桥，经完整的监管者、入口与出口核对。扩展一侧是独立的 Python 实现。

在仅有 lo 的一次性 Linux Docker 容器里以 root 运行：需要 NET_ADMIN 和回环地址的 53 端口。
用法: python3 -IB tests/integration/bridge.py --core wataru-core
"""

import argparse
import asyncio
import base64
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager
from http.client import HTTPConnection, parse_headers
import json
import os
from pathlib import Path
import secrets
import select
import signal
import socket
import ssl
import struct
import subprocess
import sys
import tempfile
import threading
import time
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests/support"))
from bridge import Channel, authenticate, connect, exactly
from console import Console
import dns
from tunnel import CANCEL, END, TCP_ALPN, Exit, address, data, frame, secret

FIXTURES = ROOT / "core/test/fixtures"
CERTIFICATE, KEY, CA = (str(FIXTURES / name) for name in ("tls-server.pem", "tls-server-key.pem", "tls-ca.pem"))
LO = "127.0.0.1"
ORIGINAL_DNS = ("127.0.0.2", 53)
SITE = "198.51.100.7"
APP = "org.test.proxy"


def wait_until(what, ready, limit=15):
    deadline = time.monotonic() + limit
    while not (value := ready()):
        assert time.monotonic() < deadline, f"等待超时：{what}"
        time.sleep(0.02)
    return value


@contextmanager
def site_address():
    # 回环目标一定直连，临时添加普通地址。已有的地址不能覆盖或在退出时删除。
    address = [f"{SITE}/32", "dev", "lo"]
    subprocess.run(["ip", "address", "add", *address], check=True)
    try:
        yield
    finally:
        subprocess.run(["ip", "address", "del", *address], check=True)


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
                process.log, _ = process.communicate(timeout=10)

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

    def wait_for_both_routes(self):
        def healthy():
            return {row["id"] for row in self.snapshot()["metrics"]["routes"] if row.get("healthy")} == {"a", "b"}

        wait_until("两条线路都通过认证探测", healthy)

    def reload_rules(self, running, database):
        """只用合成规则库，直接向监管者提交在线更新落盘后的重载动作。"""
        state = self.work / "state"
        staged = state / "rules.next"
        staged.write_text(json.dumps(database))
        staged.replace(state / "rules.json")
        expected = {key: running[key] for key in ("supervisorID", "runID", "state", "routeID", "configRevision")}
        request = {"entry": str(self.core.with_name("client.js")), "pidFile": str(state / "client.pid"),
                   "action": "reloadRules", "expected": expected}
        with socket.socket(socket.AF_UNIX) as control:
            control.settimeout(10)
            control.connect(str(state / f".wataru-{running['pid']}.sock"))
            control.sendall(json.dumps(request).encode() + b"\n")
            with control.makefile("rb") as reader:
                reply = json.loads(reader.readline())
                assert reply == {"data": {}}, reply
        current = self.snapshot()
        assert current["runID"] == running["runID"] and current["metrics"]["databaseVersion"] == database["version"]


def owners(target, table):
    """连向指定 IPv4 目标的套接字属于哪些进程。"""
    host, port = target.getsockname()
    address, = struct.unpack("=I", socket.inet_aton(host))
    rows = [line.split() for line in Path(f"/proc/net/{table}").read_text().splitlines()[1:]]
    inodes = {f"socket:[{row[9]}]" for row in rows if row[2] == f"{address:08X}:{port:04X}"}

    def matches(entry):
        # 枚举本进程时，读取 fd 目录本身的描述符已在枚举完成时关闭。
        try:
            return os.readlink(entry) in inodes
        except FileNotFoundError:
            return False

    found = set()
    for process in Path("/proc").iterdir():
        if process.name.isdigit():
            try:
                if any(matches(entry) for entry in (process / "fd").iterdir()):
                    found.add(int(process.name))
            except (FileNotFoundError, PermissionError):
                pass
    return found


def no_arrivals(*targets):
    ready, _, _ = select.select(targets, [], [], 0)
    assert not ready, f"目标收到额外连接或报文：{ready}"


def joined_ack(lab):
    """确认夹带应答时，独立扩展对端不能提交目标。"""
    token = secrets.token_bytes(32)
    settings = {"token": base64.b64encode(token).decode()}
    client, peer = socket.socketpair()
    with peer:
        # 只替换已完成 TLS 的字节通道，预先放入与 joinedAck 相同的一批明文。
        with client, patch("bridge.connect", return_value=client):
            peer.sendall(b'\0{"ok":true}\n')
            try:
                Channel(settings, "tcp", host=SITE, port=80).close()
            except AssertionError:
                pass
        assert exactly(peer, len(token)) == token
        assert not peer.recv(1), "令牌确认夹带应答时仍发送了目标"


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
    """同一目标按应用分流，指定线路失效后 TCP、UDP 各失败一次，不换线、不直连。"""
    rule = {"id": "named", "type": "app", "value": APP, "action": "proxy", "routeID": "b"}
    with socket.create_server((SITE, 0)) as stream, socket.socket(type=socket.SOCK_DGRAM) as datagram:
        datagram.bind(stream.getsockname())
        targets = [("tcp", stream), ("udp", datagram)]
        for _, target in targets:
            target.settimeout(10)
        with lab.exit() as a, lab.exit() as b, lab.instance(
                lab.route("a", a.port), lab.route("b", b.port), routePolicy="automatic",
                policy={"mode": "direct", "rules": [rule]}) as running:
            lab.wait_for_both_routes()
            settings, client = running["bridge"], running["childPID"]
            for app, owner in (("org.test.other", client), (APP, b.pid)):
                for kind, target in targets:
                    host, port = target.getsockname()
                    session = Channel(settings, kind, host=host, port=port, app=app)
                    row, = lab.snapshot()["metrics"]["tunnels"]
                    proxied = app == APP
                    assert row["action"] == ("proxy" if proxied else "direct") and row["app"] == app, row
                    assert (row.get("ruleID"), row.get("routeID")) == (("named", "b") if proxied else (None, None)), row
                    assert row["capture"] == "transparent", row
                    assert owners(target, kind) == {owner}
                    if kind == "tcp":
                        with target.accept()[0] as peer:
                            session.tls.sendall(data(b"1234") + frame(END))
                            assert exactly(peer, 4) == b"1234"
                            peer.sendall(b"56")
                        assert exactly(session.tls, 8) == data(b"56") + frame(END)
                    else:
                        session.send(b"1234")
                        message, peer = target.recvfrom(100)
                        assert message == b"1234"
                        target.sendto(b"56", peer)
                        assert session.receive() == b"56"
                    session.finish()
                    wait_until("业务结束", lambda: not lab.snapshot()["metrics"]["tunnels"])
            b.terminate()
            b.wait(10)
            cursor = lab.snapshot()["cursor"]
            for kind, target in targets:
                host, port = target.getsockname()
                refused = Channel(settings, kind, accept=False, host=host, port=port, app=APP)
                assert refused.reply == {"ok": False, "code": "ECONNREFUSED"}, refused.reply
                assert not owners(target, kind)
                refused.ended()
            snapshot = lab.console.call("snapshot", cursor=cursor)
            metrics = snapshot["metrics"]
            assert not metrics["tunnels"] and not snapshot["gap"]
            assert [metrics[key] for key in ("directUpBytes", "directDownBytes", "proxyUpBytes", "proxyDownBytes")] == [
                8, 4, 8, 4], metrics
            events = [event for event in snapshot["events"] if event["kind"] in ("tunnel.failed", "tunnel.opened")]
            assert [event["kind"] for event in events] == ["tunnel.failed", "tunnel.failed"], events
            for event, (kind, target) in zip(events, targets):
                assert (event["protocol"], event["target"]) == (kind.upper(), f"{SITE}:{target.getsockname()[1]}"), event
                assert (event["runID"], event["code"]) == (running["runID"], "ECONNREFUSED"), event
                assert (event["app"], event["routeID"], event["action"], event["ruleID"]) == (APP, "b", "proxy", "named")
        no_arrivals(stream, datagram)
        assert f" → {SITE}:" not in a.log, a.log


def http_posts(lab):
    """双线路 HTTP：目标返回 503 或收到 POST 后中断，正文都只交付一次。"""
    with socket.create_server((SITE, 0)) as busy, socket.create_server((SITE, 0)) as broken:
        with lab.exit() as a, lab.exit() as b, lab.instance(
                lab.route("a", a.port), lab.route("b", b.port), routePolicy="automatic",
                policy={"mode": "proxy"}, capture={"mode": "manual"}) as running:
            lab.wait_for_both_routes()
            exits = {"a": a, "b": b}
            visits = {}
            for target, path, status, response in ((busy, "error", 503, b"busy"), (broken, "cancel", 502, b"")):
                target.settimeout(10)
                address = f"{SITE}:{target.getsockname()[1]}"
                body = f"{path}-{secrets.token_hex(16)}".encode()
                with closing(HTTPConnection(LO, running["boundPort"], timeout=10)) as client:
                    client.request("POST", f"http://{address}/{path}", body, {"Connection": "close"})
                    with target.accept()[0] as peer, peer.makefile("rb") as request:
                        peer.settimeout(10)
                        method, url, _ = request.readline().split()
                        assert method == b"POST" and url.endswith(f"/{path}".encode())
                        headers = parse_headers(request)
                        assert headers["Host"] == address and request.read(int(headers["Content-Length"])) == body
                        row, = lab.snapshot()["metrics"]["tunnels"]
                        assert (row["protocol"], row["action"]) == ("HTTP", "proxy"), row
                        selected = exits[row["routeID"]]
                        assert owners(target, "tcp") == {selected.pid}
                        visits[address] = selected
                        if target is busy:
                            peer.sendall(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\n\r\nbusy")
                    with client.getresponse() as reply:
                        assert (reply.status, reply.read()) == (status, response)
                wait_until("HTTP 请求结束", lambda: not lab.snapshot()["metrics"]["tunnels"])
        # 健康探测也连接出口，但不得提交目标。两条线路各自核对实际建立的目标隧道。
        no_arrivals(busy, broken)
        for address, selected in visits.items():
            for process in exits.values():
                if process is selected:
                    opened = [line for line in process.log.splitlines()
                              if " 隧道 " in line and line.endswith(f" → {address}")]
                    assert len(opened) == 1, (address, process.log)
                else:
                    assert f" → {address}" not in process.log, process.log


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


def dns_request(settings, packet, **fields):
    fields = {"host": ORIGINAL_DNS[0], "port": ORIGINAL_DNS[1], "protocol": "udp", **fields}
    with closing(Channel(settings, "dns", accept=False, query=base64.b64encode(packet).decode(), **fields)) as channel:
        return channel.reply


def provider_lookup(settings, packet, **fields):
    """模拟扩展：只在桥明确放行时才把原始报文发往原解析器。"""
    reply = dns_request(settings, packet, **fields)
    assert reply["ok"], reply
    if not reply.get("direct"):
        return base64.b64decode(reply["answer"])
    assert reply == {"ok": True, "direct": True} and fields.get("protocol", "udp") == "udp", reply
    with socket.socket(type=socket.SOCK_DGRAM) as client:
        client.settimeout(10)
        client.connect(ORIGINAL_DNS)
        client.send(packet)
        return client.recv(65535)


def tcp_query(peer):
    size, = struct.unpack("!H", exactly(peer, 2))
    return exactly(peer, size)


def ip_with_dns(lab):
    """单连接上限下，常驻 IP 和路由订阅不挤占 DNS 查询。"""
    token = secret(lab.token.read_text())
    query = dns.query("proxy.test")
    answer = dns.response(query, [dns.address()])

    async def script(session):
        await session.greet(token)
        if session.alpn == TCP_ALPN:
            target = address(LO, 53)
            assert await session.read(len(target)) == target
            await session.write(data(b"\0"))
            assert await session.read(2 + len(query)) == struct.pack("!H", len(query)) + query
            await session.write(data(struct.pack("!H", len(answer)) + answer) + frame(END))
            assert await session.rest() == b""
            return
        opening = await session.read(3)
        assert opening in (b"\0\0\0", b"\2\5\0"), opening
        await session.write(data(b"\0\3\5\0"))
        if opening[0] == 0:
            assert await session.rest() == b""
            return await session.write(frame(END))
        await session.reader.read()

    capture = {"mode": "tun", "mtu": 1280, "dnsProxy": True}
    with Exit(CERTIFICATE, KEY, script) as exit, lab.instance(
            lab.route("a", exit.port), capture=capture, policy={"mode": "proxy"}, maxConnections=1) as running:
        settings = running["bridge"]
        with closing(Channel(settings, "ip")) as ip, closing(Channel(settings, "routes")) as routes:
            assert routes.line() == ip.reply
            assert dns_request(settings, query) == {"ok": True, "answer": base64.b64encode(answer).decode()}
            lab.console.call("networkChanged", networkID="ethernet/b", expected=lab.snapshot())
            assert routes.line() == ip.reply


def names(lab):
    """同一域名按应用与规则重载改变 DNS 落点，切网重查，出口失败不直连。"""
    rules = [{"id": "site", "type": "suffix", "value": "overseas.test", "action": "proxy"},
             {"id": "viewer", "type": "app", "value": APP, "action": "proxy"}]
    with (socket.socket(type=socket.SOCK_DGRAM) as local, socket.create_server((LO, 53)) as remote,
          lab.exit() as exit, lab.instance(lab.route("a", exit.port), policy={"mode": "smart", "rules": rules}) as running,
          ThreadPoolExecutor(max_workers=1) as provider):
        local.bind(ORIGINAL_DNS)
        remote.settimeout(10)
        settings = running["bridge"]
        udp_queries, tcp_queries = [], []

        def classify(version, group):
            sites = {"cn": ["domestic.test"], "foreign": ["overseas.test"]}
            sites[group].append("moving.test")
            lab.reload_rules(running, {"version": version, "geosite": sites,
                                       "geoip": {"cn": ["203.0.113.0/24"], "foreign": ["192.0.2.0/24"]}})

        def lookup(packet, upstream, version=4, **fields):
            # 两侧解析器都在监听，先核对查询去向与内容，再放行带有不同地址的应答。
            result = provider.submit(provider_lookup, settings, packet, **fields)
            ready, _, _ = select.select([local, remote], [], [], 10)
            assert ready == [upstream], (packet, ready)
            answer = dns.response(packet, [dns.address(version, 1 if upstream is local else 2)])
            if upstream is local:
                query, sender = local.recvfrom(65535)
                udp_queries.append(query)
                assert query == packet, query
                assert owners(local, "udp") == {os.getpid()}
                local.sendto(answer, sender)
            else:
                with remote.accept()[0] as peer:
                    peer.settimeout(10)
                    query = tcp_query(peer)
                    tcp_queries.append(query)
                    assert query == packet, query
                    assert owners(remote, "tcp") == {exit.pid}
                    peer.sendall(struct.pack("!H", len(answer)) + answer)
            assert result.result(timeout=10) == answer
            no_arrivals(local, remote)

        classify("1", "foreign")
        viewed = dns.query("domestic.test")
        nearby = [viewed, dns.query("domestic.test", 28), dns.query("printer.local"), dns.query("unlisted.test")]
        for packet, version in zip(nearby, (4, 6, 4, 4)):
            lookup(packet, local, version)
        assert udp_queries == nearby and not tcp_queries
        a, aaaa = dns.query("www.overseas.test"), dns.query("www.overseas.test", 28)
        lookup(a, remote)
        lookup(aaaa, remote, 6)
        lookup(viewed, remote, app=APP)
        lookup(viewed, remote, app=APP, protocol="tcp")
        # 同一问题命中缓存，只换事务标识。
        again = provider_lookup(settings, dns.query("www.overseas.test", identifier=567))
        assert again[:2] == struct.pack("!H", 567)
        no_arrivals(local, remote)
        lab.console.call("networkChanged", networkID="ethernet/b", expected=lab.snapshot())
        lookup(a, remote)
        assert tcp_queries == [a, aaaa, viewed, viewed, a] and udp_queries == nearby

        moving = dns.query("moving.test", 28)
        lookup(moving, remote, 6)
        cached = provider_lookup(settings, moving)
        assert cached[:2] == moving[:2] and cached[-16:] == dns.address(6, 2)[-16:]
        no_arrivals(local, remote)
        classify("2", "cn")
        lookup(moving, local, 6)
        classify("3", "foreign")
        lookup(moving, remote, 6)
        assert udp_queries == [*nearby, moving] and tcp_queries == [a, aaaa, viewed, viewed, a, moving, moving]

        pending = dns.query("pending.overseas.test")
        with authenticate(settings) as channel:
            channel.sendall(json.dumps({"kind": "dns", "host": ORIGINAL_DNS[0], "port": 53, "protocol": "udp",
                                        "query": base64.b64encode(pending).decode()}).encode() + b"\n")
            with remote.accept()[0] as peer:
                peer.settimeout(10)
                assert tcp_query(peer) == pending
                channel.close()
                peer.settimeout(2)
                try:
                    assert not peer.recv(1), "扩展离开后远端查询没有撤销"
                except ConnectionResetError:
                    pass

        exit.terminate()
        exit.wait(10)
        refused = dns_request(settings, dns.query("new.overseas.test"))
        assert not refused["ok"] and refused["code"] and not {"direct", "answer"} & set(refused), refused
        no_arrivals(local, remote)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--core", type=lambda text: Path(text).resolve(strict=True), required=True)
    args = parser.parse_args()
    if (not __debug__ or sys.platform != "linux" or not Path("/.dockerenv").is_file()
            or socket.if_nameindex() != [(1, "lo")]):
        parser.error("需要仅有 lo 的一次性 Docker --network none 容器，且不能关闭断言")
    with site_address(), tempfile.TemporaryDirectory(prefix="wataru-bridge-") as work:
        lab = Lab(args.core, Path(work))
        with lab.console:
            for check in (joined_ack, admission, applications, http_posts, abandoned, identity, ip_with_dns, names):
                check(lab)
                print("通过", check.__doc__.split("；")[0].split("。")[0], flush=True)


if __name__ == "__main__":
    main()
