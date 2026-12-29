"""生成和核对随包的第三方许可证声明。只用标准库，不联网。

声明和本目录登记的原文使用同一种格式：方括号标题下每行是“组件 | 许可证”，
随后是原文，每段之前用“>>> 组件 | 文件”列出它适用的组件。
"""

from functools import lru_cache
import hashlib
import json
from pathlib import Path
import platform
import re
import subprocess
import sys

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(HERE))
from originals import DATA_LICENSES, LICENSES, collect, covered, documents, files, identify, restrictions


NAME = "THIRD-PARTY-LICENSES.txt"
# 包内程序 → 构建它的 Cargo 工作区和包名。cloudflared 的成分从程序自带的模块清单读取。
PROGRAMS = {
    "linux": {
        "bin/wataru": ("hosts", "wataru-app"),
        "bin/uu-host": ("transports/uu", "uu-host"),
        "lib/wataru-identity": ("packaging/linux/identity", "wataru-identity"),
        "bin/cloudflared": None,
    },
    "darwin": {
        "Helpers/wataru-core": ("hosts", "wataru-app"),
        "Helpers/uu-client": ("transports/uu", "uu-client"),
        "Helpers/cloudflared": None,
    },
}
LOCKS = ("hosts/Cargo.lock", "transports/uu/Cargo.lock", "packaging/linux/identity/Cargo.lock")
# 决定声明内容的文件。声明记录它们的摘要，任何一份变化后都要重新生成。
INPUTS = (
    *LOCKS, "core/Cargo.toml", "core/crates/*/Cargo.toml", "hosts/Cargo.toml", "hosts/*/Cargo.toml",
    "networking/*/Cargo.toml", "packaging/linux/*/Cargo.toml", "transports/uu/Cargo.toml",
    "transports/uu/crates/*/Cargo.toml", "packaging/runtime/lock.json", "VERSION", "core/resources/rules/database.json",
    "packaging/licenses/*.py", "packaging/licenses/*.txt",
)
# 内核是另一个工作区，对成品来说是路径依赖，但同样是自己的代码。
CORE = ROOT / "core/crates"
CRATE = re.compile(rb"/registry/src/[^/]+/([\w-]+?)-(\d+\.\d+\.[^/]+)/")
# Go 程序里 debug/buildinfo 的头部，以及模块清单前后的固定标记。
GO_HEADER = b"\xff Go buildinf:"
GO_MODULES = [bytes.fromhex(mark) for mark in ("3077af0c9274080241e1c107e6d618e6", "f932433186182072008242104116d8f2")]


def output(*command):
    return subprocess.check_output(command, cwd=ROOT, text=True)


def digest(*contents):
    total = hashlib.sha256()
    for content in contents:
        total.update(hashlib.sha256(content).digest())
    return total.hexdigest()


def inputs():
    paths = sorted(path for pattern in INPUTS for path in ROOT.glob(pattern))
    return digest(*(part for path in paths for part in (str(path.relative_to(ROOT)).encode(), path.read_bytes())))


def listed(content):
    """标题下列出的组件和许可证。"""
    sections = {}
    for line in content.partition("\n>>> ")[0].splitlines():
        if line.startswith("["):
            components = sections[line[1:-1]] = {}
        elif sections and line:
            component, components[component] = line.split(" | ")
    return sections


def registered(name):
    """本目录登记的一份声明：标题、各组件的许可证、原文。"""
    content = (HERE / name).read_text(encoding="utf-8")
    (title, components), = listed(content).items()
    texts, owners = {}, []
    for block in re.split(r"(?m)^>>> ", content)[1:]:
        owner, _, text = block.partition("\n")
        owners.append(owner.split(" | "))
        if text.strip():
            for component, file in owners:
                texts.setdefault(component, {})[file] = text.strip("\n")
            owners = []
    return title, components, texts


def render(sections, texts):
    """内容相同的原文只写一次，不计空白差异；制表符展开，行尾空白去掉。"""
    lines = []
    for title, components in sections.items():
        lines += [f"[{title}]", *(f"{name} | {components[name]}" for name in sorted(components, key=str.lower)), ""]
    shared = {}
    for component in sorted(texts, key=str.lower):
        for file, text in texts[component].items():
            shared.setdefault(" ".join(text.split()), (text, []))[1].append(f">>> {component} | {file}")
    for text, owners in shared.values():
        # 原文里恰好以标记开头的行缩进一格，以免被当成下一段。
        text = re.sub(r"(?m)^(?=>>> )", " ", text.strip("\n"))
        lines += [*owners, "", *(line.expandtabs().rstrip() for line in text.split("\n")), ""]
    return "\n".join(lines)


def reviewed():
    """人工核对过的组件：确认的许可证和补充的原文。"""
    _, licenses, texts = registered("reviewed.txt")
    return {component: (license, texts.get(component, {})) for component, license in licenses.items()}


def settle(component, license, texts, confirmed):
    """并入人工登记，确认每一项许可证都有原文，并且都核对过。"""
    name = component.rsplit(" ", 1)[0]
    if component not in confirmed and any(name == other.rsplit(" ", 1)[0] for other in confirmed):
        raise SystemExit(f"reviewed.txt 登记的是 {name} 的其他版本，核对 {component} 后更新")
    license, supplied = confirmed.get(component, (license, {}))
    texts = {**texts, **supplied}
    if not license:
        raise SystemExit(f"{component}: 没有许可证信息，处理方法见 docs/runtime.md")
    if not covered(license, identify(texts.values()) & LICENSES.keys()):
        raise SystemExit(f"{component}: 缺少 {license} 的原文，或只能选用尚未登记的许可证，处理方法见 docs/runtime.md")
    terms = restrictions(texts.values())
    if terms and component not in confirmed:
        raise SystemExit(f"{component}: 原文提到 {', '.join(sorted(terms))}，人工核对后登记到 reviewed.txt")
    return license, texts


@lru_cache(maxsize=None)
def crate(directory, license):
    return collect(documents(directory), files(directory), license)


def linked(workspace, package, target):
    """实际链接进程序的第三方 crate：许可证和原文。不含过程宏，也不含只用于构建或测试的依赖。"""
    options = ("--locked", "--offline", "--manifest-path", f"{workspace}/Cargo.toml")
    tree = output("cargo", "tree", *options, "--package", package, "--target", target,
                  "--edges", "normal,no-proc-macro", "--prefix", "none", "--format", "{p}")
    used = {tuple(line.split()[:2]) for line in tree.splitlines()}
    metadata = json.loads(output("cargo", "metadata", *options, "--format-version", "1", "--filter-platform", target))
    own = {item["id"] for item in metadata["packages"] if CORE in Path(item["manifest_path"]).parents}
    own.update(metadata["workspace_members"])
    return {
        f"{item['name']} {item['version']}": crate(Path(item["manifest_path"]).parent, item["license"])
        for item in metadata["packages"]
        if (item["name"], f"v{item['version']}") in used and item["id"] not in own
    }


def contents(program):
    """从程序里读得出的第三方成分。Go 程序自带完整清单；Rust 程序只读得出留有源码路径的 crate，用来发现遗漏。"""
    data = program.read_bytes()
    found = {f"{name.decode()} {version.decode()}" for name, version in CRATE.findall(data)}
    if GO_HEADER not in data:
        return found
    # 头部占 32 字节，之后是 Go 版本的长度和内容，再是模块清单。
    size, information = data.split(GO_HEADER)[1][32 - len(GO_HEADER):].split(b"go", 1)
    found.add("Go " + information[:size[0] - len("go")].decode())
    begin, end = GO_MODULES
    modules = []
    for line in information.split(begin)[1].split(end)[0].decode().splitlines():
        kind, *fields = line.split("\t")
        if kind == "=>":
            modules.pop()  # 模块被替换，取实际使用的一方。
        if kind == "mod":
            # 两个平台在这里都没有写发行版本，以锁定清单为准。
            lock = json.loads((ROOT / "packaging/runtime/lock.json").read_text())
            fields = ["cloudflared", lock["cloudflared"]["version"]]
        if kind in ("mod", "dep", "=>"):
            modules.append(" ".join(fields[:2]))
    return found | set(modules)


def document(package):
    return package / ("Resources" if sys.platform == "darwin" else "") / NAME


def header(target, source_digest, body):
    rules = json.loads((ROOT / "core/resources/rules/database.json").read_text())
    return f"""\
Wataru {(ROOT / "VERSION").read_text().strip()} 第三方许可证声明（{target}）

方括号里是包内的程序，或者它们共用的部分，下面每行是一个组件和它的许可证。
写作 A OR B 的可以任选其一。之后是各组件发布的许可证、版权和声明原文，
每段原文前的“>>>”行列出它适用的组件和来源文件。

Rust 组件的源码在 https://crates.io/crates/名称/版本 ，
Go 模块的源码在 https://pkg.go.dev/名称@版本 。
规则库编入内核，取自 https://github.com/{rules["repository"]}/releases/tag/{rules["version"]} 。
Wataru 自己的代码不在此列，同目录的 uu-*-LICENSE 是 UU 组件的许可证。

依赖和登记内容 sha256:{source_digest}
以下内容 sha256:{digest(body.encode())}"""


def check(package):
    """核对包内声明：由当前的依赖和登记内容生成，没有改动过，并覆盖从包内程序读出的全部成分。"""
    path = document(package)
    if not path.is_file():
        raise SystemExit(f"缺少第三方许可证声明: {path}")
    introduction, _, rest = path.read_bytes().decode().partition("\n\n[")
    body = "[" + rest
    source_digest = inputs()
    if source_digest not in introduction:
        raise SystemExit("第三方许可证声明与当前的版本、依赖或登记内容不符，需要重新构建")
    # 验包机没有 Rust 工具链，按本机架构还原构建目标。
    cpu = "aarch64" if platform.machine() == "arm64" else platform.machine()
    target = f"{cpu}-apple-darwin" if sys.platform == "darwin" else f"{cpu}-unknown-linux-gnu"
    if introduction != header(target, source_digest, body):
        raise SystemExit("第三方许可证声明不完整，或者生成后被改动过")
    sections, programs = listed(body), PROGRAMS[sys.platform]
    for name in programs:
        if not (package / name).is_file():
            raise SystemExit(f"包内缺少 {name}")
    for file in sorted(package.rglob("*")):
        if file.is_symlink() or not file.is_file():
            continue
        name = file.relative_to(package).as_posix()
        found, declared = contents(file), set(sections.get(name, {}))
        if name in programs and not found:
            raise SystemExit(f"{name}: 读不出任何第三方组件，无法核对")
        wrong = found ^ declared if name in programs and not programs[name] else found - declared
        if wrong:
            raise SystemExit(f"{name}: 声明与程序的实际成分不符 {sorted(wrong)}")


def write(package):
    compiler = dict(re.findall(r"(?m)^(host|release): (.+)$", output("rustc", "-vV")))
    confirmed = reviewed()
    standard, library, library_texts = registered("rust.txt")
    _, modules, module_texts = registered("cloudflared.txt")
    if standard != f"Rust 标准库 {compiler['release']}":
        raise SystemExit(f"rust.txt 登记的是“{standard}”，当前工具链是 {compiler['release']}，升级 Rust 后要一并更新")
    locks = "".join((ROOT / name).read_text() for name in LOCKS)
    for component in confirmed.keys() - library.keys() - modules.keys():
        if 'name = "{}"\nversion = "{}"\n'.format(*component.split()) not in locks:
            raise SystemExit(f"reviewed.txt 登记的 {component} 已不再使用，核对现用版本后更新或删除")

    used = {}
    for program, source in PROGRAMS[sys.platform].items():
        if source:
            used[program] = linked(*source, compiler["host"])
            continue
        used[program] = {}
        for component in contents(package / program):
            if component not in modules:
                raise SystemExit(f"cloudflared.txt 没有登记 {component}，升级 cloudflared 后要一并更新")
            used[program][component] = modules[component], module_texts[component]
    used[standard] = {component: (license, library_texts[component]) for component, license in library.items()}

    sections, texts = {}, {}
    for title, components in used.items():
        sections[title] = {}
        for component, (license, found) in components.items():
            sections[title][component], texts[component] = settle(component, license, found, confirmed)
    title, sections[title], data_texts = registered("rules.txt")
    for component, license in sections[title].items():
        texts[component] = data_texts[component]
        if not covered(license, identify(texts[component].values()) & DATA_LICENSES.keys()):
            raise SystemExit(f"rules.txt: {component} 缺少 {license} 的原文")

    body = render(sections, texts)
    path = document(package)
    introduction = header(compiler["host"], inputs(), body)
    path.write_text(f"{introduction}\n\n{body}", encoding="utf-8")
    path.chmod(0o644)
    check(package)
    print(f"{path.name}: {len(texts)} 个组件，{path.stat().st_size} 字节")


if __name__ == "__main__":
    write(Path(sys.argv[1]).resolve())
