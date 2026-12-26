"""在断网的构建环境中对已预取的实际发行组件进行验收。"""

import argparse
import json
import os
from pathlib import Path
import stat
import struct
import subprocess
import sys
from tempfile import TemporaryDirectory


RUNTIME = Path(__file__).resolve().parents[2] / "packaging" / "runtime"
LOCK = json.loads((RUNTIME / "lock.json").read_text(encoding="utf-8"))


def fetch(system, arch, cache, output, expected_error=None):
    env = {"PATH": "", "WATARU_RUNTIME_CACHE": str(cache), "WATARU_RUNTIME_OFFLINE": "1"}
    result = subprocess.run(
        [sys.executable, "-IB", RUNTIME / "fetch.py", system, arch, output],
        env=env, capture_output=True, encoding="utf-8", check=False,
    )
    if expected_error is None:
        assert result.returncode == 0, result.stderr
    else:
        assert result.returncode != 0 and expected_error in result.stderr, result


def check_architecture(path, system, arm):
    assert stat.S_IMODE(path.stat().st_mode) == 0o755
    with path.open("rb") as binary:
        header = binary.read(32)
        if system == "linux":
            assert header[:6] == b"\x7fELF\x02\x01"
            assert struct.unpack_from("<H", header, 18)[0] == (183 if arm else 62)
            return
        magic, cpu, _, kind, commands = struct.unpack_from("<5I", header)
        assert magic == 0xFEEDFACF and kind == 2
        assert cpu == 0x0100000C  # CPU_TYPE_ARM64
        for _ in range(commands):
            cmd, size = struct.unpack("<II", binary.read(8))
            payload = binary.read(size - 8)
            if cmd == 0x32:  # LC_BUILD_VERSION
                platform_id, minimum = struct.unpack_from("<II", payload)
                assert platform_id == 1 and 0 < minimum <= 0x0E0000, (path, hex(minimum))
                print(f"{path.name}: macOS {minimum >> 16}.{minimum >> 8 & 255}.{minimum & 255}+")
                return
        raise AssertionError(f"{path}: 缺少 LC_BUILD_VERSION")


def check(system, arch, cache, work):
    arm = arch == "arm64"
    node_name = f"node-{LOCK['node']['version']}-{system}-{'arm64' if arm else 'x64'}.tar.gz"
    cloud_name = f"cloudflared-{system}-{'arm64' if arm else 'amd64'}"
    invalid = work / "invalid"
    output = work / "empty directory"
    output.mkdir()

    fetch("darwin", "amd64", invalid, output, "macOS 仅支持 arm64")
    fetch(system, arch, invalid, output, "离线缓存缺失")
    bad_node = invalid / LOCK["node"]["version"] / node_name
    bad_node.parent.mkdir(parents=True)
    bad_node.write_bytes(b"not an archive")
    fetch(system, arch, invalid, output, "SHA256")
    bad_node.unlink()
    bad_node.symlink_to(cache / LOCK["node"]["version"] / node_name)
    bad_cloud = invalid / LOCK["cloudflared"]["version"] / cloud_name
    bad_cloud.parent.mkdir(parents=True)
    bad_cloud.write_bytes(b"not cloudflared")
    fetch(system, arch, invalid, output, "SHA256")
    assert not list(output.iterdir()), "失败后不应留下半套可执行文件"
    fetch(system, arch, cache, output)
    assert {path.name for path in output.iterdir()} == {"node", "cloudflared"}
    fetch(system, arch, invalid, output, "输出位置已被占用")
    for path in output.iterdir():
        check_architecture(path, system, arm)

    for name in ("node", "cloudflared"):
        version = subprocess.check_output(
            [output / name, "--version"], env={"HOME": str(work), "PATH": "/usr/bin:/bin"},
            text=True, timeout=15,
        ).strip()
        wanted = LOCK[name]["version"]
        if name == "node":
            assert version == wanted, version
        else:
            assert version.split()[:3] == ["cloudflared", "version", wanted], version
        print(version)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("system", choices=("linux", "darwin"))
    parser.add_argument("arch", choices=("amd64", "arm64", "x86_64", "x64"))
    args = parser.parse_args()
    native = subprocess.check_output(
        [sys.executable, "-IB", RUNTIME / "fetch.py", "--native-arch"], text=True
    ).strip()
    if args.system != sys.platform or ("arm64" if args.arch == "arm64" else "x86_64") != native:
        parser.error(f"必须在目标系统和架构上验证，目前为 {sys.platform}/{native}")
    with TemporaryDirectory() as temporary:
        check(args.system, args.arch, Path(os.environ["WATARU_RUNTIME_CACHE"]).resolve(), Path(temporary))
    print(f"{args.system}/{args.arch}: 缺失、损坏、已有目录和离线构件检查通过")
