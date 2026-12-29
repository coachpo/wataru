"""获取已固定的官方 cloudflared，不执行目标平台的二进制。"""

import argparse
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory


LOCK = json.loads(Path(__file__).with_name("lock.json").read_text(encoding="utf-8"))


def native_arch():
    machine = platform.machine()
    if sys.platform == "darwin":
        if machine != "arm64":
            raise ValueError("macOS 仅支持原生 arm64，请使用 Apple 芯片 Mac 和原生 Python")
        return machine
    if machine in ("arm64", "aarch64"):
        return "arm64"
    if machine == "x86_64":
        return machine
    raise ValueError(f"不支持的构建架构: {machine}")


def verify(path, expected):
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    if digest.hexdigest() != expected:
        raise ValueError(f"{path}: SHA256 不符，预期 {expected}，实际 {digest.hexdigest()}")


def download(url, output):
    subprocess.run([
        "curl", "-q", "--fail", "--silent", "--show-error", "--location",
        "--proto", "=https", "--proto-redir", "=https", "--retry", "3",
        "--retry-all-errors", "--connect-timeout", "20", "--speed-time", "90", "--speed-limit", "1",
        "--output", str(output), url,
    ], check=True)


def cached(target, expected, offline, create):
    if target.is_file():
        verify(target, expected)
    elif offline:
        raise ValueError(f"离线缓存缺失: {target}")
    else:
        target.parent.mkdir(parents=True, exist_ok=True)
        # 只有通过校验的完整产物才能进入共享缓存。
        with TemporaryDirectory(dir=target.parent) as work:
            part = Path(work) / target.name
            create(part)
            verify(part, expected)
            part.replace(target)
    return target


def acquire(component, name, cache, offline):
    target = cache / component["version"] / name
    url = component["source"].format(version=component["version"], name=name)
    return cached(target, component["sha256"][name], offline, lambda out: download(url, out))


@contextmanager
def cloudflared_source(cache):
    """解出锁定的官方源码和 Go 工具链，交出在源码目录里为指定平台运行 go 的函数。"""
    go = LOCK["go"]
    cpu = "amd64" if native_arch() == "x86_64" else "arm64"
    compiler = f"{go['version']}.{sys.platform}-{cpu}.tar.gz"
    if compiler not in go["sha256"]:
        raise ValueError(f"没有锁定适用于 {sys.platform}/{platform.machine()} 的 Go 工具链")
    spec = LOCK["cloudflared"]
    commit = spec["commit"]
    source = cached(
        cache / spec["version"] / "cloudflared-source.tar.gz", spec["source_sha256"], False,
        lambda out: download(f"https://codeload.github.com/cloudflare/cloudflared/tar.gz/{commit}", out),
    )
    toolchain = acquire(go, compiler, cache, False)
    with TemporaryDirectory() as work:
        root = Path(work)
        for archive in (source, toolchain):
            subprocess.run(["tar", "-xzf", archive, "-C", root], check=True)

        def run(system, arch, command, *options):
            return subprocess.check_output([
                root / "go/bin/go", command, "-mod=readonly", "-modcacherw", *options,
            ], text=True, cwd=root / f"cloudflared-{commit}", env={
                "PATH": "/usr/bin:/bin", "GOTOOLCHAIN": "local", "GOENV": "off", "GOAUTH": "off",
                "GOWORK": "off", "GOPROXY": os.environ.get("GOPROXY") or "https://proxy.golang.org",
                "GOPATH": str(root / "modules"),
                "GOCACHE": str(root / "cache"), "GOOS": system, "GOARCH": arch, "CGO_ENABLED": "0",
            })

        yield run


def build_darwin(output, cache):
    # Cloudflare 的预编译 Darwin 资产要求 15.0；用同版官方源和纯 Go 内部链接，
    # 保留工具链实际支持的最低系统版本，不修改 Mach-O 加载命令。
    flags = (
        f"-X main.Version={LOCK['cloudflared']['version']} "
        "-X github.com/cloudflare/cloudflared/cmd/cloudflared/updater.BuiltForPackageManager=Wataru"
    )
    with cloudflared_source(cache) as go:
        go("darwin", "arm64", "build", "-trimpath", "-buildvcs=false", "-ldflags", flags, "-o", output,
           "./cmd/cloudflared")


def stage(platform, arch, directory, cache, offline):
    cpu = "arm64" if arch == "arm64" else "amd64"
    name = f"cloudflared-{platform}-{cpu}"
    spec = LOCK["cloudflared"]
    if platform == "darwin":
        connector = cached(
            cache / spec["version"] / name, spec["sha256"][name], offline,
            lambda out: build_darwin(out, cache),
        )
    else:
        connector = acquire(spec, name, cache, offline)
    binary = directory / "cloudflared"
    shutil.copyfile(connector, binary)
    binary.chmod(0o755)


def main():
    if sys.argv[1:] == ["--native-arch"]:
        print(native_arch())
        return
    parser = argparse.ArgumentParser(description=__doc__, epilog="单独指定 --native-arch 可查询原生架构")
    parser.add_argument("platform", choices=("linux", "darwin"))
    parser.add_argument("arch", choices=("arm64", "amd64", "x86_64", "x64"))
    parser.add_argument("output", type=Path, help="不存在或空的目标目录")
    args = parser.parse_args()
    if args.platform == "darwin" and args.arch != "arm64":
        parser.error("macOS 仅支持 arm64")
    native = native_arch()
    if ("arm64" if args.arch == "arm64" else "x86_64") != native:
        parser.error(f"只能获取本机原生架构 {native} 的组件")
    output = args.output
    if output.is_symlink() or (output.exists() and (not output.is_dir() or any(output.iterdir()))):
        parser.error(f"输出位置已被占用: {output}")
    output.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=output.parent) as work:
        cache = Path(os.environ.get("WATARU_RUNTIME_CACHE") or work).resolve()
        offline = os.environ.get("WATARU_RUNTIME_OFFLINE") == "1"
        ready = Path(work) / "ready"
        ready.mkdir()
        stage(args.platform, args.arch, ready, cache, offline)
        ready.rename(output)
    print(f"{output}: cloudflared {LOCK['cloudflared']['version']}")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        raise SystemExit(f"获取 cloudflared 失败: {error}") from error
