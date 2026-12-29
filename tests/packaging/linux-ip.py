"""在独立、只含 lo 和 /dev/net/tun 的容器验证成品服务器与真实 Linux TUN。"""

from importlib import import_module
import json
import os
from pathlib import Path
import socket
import struct
import subprocess
import sys
import tempfile


TESTS = Path(__file__).resolve().parents[1]
sys.path[:0] = [str(TESTS / name) for name in ("packaging", "network", "support")]
echo = import_module("linux-echo")
package = import_module("linux")
tunnel_protocol = import_module("tunnel")


def check(bundle, work):
    work.chmod(0o755)
    app = package.verify(bundle, work / "package")
    command = app / "bin/wataru"
    helper = app / "bin/wataru-tun"
    guest = work / "guest"
    guest.mkdir()
    os.chown(guest, 65534, 65534)
    os.chown(helper, 0, 65534)
    helper.chmod(0o750)

    def run(*args, expected=0):
        result = subprocess.run(
            [command, *args], user=65534, group=65534, extra_groups=[], cwd=guest, text=True,
            capture_output=True, timeout=45,
            env={"HOME": str(guest), "XDG_STATE_HOME": str(guest / "state"), "PATH": "/usr/bin:/bin",
                 "XDG_CONFIG_HOME": str(guest / "config"), "TUNNEL_ENV": str(guest / "unused"),
                 "TUNNEL_STATE_DIR": str(guest / "unused-state")},
        )
        assert result.returncode == expected, (args, result.stdout, result.stderr)
        return json.loads(result.stdout)

    with socket.socket() as reservation:
        reservation.bind(("127.0.0.1", 0))
        profile = run("setup", "--port", str(reservation.getsockname()[1]), "--tun", "--mtu", "1350")
    # 切换软件包前，新目录的 helper 还没有权限，但仍能独立核对已有出口身份。
    preflight = run("doctor", expected=1)["checks"]
    for field in ("serverName", "fingerprint"):
        assert preflight["server"][field] == profile[field]
    assert "authenticated" not in preflight["server"]
    not_ready = preflight["ip"]
    assert not_ready["helperReady"] is False and "CAP_NET_ADMIN" in not_ready["helperError"]
    subprocess.run(["setcap", "cap_net_admin=ep", helper], check=True)
    try:
        state = run("start")
        for pid in (state["manager"], state["components"]["server"]["pid"]):
            assert "CapEff:\t0000000000000000" in Path(f"/proc/{pid}/status").read_text()
        checks = run("doctor")["checks"]
        assert checks["server"]["authenticated"]["capabilities"] == {"ip": True, "udp": False}
        assert checks["ip"]["helperReady"] and checks["ip"]["activeMTU"] is None
        with tunnel_protocol.authenticated(profile, packet=True) as tunnel:
            tunnel.sendall(tunnel_protocol.data(struct.pack("!BH", 2, 1400)))
            assert tunnel_protocol.receive(tunnel, 4) == struct.pack("!BBH", 0, 2, 1350)
            assert run("ip", "status")["activeMTU"] == 1350
            for family in (4, 6):
                payload = os.urandom(1350 - (28 if family == 4 else 48))
                frame = echo.request(family, payload)
                assert len(frame) == 1350
                tunnel.sendall(tunnel_protocol.data(struct.pack("!H", len(frame)) + frame))
                reply = tunnel_protocol.receive(tunnel, 1352)
                assert int.from_bytes(reply[:2], "big") == 1350
                echo.verify(reply[2:], family, payload)
            tunnel.sendall(b"\x01\0\0")
        package.until(lambda: run("ip", "status")["activeMTU"], lambda mtu: mtu is None)
        print("成品：普通用户监管、能力检查、真实 TUN、IPv4/IPv6、MTU 1350 及回收通过")
    finally:
        run("stop")


if __name__ == "__main__":
    if not __debug__ or not Path("/.dockerenv").exists() or set(os.listdir("/sys/class/net")) != {"lo"}:
        raise SystemExit("必须在 --network none 一次性 Docker 容器中启用断言")
    with tempfile.TemporaryDirectory(prefix="wataru-ip-") as directory:
        check(Path(sys.argv[1]).resolve(), Path(directory))
