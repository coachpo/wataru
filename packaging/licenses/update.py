"""升级 Rust 工具链或 cloudflared 之后，重新登记它们的声明原文。需要联网，不参与构建。

    python3 -IB packaging/licenses/update.py rust          # 工具链须带 rust-src 组件
    python3 -IB packaging/licenses/update.py cloudflared
"""

import json
import os
from pathlib import Path
import re
import sys
from tempfile import TemporaryDirectory

HERE = Path(__file__).resolve().parent
sys.path[:0] = [str(HERE), str(HERE.parent / "runtime")]
import fetch
from notices import output, render, reviewed, settle
from originals import COMMENTS, NOTICE, collect, decode, documents, files

# 随工具链提供，但只有 test 和 proc_macro 使用，不会链接进程序。
UNLINKED = {"getopts", "rustc_literal_escaper"}
# 随包的 cloudflared 对应的系统和架构。
PLATFORMS = (("linux", "arm64"), ("linux", "amd64"), ("darwin", "arm64"))


def read(path):
    return decode(path.read_bytes())


def save(name, introduction, title, found):
    """found 是各组件的许可证和原文。先写入，再报告还需要人工登记的组件。"""
    components = {component: license for component, (license, _) in found.items()}
    texts = {component: originals for component, (_, originals) in found.items()}
    (HERE / name).write_text(f"{introduction}\n\n{render({title: components}, texts)}", encoding="utf-8")
    print(f"{name}: {len(components)} 个组件")
    for component, (license, originals) in sorted(found.items()):
        settle(component, license, originals, reviewed())


def rust(work):
    release, host = (re.search(rf"(?m)^{key}: (.+)$", output("rustc", "-vV"))[1] for key in ("release", "host"))
    sysroot = Path(output("rustc", "--print", "sysroot").strip())
    library = sysroot / "lib/rustlib/src/rust/library"
    if not library.is_dir():
        raise SystemExit("缺少标准库源码，先运行 rustup component add rust-src")

    def sources(*names):
        return (path for name in names for path in files(library / name))

    std = {"library/core/src/unicode": read(sysroot / "share/doc/rust/licenses/Unicode-3.0.txt")}
    for name in ("COPYRIGHT", "LICENSE-APACHE", "LICENSE-MIT"):
        fetch.download(f"https://raw.githubusercontent.com/rust-lang/rust/{release}/{name}", work / name)
        std[name] = read(work / name)
    parts = sources("alloc", "core", "panic_abort", "panic_unwind", "std", "std_detect", "unwind")
    found = {f"std {release}": collect(std, parts, "(MIT OR Apache-2.0) AND Unicode-3.0")}
    # 标准库源码树里自带声明的部分。
    for path, license in {
        "backtrace": "MIT OR Apache-2.0",
        "compiler-builtins": "MIT AND Apache-2.0 WITH LLVM-exception",
        "portable-simd/crates/core_simd": "MIT OR Apache-2.0",
        "stdarch/crates/core_arch": "MIT OR Apache-2.0",
    }.items():
        found[f"{Path(path).name} {release}"] = collect(documents(library / path), sources(path), license)
    # 产物的文件名一律用下划线，标准库自己的部分是源码树里的目录。
    external = {re.sub(r"^lib|-[0-9a-f]+$", "", path.stem)
                for path in (sysroot / "lib/rustlib" / host / "lib").glob("*.rlib")}
    external -= UNLINKED | {path.name.replace("-", "_") for path in library.iterdir()}
    for directory in (library / "vendor").iterdir():
        manifest = read(directory / "Cargo.toml")
        name, version, license = (re.search(rf'(?m)^{key} = "(.+)"$', manifest)[1]
                                  for key in ("name", "version", "license"))
        if name.replace("-", "_") in external:
            external.remove(name.replace("-", "_"))
            found[f"{name} {version}"] = collect(documents(directory), files(directory), license)
    if external:
        raise SystemExit(f"标准库源码里没有找到 {sorted(external)}")
    save("rust.txt", "静态链接进每个 Rust 程序的标准库。由 update.py 生成。", f"Rust 标准库 {release}", found)


def beside(directory, root):
    """目录自身及其上级目录里的声明文件，到模块根目录为止。模块里没有用到的部分另有许可证时不取。"""
    found = {}
    for folder in (directory, *directory.parents):
        for path in sorted(folder.iterdir()):
            if path.is_file() and path.suffix not in COMMENTS and NOTICE.search(path.name):
                found[path.relative_to(root).as_posix()] = read(path)
        if folder == root:
            return found


def cloudflared(work):
    lock, texts, compiled = fetch.LOCK, {}, {}
    with fetch.cloudflared_source(Path(os.environ.get("WATARU_RUNTIME_CACHE") or work).resolve()) as go:
        for system, arch in PLATFORMS:
            packages = go(system, arch, "list", "-deps", "-json=Dir,GoFiles,HFiles,ImportPath,Module,SFiles",
                          "./cmd/cloudflared")
            for package in json.loads("[" + packages.replace("\n}\n{", "\n},\n{") + "]"):
                directory, module = Path(package["Dir"]), package.get("Module")
                if not module:
                    component = f"Go {lock['go']['version'][2:]}"
                    if package["ImportPath"] == "runtime":
                        goroot = directory.parents[1]
                        texts[component] = {name: read(goroot / name) for name in ("LICENSE", "PATENTS")}
                else:
                    source = module.get("Replace", module)
                    component = (f"cloudflared {lock['cloudflared']['version']}" if module.get("Main")
                                 else f"{source['Path']} {source['Version']}")
                    texts.setdefault(component, {}).update(beside(directory, Path(module["Dir"])))
                compiled.setdefault(component, set()).update(
                    directory / name for kind in ("GoFiles", "HFiles", "SFiles") for name in package.get(kind, ()))
        found = {component: collect(texts[component], sorted(paths)) for component, paths in compiled.items()}
    save("cloudflared.txt", "cloudflared 和它在各平台实际链接的 Go 模块。由 update.py 生成，许可证按原文识别。",
         "cloudflared", found)


if __name__ == "__main__":
    update = {"rust": rust, "cloudflared": cloudflared}.get("".join(sys.argv[1:]))
    if not update:
        raise SystemExit(__doc__)
    with TemporaryDirectory() as directory:
        update(Path(directory))
