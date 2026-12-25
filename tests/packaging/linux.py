"""只在 --network none 的一次性 GNU Linux 容器里运行；不安装 Node，不接触真实用户。"""

import base64
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import ssl
import struct
import subprocess
import sys
import tarfile
import tempfile
import time

RUNTIME = Path(__file__).resolve().parents[2] / "packaging/runtime"
LOCK = json.loads((RUNTIME / "lock.json").read_text())


def native():
    if sys.platform != "linux":
        raise SystemExit("需要原生 GNU Linux")
    machine = subprocess.check_output(
        [sys.executable, "-IB", RUNTIME / "fetch.py", "--native-arch"], text=True
    ).strip()
    return {"arm64": ("arm64", "arm64", 183), "x86_64": ("amd64", "x64", 62)}[machine]


def until(read, predicate):
    deadline = time.monotonic() + 30
    while True:
        value = read()
        if predicate(value):
            return value
        if time.monotonic() > deadline:
            raise TimeoutError(value)
        time.sleep(0.1)


def exact(sock, length):
    result = bytearray()
    while len(result) < length:
        data = sock.recv(length - len(result))
        if not data:
            raise EOFError(f"{len(result)}/{length}")
        result.extend(data)
    return bytes(result)


def data(payload):
    return struct.pack("!BH", 0, len(payload)) + payload


def receive(tunnel, length):
    payload = bytearray()
    while len(payload) < length:
        kind, size = struct.unpack("!BH", exact(tunnel, 3))
        if kind == 2:
            assert not size
            continue
        assert kind == 0 and size <= 16384, (kind, size)
        payload.extend(exact(tunnel, size))
    assert len(payload) == length
    return bytes(payload)


@contextmanager
def authenticated(profile, version):
    """以独立 TLS 对端验证成品，不依赖仓库客户端或只检查端口。"""
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    context.minimum_version = ssl.TLSVersion.TLSv1_3
    context.load_verify_locations(cafile=profile["caFile"])
    alpn = "twinferry/7" if version == 7 else "simple-tunnel/6"
    context.set_alpn_protocols([alpn])
    token = base64.urlsafe_b64decode(Path(profile["tokenFile"]).read_text().strip() + "=")
    raw = socket.create_connection((profile["address"], profile["port"]), timeout=8)
    with context.wrap_socket(raw, server_hostname=profile["serverName"]) as tunnel:
        assert tunnel.selected_alpn_protocol() == alpn
        assert tunnel.cipher()[0] == "TLS_CHACHA20_POLY1305_SHA256"
        tunnel.sendall(bytes([version]) + token + struct.pack("!I", 90000))
        assert exact(tunnel, 5)[0] == 0
        yield tunnel
        assert exact(tunnel, 3) == b"\x01\0\0"
        tunnel.unwrap().close()


def traffic(profile, udp):
    with socket.socket(type=socket.SOCK_DGRAM if udp else socket.SOCK_STREAM) as echo:
        echo.bind(("127.0.0.1", 0))
        echo.settimeout(8)
        if not udp:
            echo.listen()
        target = b"\x01\x7f\0\0\x01" + struct.pack("!H", echo.getsockname()[1])
        with authenticated(profile, 7 if udp else 6) as tunnel:
            tunnel.sendall(data((b"\x01\0\0" if udp else b"") + target))
            payload = os.urandom(1200)
            if udp:
                assert receive(tunnel, 4) == b"\0\x01\0\0"
                packet = struct.pack("!H", len(payload)) + payload
                tunnel.sendall(data(packet[:1]) + data(packet[1:]))
                message, peer = echo.recvfrom(65535)
                assert message == payload
                echo.sendto(payload, peer)
                assert receive(tunnel, len(packet)) == packet
                tunnel.sendall(b"\x01\0\0")
            else:
                assert receive(tunnel, 1) == b"\0"
                with echo.accept()[0] as upstream:
                    upstream.settimeout(8)
                    tunnel.sendall(data(payload) + b"\x01\0\0")
                    assert exact(upstream, len(payload)) == payload
                    assert not upstream.recv(1)
                    upstream.sendall(payload)
                    upstream.shutdown(socket.SHUT_WR)
                    assert receive(tunnel, len(payload)) == payload


def verify(bundle, directory):
    arch, _, elf_machine = native()
    if not bundle.name.endswith(f"-linux-{arch}.tar.gz"):
        raise SystemExit(f"仅接受本机原生 linux-{arch} 软件包")
    metadata = bundle.with_name(bundle.name + ".sha256")
    with bundle.open("rb") as stream:
        assert metadata.read_text().split() == [hashlib.file_digest(stream, "sha256").hexdigest(), bundle.name]
    with tarfile.open(bundle) as archive:
        for entry in archive:
            parts = entry.name.split("/")
            assert parts[0] == "twinferry" and ".." not in parts
            assert entry.isdir() or entry.isfile()
            assert not entry.name.endswith((".token", ".pem", ".account.json", ".log", ".pid", "tunnel.env"))
            assert "test" not in parts
    directory.mkdir()
    subprocess.run(["tar", "-xzf", bundle, "-C", directory], check=True)
    root = directory / "twinferry"
    assert (root / "runtime/machine").read_text().strip() == os.uname().machine
    for path in ["bin/twinferry", "bin/twinferry-server", "bin/twinferry-tun-network", "lib/native-node"]:
        assert os.access(root / path, os.X_OK), path
    executables = ["runtime/node", "bin/uu-host", "bin/cloudflared", "bin/twinferry-tun",
                   "lib/twinferry-identity", "lib/child"]
    for path in executables:
        assert os.access(root / path, os.X_OK), path
    for path in [root / name for name in executables] + list((root / "runtime/lib").glob("*")):
        with path.open("rb") as binary:
            header = binary.read(20)
            assert header[:6] == b"\x7fELF\x02\x01" and struct.unpack_from("<H", header, 18)[0] == elf_machine, path
    assert subprocess.check_output([root / "lib/native-node", "--version"], env={}, text=True).strip() == LOCK["node"]["version"]
    assert (root / "systemd/twinferry.service").is_file()
    assert (root / "linux-tun.md").is_file()
    return root


def restore_exit(cli, destination, profile, config, identity):
    """模拟服务用户和路径均发生变化；恢复前不启动旧出口或复制运行状态。"""
    destination.mkdir()
    settings = destination / ".config/twinferry/config.json"
    settings.parent.mkdir(parents=True)
    shutil.copy2(config, settings)
    backup = settings.read_bytes()
    relocated = destination / "exit identity"
    shutil.copytree(identity, relocated)
    identity.rename(identity.with_name("offline-identity"))
    env = {"HOME": str(destination), "PATH": "/usr/bin:/bin"}
    secret = (relocated / "client.token").read_text().strip()

    def run(*args, expected=0):
        result = subprocess.run([cli, *args], env=env, cwd=destination, timeout=45,
                                capture_output=True, text=True, stdin=subprocess.DEVNULL)
        assert secret not in result.stdout + result.stderr
        assert result.returncode == expected, (args, result.returncode)
        return json.loads(result.stdout) if result.stdout else None

    # 不能把失效的绝对路径当作重新签发的理由；明确指定恢复位置后可正常工作。
    run("setup", expected=1)
    assert settings.read_bytes() == backup and not identity.exists()
    restored = run("setup", "--identity", str(relocated))
    for field in ("serverName", "fingerprint", "address", "port", "udp", "tun"):
        assert restored[field] == profile[field]
    assert run("status", expected=3)["manager"] is None
    try:
        run("start")
        server = run("doctor")["checks"]["server"]
        assert server["authenticated"]["capabilities"] == {"ip": False, "udp": False}
        assert server["serverName"] == profile["serverName"]
        assert server["tokenFile"] == str(relocated / "client.token")
        assert server["caFile"] == str(relocated / "ca.pem")
        traffic(server, udp=False)
    finally:
        run("stop")
    print("新用户目录恢复原身份、重新定位文件、Mac 参数核对及 v6 TCP 收发通过", flush=True)


def exercise(bundle, work):
    (work / "package.json").write_text('{"type":"module"}')
    first = verify(bundle, work / "package A")
    second = work / "package B"
    shutil.copytree(first, second, copy_function=os.link)
    user = work / "user"
    user.mkdir()
    state = user / "state"
    command = user / ".local/bin/twinferry"
    cli = first / "bin/twinferry"
    newer = second / "bin/twinferry"
    marker = "unexpected-inherited-credential"
    env = {
        "HOME": str(user), "PATH": "/usr/bin:/bin", "XDG_STATE_HOME": str(state),
        "XDG_CONFIG_HOME": str(user / "config"), "TUNNEL_ENV": str(user / "unused"),
        "TUNNEL_STATE_DIR": str(user / "legacy"), "TUNNEL_TOKEN": marker,
        "TUNNEL_TOKEN_FILE": "/not/a/token", "TUNNEL_ALLOW_TARGET": "localhost:1",
        "LANG": "C.UTF-8", "LD_LIBRARY_PATH": str(user / "foreign-libraries"),
    }
    assert not shutil.which("node", path=env["PATH"])
    secrets = [marker]

    def run(*args, expected=(0,), program=command, plain=False):
        result = subprocess.run([program, *args], env=env, cwd=user, capture_output=True,
                                text=True, timeout=45, stdin=subprocess.DEVNULL)
        output = result.stdout + result.stderr
        assert not any(secret in output for secret in secrets)
        assert result.returncode in expected, (args, result.returncode, output)
        return output if plain else json.loads(result.stdout)

    def uu():
        return run("uu", "status", expected=(0, 1, 3))

    def stop():
        result = run("stop")
        assert result["manager"] is None
        assert not (state / "twinferry/manager.pid").exists()

    # 只改一次性副本的机型标识，不需要构建、读取或运行其他架构的二进制。
    machine = second / "runtime/machine"
    machine.unlink()
    machine.write_text("not-native\n")
    for entry in (newer, second / "bin/twinferry-server"):
        assert "仅支持原生" in run("version", program=entry, expected=(1,), plain=True)
    machine.write_bytes((first / "runtime/machine").read_bytes())

    versions = run("version", program=cli)
    assert versions["uu"].startswith("uu-host ")
    assert versions["cloudflared"].split()[:3] == ["cloudflared", "version", LOCK["cloudflared"]["version"]]
    assert versions["node"] == LOCK["node"]["version"]
    arch, node_arch, _ = native()
    assert versions["arch"] == node_arch
    assert bundle.name == f'twinferry-v{versions["twinferry"]}-linux-{arch}.tar.gz'
    run("install", program=cli)
    assert command.resolve() == cli
    assert "--allow-target" in run("--help", program=command.with_name("twinferry-server"), plain=True)
    assert run("check-config", program=first / "bin/uu-host")["valid"]
    assert run("status", program=first / "bin/uu-host")["session"] == "stopped"
    print("版本与独立组件", versions, flush=True)

    try:
        # 从未启动就绑定失败，不得把预先占用的其他监听当成自己的出口。
        with socket.socket() as busy:
            busy.bind(("127.0.0.1", 0))
            busy.listen()
            cert = run("setup", "--name", "exit.test", "--port", str(busy.getsockname()[1]))
            config = Path(cert["configFile"])
            backup = work / "original-config.json"
            shutil.copy2(config, backup)
            identity = Path(cert["tokenFile"]).parent
            files = {f.name: f.read_bytes() for f in identity.iterdir()}
            assert set(files) == {"ca.pem", "client.token", "server-key.pem", "server-chain.pem"}
            assert all(not f.stat().st_mode & 0o077 for f in identity.iterdir())
            secrets.extend([files["client.token"].decode().strip(), "-----BEGIN PRIVATE KEY-----"])
            assert run("start", expected=(1,))["manager"] is None
        replacement = run("setup", "--new-identity", "--name", "::1")
        assert replacement["previousIdentity"] == str(identity)
        assert replacement["fingerprint"] != cert["fingerprint"]
        assert Path(replacement["tokenFile"]).read_bytes() != files["client.token"]
        # A 的证书和密钥仍然匹配，但 CA 来自 B。配置提交前必须按客户端的信任方式拒绝。
        mismatch = work / "wrong CA"
        shutil.copytree(identity, mismatch)
        shutil.copyfile(replacement["caFile"], mismatch / "ca.pem")
        old = config.read_bytes()
        assert "TLS 信任校验失败" in run("setup", "--identity", str(mismatch), "--name", "exit.test",
                                      expected=(1,), plain=True)
        assert config.read_bytes() == old
        assert run("doctor")["checks"]["server"]["serverName"] == "::1"
        # 停机期间换错证书文件，doctor 和 start 均不得宣告可用。
        ca = Path(replacement["caFile"])
        saved = ca.read_bytes()
        try:
            ca.write_bytes(files["ca.pem"])
            assert "TLS 信任校验失败" in run("doctor", expected=(1,))["checks"]["server"]["error"]
            rejected = run("start", expected=(1,))
            assert rejected["manager"] is None and "TLS 信任校验失败" in rejected["errors"][0]
            assert config.read_bytes() == old
        finally:
            ca.write_bytes(saved)
        restored = run("setup", "--identity", str(identity), "--name", "exit.test", "--uu", "--udp")
        assert restored["fingerprint"] == cert["fingerprint"]
        old = config.read_bytes()
        for bad, reason in [(("--allow-target", "localhost:8080"), "--allow-target"),
                            (("--name", "wrong.test"), "证书身份不符"),
                            (("--new-identity", "--name", "test..tls"), "DNS"),
                            (("--new-identity", "--name", "a" * 64 + ".test"), "DNS"),
                            (("--new-identity", "--name", "invalid.-test"), "DNS"),
                            (("--mtu", "1200"), "1280"),
                            (("--cloudflare-token", cert["tokenFile"]), "连接器不能使用")]:
            assert reason in run("setup", *bad, expected=(1,), plain=True)
            assert config.read_bytes() == old
        managed = run("start")
        pid = managed["manager"]
        server = managed["components"]["server"]["pid"]
        host = managed["components"]["uu"]
        assert host["account"]["session"] == "waiting_login"
        atomic = first / "runtime/lib/libatomic.so.1"
        if atomic.is_file():
            for worker in (pid, server):
                assert str(atomic) in Path(f"/proc/{worker}/maps").read_text()
        assert b"LD_LIBRARY_PATH=" not in Path(f"/proc/{host['pid']}/environ").read_bytes()
        assert run("start")["components"]["server"]["pid"] == server
        run("setup", "--no-uu", expected=(1,), plain=True)
        run("install", expected=(1,), program=newer, plain=True)
        assert run("doctor")["checks"]["server"]["authenticated"]["capabilities"] == {"ip": False, "udp": True}
        traffic(cert, udp=False)
        traffic(cert, udp=True)
        print("身份、v6 TCP 及 v7 UDP 收发、UU 无头等待和监听归属通过", flush=True)

        # 只中断本次隔离监管者的子进程。验证 UU 不受影响且恢复后仍能转发真实数据。
        assert int((state / "twinferry/manager.pid").read_text()) == pid
        assert Path(f"/proc/{server}/stat").read_text().split(") ")[1].split()[1] == str(pid)
        os.kill(server, signal.SIGKILL)
        recovered = until(lambda: run("server", "status", expected=(0, 1))["components"]["server"],
                          lambda row: row["state"] == "listening" and row["pid"] != server)
        assert recovered["restarts"] >= 1
        assert uu()["components"]["uu"]["pid"] == host["pid"]
        traffic(cert, udp=False)
        run("uu", "stop")
        assert run("server", "status")["components"]["server"]["pid"] == recovered["pid"]
        assert run("uu", "start")["components"]["uu"]["pid"] != host["pid"]
        restarted = run("restart")
        assert restarted["components"]["server"]["pid"] != recovered["pid"]
        assert restarted["manager"] == pid
        # 杀死本次启动的监管者，验证子进程不残留，并可回收旧 PID/套接字。
        assert int((state / "twinferry/manager.pid").read_text()) == pid
        assert bytes(first / "lib/control.js") in Path(f"/proc/{pid}/cmdline").read_bytes()
        os.kill(pid, signal.SIGKILL)
        for component in ("server", "uu"):
            child_pid = restarted["components"][component]["pid"]
            until(lambda: Path(f"/proc/{child_pid}").exists(), lambda exists: not exists)
        assert run("start")["manager"] != pid
        stop()

        # 已有独立主机不可被管理器认领或停止。
        standalone = subprocess.Popen([first / "bin/uu-host", "run"], env=env, cwd=user,
                                      stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            until(uu, lambda st: st["unmanagedUU"]["session"] == "waiting_login")
            partial = run("start", expected=(1,))
            assert partial["components"]["uu"]["state"] == "failed"
            stop()
            assert standalone.poll() is None
        finally:
            standalone.terminate()
            standalone.wait(timeout=10)
        print("进程恢复、组件隔离和独立 UU 保留通过", flush=True)

        card = work / "connector"
        card.write_text("invalid-synthetic-connector-token")
        run("setup", "--cloudflare-token", str(card))
        partial = run("start", expected=(1,))
        assert partial["components"]["cloudflare"]["state"] == "failed"
        assert partial["components"]["uu"]["account"]["session"] == "waiting_login"
        traffic(cert, udp=True)
        # 结构有效的合成令牌。只能在无外网容器运行，不能将鉴权或边缘连接记为成功。
        encoded = base64.b64encode(json.dumps({
            "a": "test", "t": "00000000-0000-0000-0000-000000000001", "s": "dGVzdA=="
        }).encode()).decode()
        secrets.append(encoded)
        card.write_text(encoded)
        run("cloudflare", "restart", expected=(0, 1))
        cloud = until(lambda: run("cloudflare", "status", expected=(0, 1))["components"]["cloudflare"],
                      lambda row: row["restarts"] > 0 and row["state"] == "backoff")
        assert not cloud.get("edgeReady")
        assert run("server", "status")["components"]["server"]["pid"] == partial["components"]["server"]["pid"]
        assert "edge discovery" in run("cloudflare", "logs", plain=True)
        assert "TUNNEL_TOKEN" not in run("logs", plain=True)
        stop()
        print("真实 cloudflared 令牌拒绝、离线退避和环境隔离通过", flush=True)

        uu_config = work / "host.toml"
        uu_config.write_text("[limits]\nmax_streams = 128\n")
        updated = run("setup", "--uu-config", str(uu_config), "--no-uu", "--cloudflare-token", str(card),
                      "--no-cloudflare", "--no-udp", "--tun", "--mtu", "1400")
        assert not updated["uu"] and not updated["cloudflare"]
        ip = run("ip", "status")
        assert ip["maxMTU"] == 1400 and not ip["helperReady"] and ip["helperError"]
        assert not run("doctor", expected=(1,))["checks"]["ip"]["helperReady"]
        run("setup", "--no-tun")
        run("install", program=newer)
        assert command.resolve() == newer
        run("start")
        assert run("doctor")["checks"]["server"]["authenticated"]["capabilities"] == {"ip": False, "udp": False}
        traffic(cert, udp=False)
        stop()
        run("install", program=cli)
        assert command.resolve() == cli
        foreground = subprocess.Popen([command, "run"], cwd=user, env=env, stdout=subprocess.DEVNULL)
        try:
            until(lambda: run("status", expected=(0, 1, 3)), lambda row: row["manager"] == foreground.pid)
        finally:
            foreground.terminate()
            assert foreground.wait(timeout=15) == 0
        assert run("status", expected=(3,))["manager"] is None
        run("uninstall")
        assert not command.is_symlink() and not command.with_name("twinferry-server").is_symlink()
        assert {f.name: f.read_bytes() for f in identity.iterdir()} == files
        assert not (user / "legacy").exists()
        print("安装、升级、回退、前台监管、卸载与身份保留通过", flush=True)
        restore_exit(newer, work / "new home", cert, backup, identity)
    finally:
        if (state / "twinferry/manager.pid").exists():
            stop()


if __name__ == "__main__":
    if not __debug__ or set(os.listdir("/sys/class/net")) != {"lo"}:
        raise SystemExit("必须在 --network none 一次性容器中启用断言")
    with tempfile.TemporaryDirectory(prefix="tf-") as directory:
        exercise(Path(sys.argv[1]).resolve(), Path(directory))
