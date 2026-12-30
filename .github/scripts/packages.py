"""只聚合同一提交、同一 CI Run 的成品。发布清单不含 Loopback。"""

import argparse
import hashlib
import os
from pathlib import Path
import re
import shutil


VERSION = (Path(__file__).resolve().parents[2] / "VERSION").read_text().strip()
if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", VERSION):
    raise SystemExit("VERSION 无效")
LINUX = ("linux-amd64", "linux-arm64")
RELEASE = (*LINUX, "macos-arm64-local")
CI = (*RELEASE, "macos-arm64-Loopback")
MANIFEST = "SHA256SUMS"


def filename(kind):
    if kind == "checksums":
        return MANIFEST
    if kind in LINUX:
        return f"wataru-v{VERSION}-{kind}.tar.gz"
    label = "-" + kind.removeprefix("macos-arm64-")
    return f"Wataru{label}-v{VERSION}-macos-arm64.dmg"


def artifact(kind, run):
    return f"wataru-v{VERSION}-{kind}-{os.environ['GITHUB_SHA']}-{run}"


def checksum(path):
    if path.is_symlink() or not path.is_file() or not path.stat().st_size:
        raise SystemExit(f"缺少有效成品：{path}")
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return f"{digest.hexdigest()}  {path.name}\n"


def compare(path, expected):
    if path.is_symlink() or not path.is_file() or path.read_bytes() != expected.encode():
        raise SystemExit(f"SHA256 校验失败：{path}")


def prepare(kind, directory):
    name = artifact(kind, os.environ["GITHUB_RUN_ID"])
    path = directory / filename(kind)
    line = checksum(path)
    stage = Path(os.environ["RUNNER_TEMP"]) / name
    stage.mkdir()
    shutil.copyfile(path, stage / path.name)
    if kind != "checksums":
        if kind in LINUX:
            compare(directory / (path.name + ".sha256"), line)
        (stage / (path.name + ".sha256")).write_text(line)
    with open(os.environ["GITHUB_OUTPUT"], "a") as out:
        print(f"name={name}\nfile={path.name}\npath={stage}", file=out)


def verify(directory, kind):
    path = directory / filename(kind)
    sidecar = directory / (path.name + ".sha256")
    if set(directory.iterdir()) != {path, sidecar}:
        raise SystemExit(f"成品清单不符：{directory}")
    line = checksum(path)
    compare(sidecar, line)
    return line


def collect(source, run, output, release=False):
    packages = {kind: source / artifact(kind, run) for kind in CI}
    lines = {kind: verify(folder, kind) for kind, folder in packages.items()}
    manifest = "".join(lines.values())
    if release:
        compare(source / artifact("checksums", run) / MANIFEST, manifest)
        packages = {kind: packages[kind] for kind in RELEASE}
        manifest = "".join(lines[kind] for kind in RELEASE)
    output.mkdir()
    for folder in packages.values():
        for path in folder.iterdir():
            shutil.copyfile(path, output / path.name)
    (output / MANIFEST).write_text(manifest)
    print(manifest, end="")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    stage = commands.add_parser("prepare")
    stage.add_argument("kind", choices=(*CI, "checksums"))
    stage.add_argument("directory", type=Path)
    build = commands.add_parser("collect")
    build.add_argument("source", type=Path)
    build.add_argument("run")
    build.add_argument("output", type=Path)
    build.add_argument("--release", action="store_true")
    args = parser.parse_args()
    if args.command == "prepare":
        prepare(args.kind, args.directory)
    else:
        collect(args.source, args.run, args.output, args.release)


if __name__ == "__main__":
    main()
