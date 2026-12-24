"""获取已固定的官方运行时，不执行目标平台的二进制。"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tarfile
from tempfile import TemporaryDirectory


LOCK = json.loads(Path(__file__).with_name("lock.json").read_text(encoding="utf-8"))


def native_arch():
    if sys.platform == "darwin":
        import ctypes
        import errno

        # uname 只反映当前进程看到的架构，必须在当前进程中查询转译标志。
        translated = ctypes.c_int()
        size = ctypes.c_size_t(ctypes.sizeof(translated))
        query = ctypes.CDLL(None, use_errno=True).sysctlbyname
        query.argtypes = (ctypes.c_char_p, ctypes.c_void_p, ctypes.POINTER(ctypes.c_size_t),
                          ctypes.c_void_p, ctypes.c_size_t)
        if query(b"sysctl.proc_translated", ctypes.byref(translated), ctypes.byref(size), None, 0) == -1:
            code = ctypes.get_errno()
            if code != errno.ENOENT:
                raise OSError(code, os.strerror(code))
        if translated.value:
            raise ValueError("请使用原生架构的终端和 Python，不支持转译构建")
    machine = platform.machine()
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


def build_darwin(arch, output, cache):
    # Cloudflare 的预编译 Darwin 资产要求 15.0；用同版官方源和纯 Go 内部链接，
    # 保留工具链实际支持的最低系统版本，不修改 Mach-O 加载命令。
    spec = LOCK["cloudflared"]
    commit = spec["commit"]
    source = cached(
        cache / spec["version"] / "cloudflared-source.tar.gz", spec["source_sha256"], False,
        lambda out: download(f"https://codeload.github.com/cloudflare/cloudflared/tar.gz/{commit}", out),
    )
    go = LOCK["go"]
    compiler = f"{go['version']}.{sys.platform}-{arch}.tar.gz"
    if compiler not in go["sha256"]:
        raise ValueError(f"不支持在 {sys.platform}/{platform.machine()} 上构建 macOS 运行时")
    toolchain = acquire(go, compiler, cache, False)
    with TemporaryDirectory() as work:
        root = Path(work)
        for archive in (source, toolchain):
            subprocess.run(["tar", "-xzf", archive, "-C", root], check=True)
        flags = (
            f"-X main.Version={spec['version']} "
            "-X github.com/cloudflare/cloudflared/cmd/cloudflared/updater.BuiltForPackageManager=TwinFerry"
        )
        subprocess.run([
            root / "go/bin/go", "build", "-trimpath", "-buildvcs=false", "-mod=readonly",
            "-modcacherw", "-ldflags", flags, "-o", output, "./cmd/cloudflared",
        ], check=True, cwd=root / f"cloudflared-{commit}", env={
            "PATH": "/usr/bin:/bin", "GOTOOLCHAIN": "local", "GOENV": "off", "GOAUTH": "off",
            "GOWORK": "off", "GOPROXY": os.environ.get("GOPROXY") or "https://proxy.golang.org",
            "GOPATH": str(root / "modules"),
            "GOCACHE": str(root / "cache"), "GOOS": "darwin", "GOARCH": arch, "CGO_ENABLED": "0",
        })


def unpack(archive, member, output):
    # 只取指定的普通文件，忽略上游目录、权限、符号链接和 npm 工具。
    with tarfile.open(archive, "r|gz") as bundle:
        for item in bundle:
            if item.name == member and item.isfile():
                with bundle.extractfile(item) as source, output.open("xb") as dest:
                    shutil.copyfileobj(source, dest)
                return
    raise ValueError(f"{archive}: 找不到 {member}")


def stage(platform, arch, directory, cache, offline):
    node_arch = "arm64" if arch == "arm64" else "x64"
    cf_arch = "arm64" if arch == "arm64" else "amd64"
    node_base = f"node-{LOCK['node']['version']}-{platform}-{node_arch}"
    cf_name = f"cloudflared-{platform}-{cf_arch}"
    node = acquire(LOCK["node"], node_base + ".tar.gz", cache, offline)
    spec = LOCK["cloudflared"]
    if platform == "darwin":
        connector = cached(
            cache / spec["version"] / cf_name, spec["sha256"][cf_name], offline,
            lambda out: build_darwin(cf_arch, out, cache),
        )
    else:
        connector = acquire(spec, cf_name, cache, offline)
    unpack(node, node_base + "/bin/node", directory / "node")
    binary = directory / "cloudflared"
    shutil.copyfile(connector, binary)
    (directory / "node").chmod(0o755)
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
    native = native_arch()
    if ("arm64" if args.arch == "arm64" else "x86_64") != native:
        parser.error(f"只能获取本机原生架构 {native} 的运行时")
    output = args.output
    if output.is_symlink() or (output.exists() and (not output.is_dir() or any(output.iterdir()))):
        parser.error(f"输出位置已被占用: {output}")
    output.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=output.parent) as work:
        cache = Path(os.environ.get("TWINFERRY_RUNTIME_CACHE") or work).resolve()
        offline = os.environ.get("TWINFERRY_RUNTIME_OFFLINE") == "1"
        ready = Path(work) / "ready"
        ready.mkdir()
        stage(args.platform, args.arch, ready, cache, offline)
        ready.rename(output)
    print(f"{output}: Node.js {LOCK['node']['version']}, cloudflared {LOCK['cloudflared']['version']}")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, tarfile.TarError, subprocess.CalledProcessError) as error:
        raise SystemExit(f"获取运行时失败: {error}") from error
