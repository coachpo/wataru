"""核对同一架构的完整 App；不启动 UI、不注册扩展、不登录。"""

from datetime import datetime, timezone
import json
from pathlib import Path
import plistlib
import re
import subprocess
import sys
import tempfile


ROOT = Path(__file__).resolve().parents[2]
VERSION = (ROOT / "VERSION").read_text().strip()
LOCK = json.loads((ROOT / "packaging/runtime/lock.json").read_text())
PROVIDER_CAPABILITIES = {
    "packet-tunnel-provider-systemextension", "app-proxy-provider-systemextension", "dns-proxy-systemextension"
}


def require(condition, message):
    if not condition:
        raise SystemExit(message)


def native_arch():
    require(sys.platform == "darwin", "请在原生 macOS 环境中构建或验证应用")
    result = subprocess.run(
        [sys.executable, "-IB", ROOT / "packaging/runtime/fetch.py", "--native-arch"],
        text=True, stdout=subprocess.PIPE,
    )
    arch = result.stdout.strip()
    require(result.returncode == 0 and arch in {"arm64", "x86_64"},
            "无法确认本机原生目标；不支持 Rosetta 或交叉构建")
    return arch


def inspect_binary(binary, identifier, arch, team):
    actual = subprocess.check_output(["lipo", "-archs", binary], text=True).strip()
    require(actual == arch, f"{binary}: 只允许本机原生架构 {arch}，实际 {actual}")
    details = subprocess.check_output(
        ["codesign", "-dvv", binary], text=True, stderr=subprocess.STDOUT
    ).splitlines()
    require(f"Identifier={identifier}" in details, f"{binary}: 签名标识不符")
    if team != "LOCALBUILD":
        require(f"TeamIdentifier={team}" in details
                and any(line.startswith("Authority=Developer ID Application:") for line in details),
                f"{binary}: 非指定团队的 Developer ID Application 签名")
    links = subprocess.check_output(["otool", "-L", binary], text=True).splitlines()[1:]
    for link in links:
        require(link.strip().startswith(("/System/Library/", "/usr/lib/")),
                f"{binary}: 依赖未随包安装的动态库 {link.strip()}")
    commands = subprocess.check_output(["otool", "-l", binary], text=True)
    # 不能把组件的最低系统要求悄悄提高到应用所承诺的 14.0 以上。
    version = re.search(r"\bminos\s+([\d.]+)|LC_VERSION_MIN_MACOSX\s+cmdsize\s+\d+\s+version\s+([\d.]+)", commands)
    require(version, f"{binary}: 缺少最低系统版本")
    minimum = version[1] or version[2]
    require(tuple(map(int, minimum.split("."))) <= (14, 0, 0), f"{binary}: 至少需要 macOS {minimum}")
    print(f"{identifier} ({arch}, macOS {minimum}+)")


def check_profile(profile, signed, leaf, identifier, team, *, app):
    """对照已签名产物与两份独立的 Developer ID 描述文件，不代替系统激活时的 DER 验证。"""
    expiry = profile.get("ExpirationDate")
    # plist 日期为 UTC；Python 3.9 的 plistlib 不附带 tzinfo。
    if isinstance(expiry, datetime) and expiry.tzinfo is None:
        expiry = expiry.replace(tzinfo=timezone.utc)
    require(isinstance(expiry, datetime) and expiry > datetime.now(timezone.utc),
            f"{identifier}: 描述文件缺少有效期或已过期")
    require(profile.get("ProvisionsAllDevices") is True,
            f"{identifier}: 需要适用所有设备的 Developer ID 描述文件")
    require(leaf and leaf in profile.get("DeveloperCertificates", []),
            f"{identifier}: 签名叶证书不在描述文件的 DeveloperCertificates 中")
    allowed = profile.get("Entitlements", {})
    app_id = "com.apple.application-identifier"
    require(team in profile.get("TeamIdentifier", [])
            and signed.get("com.apple.developer.team-identifier") == team
            and signed.get(app_id) == allowed.get(app_id) == f"{team}.{identifier}",
            f"{identifier}: 团队或应用标识与描述文件不一致")
    capability = "com.apple.developer.networking.networkextension"
    require(PROVIDER_CAPABILITIES <= set(signed.get(capability, [])) <= set(allowed.get(capability, [])),
            f"{identifier}: 三类网络扩展的签名能力缺失或未经描述文件授权")
    if app:
        install = "com.apple.developer.system-extension.install"
        require(signed.get(install) is True and allowed.get(install) is True,
                f"{identifier}: App 缺少安装系统扩展的权限")


def inspect_bundle(bundle, identifier, executable, arch, team):
    resources = bundle / "Contents"
    info = plistlib.loads((resources / "Info.plist").read_bytes())
    require(info["CFBundleIdentifier"] == identifier and info["CFBundleExecutable"] == executable
            and info["CFBundleVersion"] == info["CFBundleShortVersionString"] == VERSION,
            f"{bundle}: 标识、入口或版本不符")
    inspect_binary(resources / "MacOS" / executable, identifier, arch, team)
    if team != "LOCALBUILD":
        profile = plistlib.loads(subprocess.check_output(
            ["security", "cms", "-D", "-i", resources / "embedded.provisionprofile"]
        ))
        # codesign 为证书链编号；0 才是当前代码实际使用的签名叶证书。
        with tempfile.TemporaryDirectory() as work:
            signed = plistlib.loads(subprocess.check_output([
                "codesign", "-d", "--entitlements", "-", "--xml", f"--extract-certificates={work}/cert", bundle
            ]))
            leaf = (Path(work) / "cert0").read_bytes()
        check_profile(profile, signed, leaf, identifier, team, app=bundle.suffix == ".app")
    return info


def inspect_helpers(contents, identifier, arch, team, application):
    helpers = contents / "Helpers"
    for helper in ("node", "cloudflared", "uu-client", "local-tun-stack", "rule-import", "LocalTunOwner"):
        inspect_binary(helpers / helper, f"{identifier}.{helper}", arch, team)
    inspect_binary(helpers / "LocalTunService", f"{identifier}.localtun", arch, team)
    claims = subprocess.check_output(["codesign", "-d", "--entitlements", "-", "--xml", helpers / "node"])
    expected = {"com.apple.security.cs.allow-jit": True} if arch == "arm64" else {}
    require((plistlib.loads(claims) if claims else {}) == expected, "Node 可执行内存权限与架构不符")
    with tempfile.TemporaryDirectory() as work:
        def run(*args):
            options = {"NODE_OPTIONS": "--jitless"} if arch == "x86_64" and args[0] == helpers / "node" else {}
            return subprocess.check_output(
                args, text=True, cwd=work, timeout=20,
                env={**options, "PATH": "/usr/bin:/bin", "HOME": work, "TMPDIR": work,
                     "XDG_STATE_HOME": work, "TUNNEL_STATE_DIR": work, "TUNNEL_ENV": f"{work}/unused"}
            ).strip()

        core = contents / "Resources/core"
        local = contents / "Resources/networking/local-tun"
        for module in ("policy", "subscriptions", "subscription-fetch", "recommended"):
            require((local / (module + ".js")).is_file(), f"缺少本地 TUN 组件 {module}")
        require((contents / "Resources/rules/database.json").is_file(), "缺少离线规则库")
        node = run(helpers / "node", "--version")
        require(node == LOCK["node"]["version"], f"Node.js 版本不符: {node}")
        # 复用运行时的组件握手，不通过解析 JS 常量猜测控制接口版本。
        run(helpers / "node", "--require", core / "desktop.js", "--require", core / "client.js",
            "--require", core / "src/control/preflight.js", "-e",
            "const [, modulePath, helper, stateDir] = process.argv; "
            "require(modulePath).checkHelper({ helper, stateDir })",
            core / "src/control/uu.js", helpers / "uu-client", work)
        cf = run(helpers / "cloudflared", "--version")
        require(cf.split()[:3] == ["cloudflared", "version", LOCK["cloudflared"]["version"]],
                f"cloudflared 版本不符: {cf}")
        run(helpers / "cloudflared", "access", "tcp", "--help")
        uu = json.loads(run(helpers / "uu-client", "--state-dir", work, "version", "--json"))["data"]
        require(uu["application"] == application and uu["name"] == "uu-client", "uu-client 与应用不配套")
        mode = "--jitless" if arch == "x86_64" else "JIT"
        print(f"Node.js {node} ({mode}) · {cf} · uu-client {uu['version']} ({application})")


def main(path, application, team):
    arch = native_arch()
    bundle = Path(path).resolve()
    contents = bundle / "Contents"
    identifier = "local.wataru.loopback" if application == "loopback" else "local.wataru.app"
    extension = contents / f"Library/SystemExtensions/{identifier}.network.systemextension"
    app = inspect_bundle(bundle, identifier, "Wataru", arch, team)
    require(app["WataruDataDirectory"] == bundle.stem
            and app["WataruNetworkProvisioned"] == (team != "LOCALBUILD"), "应用数据目录或扩展构建类型不符")
    resources = contents / "Resources"
    artwork = resources / "Wataru_Wataru.bundle"
    require((resources / app["CFBundleIconFile"]).is_file()
            and all((artwork / name).is_file() for name in
                    ("AppIcon.png", "WataruTemplate.png", "WataruTemplate@2x.png")), "应用缺少图标资源")
    plugin = inspect_bundle(extension, identifier + ".network", "WataruNetwork", arch, team)
    network = plugin["NetworkExtension"]
    require(plugin["CFBundlePackageType"] == "SYSX" and plugin.get("NSSystemExtensionUsageDescription"),
            "系统扩展类型或激活说明缺失")
    require(network["NEMachServiceName"] == f"{team}.{identifier}.network.service"
            and set(network["NEProviderClasses"]) == {
                f"com.apple.networkextension.{p}" for p in ("app-proxy", "packet-tunnel", "dns-proxy")
            }, "系统扩展未完整注册三类 Provider")
    # 系统按字符串找类；Swift 能成功链接并不保证 Info.plist 指向实际产物里的类。
    objc = subprocess.check_output(["otool", "-ov", extension / "Contents/MacOS/WataruNetwork"])
    decoded = subprocess.check_output(["xcrun", "swift-demangle"], input=objc).decode()
    names = set(re.findall(r"^\s*name\s+0x\w+\s+(\S+)", decoded, re.M))
    for provider in network["NEProviderClasses"].values():
        require(provider in names, f"扩展未导出 Info.plist 声明的类：{provider}")
    subprocess.run(["codesign", "--verify", "--deep", "--strict", bundle], check=True)
    inspect_helpers(contents, identifier, arch, team, application)


if __name__ == "__main__":
    if sys.argv[1:] == ["--native-arch"]:
        print(native_arch())
    else:
        main(*sys.argv[1:])
