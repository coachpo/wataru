"""Mac ARM 临时 Loopback 应用与隔离的原生 Linux ARM 成品包互通。只在另行授权的 Mac 上运行。"""

import base64
from contextlib import contextmanager, suppress
import json
import os
from pathlib import Path
import re
import select
import shutil
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
import uuid


ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests/support"))
from console import Console

VERSION = (ROOT / "VERSION").read_text().strip()
APP = ROOT / "apps/macos/.build/Wataru Loopback.app"
PACKAGE = f"wataru-v{VERSION}-linux-arm64.tar.gz"
DOCKER = ["docker"]
if Path("/Applications/OrbStack.app").is_dir() or shutil.which("orb"):
    DOCKER.extend(["--context", "orbstack"])


# docker exec -i 不能在进程仍接收上传时用退出表示下行 EOF。
# 下行用四字节长度分帧，零长度表示 FIN；每个方向最多暂存一块。
CONNECT = """
import os, select, signal, socket, sys
signal.alarm(int(sys.argv[2]))
link = socket.create_connection(("127.0.0.1", int(sys.argv[1])))
link.setblocking(False)
os.set_blocking(1, False)
routes = {0: link.fileno(), link.fileno(): 1}
pending = {}
while routes or pending:
    inputs = [src for src, dst in routes.items() if dst not in pending]
    ready, writable, _ = select.select(inputs, list(pending), [])
    for dst in writable:
        data = pending.pop(dst)
        if rest := data[os.write(dst, data):]:
            pending[dst] = rest
    for src in ready:
        data = os.read(src, 65536)
        dst = routes[src]
        if not data:
            del routes[src]
        if dst == 1:
            pending[dst] = len(data).to_bytes(4, "big") + data
        elif data:
            pending[dst] = data
        else:
            link.shutdown(socket.SHUT_WR)
"""


def read_line(process):
    if not select.select([process.stdout], [], [], 30)[0]:
        raise TimeoutError("等待成品应答超时")
    value = process.stdout.readline()
    if not value:
        raise EOFError("成品应答前退出")
    return value


@contextmanager
def process(args, **options):
    with subprocess.Popen(args, stdin=subprocess.PIPE, stdout=subprocess.PIPE, **options) as child:
        try:
            yield child
            child.stdin.close()
            assert child.wait(timeout=15) == 0
        finally:
            if child.poll() is None:
                child.kill()


class Exit:
    def __init__(self, container):
        # 只允许本次专用容器：不向实际主机发布端口，出口也没有外网接口。
        assert re.fullmatch("[0-9a-f]{64}", container)
        info = subprocess.check_output([
            *DOCKER, "inspect", "-f",
            '{{index .Config.Labels "local.wataru.pair"}} {{.HostConfig.NetworkMode}} {{.Config.WorkingDir}}',
            container], text=True)
        assert info.strip() == "1 none /tmp/pair", info
        self.command = [*DOCKER, "exec", "-i", container]
        assert self.run("uname", "-m").strip() == b"aarch64"
        assert self.run("ls", "/sys/class/net").split() == [b"lo"]

    def run(self, *args, **options):
        return subprocess.check_output([*self.command, *args], timeout=60, **options)

    def cli(self, *args):
        return json.loads(self.run("wataru/bin/wataru", *args))

    def prepare(self):
        files = [f"dist/{PACKAGE}", f"dist/{PACKAGE}.sha256", "tests/network/quic.py",
                 "tests/support/dns.py", "tests/packaging/paired-targets.py"]
        files.extend("core/test/fixtures/tls-" + name + ".pem" for name in ["ca", "server", "server-key"])
        with subprocess.Popen(["tar", "--no-xattrs", "--format=ustar", "-cf", "-", *files], cwd=ROOT, stdout=subprocess.PIPE,
                              env={"PATH": "/usr/bin:/bin", "COPYFILE_DISABLE": "1"}) as archive:
            self.run("tar", "-xf", "-", "--no-same-owner", stdin=archive.stdout)
            assert archive.wait() == 0
        self.run("bash", "-ec", 'cd dist; sha256sum --strict -c "$1.sha256"; tar -xzf "$1" -C ..',
                 "--", PACKAGE)
        versions = self.cli("version")
        assert (versions["wataru"], versions["arch"]) == (VERSION, "arm64")
        return self.cli("setup", "--udp", "--tun", "--mtu", "1280")

    def exercise(self, peer, kind, version, dns):
        # 入口目标发生器和 TUN 都在 Linux 命名空间。通过标准流把真实数据报交给 Swift；
        # 业务回程必须反过来经过同一 Mac、成品客户端和真实的 IP 隧道。
        mtu = self.cli("ip", "status")["activeMTU"]
        assert mtu == (1280 if kind == "ip" else None)
        subprocess.run([*self.command, "bash", "-ec",
                        'exec python3 -IBu tests/network/quic.py "$1" "$2" "$3" 3>result.json',
                        "--", kind, str(version), json.dumps(dns)],
                       stdin=peer.stdout, stdout=peer.stdin, timeout=100, check=True)
        result = json.loads(self.run("cat", "result.json"))
        assert result["version"] == version and result["kind"] == kind
        assert result["quic"]["bytes"] == 262150
        if kind == "ip":
            assert result["tcp"]["bytes"] == 262150
            assert all(result["dnsWireBytes"][key] > 0 for key in ["tx_udp", "rx_udp"])
        print(result, flush=True)
        return result


@contextmanager
def forward(linux, port):
    failures = []

    class Server(socketserver.ThreadingTCPServer):
        def handle_error(self, request, client_address):
            failures.append(sys.exc_info()[1])

    class Handler(socketserver.BaseRequestHandler):
        def handle(self):
            args = [*linux.command, "python3", "-IBc", CONNECT, str(port), "120"]
            with subprocess.Popen(args, stdin=self.request, stdout=subprocess.PIPE) as child:
                # 容器内的 alarm 管不到 Docker 客户端或宿主端阻塞的 sendall。
                def expire():
                    child.kill()
                    with suppress(OSError):
                        self.request.shutdown(socket.SHUT_RDWR)

                limit = threading.Timer(125, expire)
                limit.start()
                try:
                    complete = self.download(child.stdout)
                    if code := child.wait():
                        raise subprocess.CalledProcessError(code, args)
                    if not complete:
                        raise EOFError("中继下行在 FIN 前截断")
                finally:
                    limit.cancel()
                    if child.poll() is None:
                        child.kill()

        def download(self, stream):
            while len(header := stream.read(4)) == 4:
                size = int.from_bytes(header, "big")
                if not size:
                    self.request.shutdown(socket.SHUT_WR)
                    return True
                data = stream.read(size)
                if len(data) != size:
                    break
                self.request.sendall(data)
            return False

    with Server(("127.0.0.1", 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        try:
            yield server.server_address[1]
        finally:
            server.shutdown()
            thread.join()
    if failures:
        raise failures[0]


@contextmanager
def client(call, config):
    call("preflight", config=config)
    runtime = call("start", routeID="pipe", configRevision=str(uuid.uuid4()), config=config)
    try:
        yield runtime
    finally:
        assert call("stop", expected=runtime)["state"] == "absent"


def check_flows(linux, config, call, isolated):
    with process([*linux.command, "python3", "-IB", "tests/packaging/paired-targets.py"]) as origin:
        targets = read_line(origin)
        challenges = json.loads(targets)
        fixed = dict(config, capture={"mode": "manual"}, fixedTarget="127.0.0.1:8080", policy={"mode": "direct"})
        with client(call, fixed) as runtime:
            with socket.create_connection(("127.0.0.1", runtime["boundPort"]), timeout=15) as stream:
                stream.sendall(b"fixed")
                stream.shutdown(socket.SHUT_WR)
                with stream.makefile("rb") as incoming:
                    response = incoming.read()
                    assert response == base64.b64decode(challenges["tag"]) + b"fixed", (
                        len(response), [(e["kind"], e.get("code"), e.get("stage"), e.get("routeID"))
                                        for e in call("snapshot")["events"]])
        rule = {"id": "test-exit", "type": "app", "value": "test.pair.via-exit", "action": "proxy", "routeID": "pipe"}
        proxy = dict(config, capture={"mode": "transparent", "dnsProxy": True}, dnsServers=["127.0.0.1"],
                     policy={"mode": "direct", "rules": [rule]})
        with client(call, proxy) as runtime:
            settings = json.dumps(runtime["bridge"]).encode() + b"\n"
            reply = subprocess.check_output(["./peer", "--flows"], input=settings + targets, timeout=30, **isolated)
            assert reply == b"OK\n"
            for version in (4, 6):
                with process(["./peer", f"--udp{version}"], **isolated) as peer:
                    peer.stdin.write(settings)
                    peer.stdin.flush()
                    assert read_line(peer) == b"READY\n"
                    rows = call("snapshot")["metrics"]["tunnels"]
                    assert any(row["protocol"] == "UDP" and row["app"] == rule["value"] and
                               row["ruleID"] == rule["id"] and row["routeID"] == "pipe" and
                               row["action"] == "proxy" for row in rows)
                    linux.exercise(peer, "udp", version, [])
    print("Fixed TCP, transparent TCP/UDP and split DNS passed", flush=True)
    return [[base64.b64decode(item).hex() for item in pair] for pair in challenges["questions"]]


def test(work, linux):
    env = {"PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "LANG": "en_US.UTF-8",
           "HOME": str(work), "TMPDIR": str(work), "CFFIXED_USER_HOME": str(work),
           "CLANG_MODULE_CACHE_PATH": str(work / "modules"), "XDG_STATE_HOME": str(work / "xdg"),
           "TUNNEL_STATE_DIR": str(work / "state"), "TUNNEL_ENV": str(work / "unused")}
    if "SDKROOT" in os.environ:
        env["SDKROOT"] = os.environ["SDKROOT"]
    isolated = {"env": env, "cwd": work}
    verify = ROOT / "packaging/macos/verify.py"
    assert subprocess.check_output([sys.executable, "-IB", verify, "--native-arch"], **isolated).strip() == b"arm64"
    app = work / APP.name
    subprocess.run(["ditto", APP, app], check=True, **isolated)
    subprocess.run([sys.executable, "-IB", verify, app, "loopback", "LOCALBUILD"], check=True, **isolated)
    subprocess.run(["bash", ROOT / "tests/packaging/build-peer.sh"], check=True, **isolated)

    def call(action, **fields):
        # 每次使用全新的适配器，模拟界面退出后重新认领后台。
        with Console(app / "Contents/Helpers/wataru-core", env["TUNNEL_STATE_DIR"], timeout=60, **isolated) as console:
            return console.call(action, **fields)

    info = linux.prepare()
    route = dict(id="pipe", kind="tcp", endpointID="linux", serverName=info["serverName"], dialHost="127.0.0.1")
    for key in ["caFile", "tokenFile"]:
        path = work / key
        path.write_bytes(linux.run("cat", info[key]))
        route[key] = str(path)
    linux.cli("start")
    try:
        assert linux.cli("doctor")["checks"]["server"]["authenticated"]["capabilities"]["ip"]
        with forward(linux, info["port"]) as port:
            route["dialPort"] = port
            config = dict(**route, listenHost="127.0.0.1", listenPort=0, selectedRouteID="pipe",
                          routePolicy="locked", routes=[route], policy={"mode": "smart", "rules": []},
                          networkID="other/pair", capture={"mode": "tun", "mtu": 1500}, bypass=[],
                          dnsServers=["10.77.0.1", "fd77:7761:7461:7275::1"], maxConnections=16,
                          connectTimeoutMs=10000, heartbeatTimeoutMs=30000, stallTimeoutMs=30000)
            questions = check_flows(linux, config, call, isolated)
            with client(call, config) as runtime:
                results = []
                for version in (4, 6):
                    with process([work / "peer"], **isolated) as peer:
                        peer.stdin.write(json.dumps(runtime["bridge"]).encode() + b"\n")
                        peer.stdin.flush()
                        assert read_line(peer) == b"READY\n"
                        results.append(linux.exercise(peer, "ip", version, questions))
                    deadline = time.monotonic() + 10
                    while linux.cli("ip", "status")["activeMTU"] is not None:
                        if time.monotonic() >= deadline:
                            raise TimeoutError("IP 会话未释放")
                        time.sleep(0.1)
                metrics = call("snapshot")["metrics"]
                for direction, key in [("tx_", "proxyUpBytes"), ("rx_", "proxyDownBytes")]:
                    measured = sum(count for run in results for section in ("dnsWireBytes", "wireBytes")
                                   for field, count in run[section].items() if field.startswith(direction))
                    assert metrics[key] == measured, (key, metrics[key], measured)
                assert metrics["directUpBytes"] == metrics["directDownBytes"] == 0
                print("Mac proxy bytes:", metrics["proxyUpBytes"], metrics["proxyDownBytes"])
    finally:
        assert linux.cli("stop")["manager"] is None
        assert linux.run("ls", "/sys/class/net").split() == [b"lo"]


if __name__ == "__main__":
    if not __debug__ or sys.platform != "darwin" or len(sys.argv) != 2:
        raise SystemExit("用法：python3 -IB tests/packaging/native-pair.py 专用容器完整ID")
    with tempfile.TemporaryDirectory(prefix="wataru-pair.", dir="/private/tmp") as tmp:
        try:
            test(Path(tmp), Exit(sys.argv[1]))
        finally:
            subprocess.run([sys.executable, "-IB", ROOT / "tests/packaging/detach-metal.py", tmp], check=True)
