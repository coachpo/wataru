"""核对同一架构的完整 App；不启动 UI、不注册扩展、不登录。"""

from datetime import datetime, timezone
import hashlib
import json
from pathlib import Path
import plistlib
import re
import secrets
import subprocess
import sys
import tempfile
import threading


ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "packaging/licenses"))
import notices

VERSION = (ROOT / "VERSION").read_text().strip()
LOCK = json.loads((ROOT / "packaging/runtime/lock.json").read_text())
CS_RUNTIME = 0x00010000  # XNU kern/cs_blobs.h
# 文件名 → 签名标识的后缀。系统服务的标识写在它自己的安装记录里。
HELPERS = {"wataru-core": "wataru-core", "cloudflared": "cloudflared", "uu-client": "uu-client",
           "LocalTunOwner": "LocalTunOwner", "LocalTunService": "localtun"}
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
    require(result.returncode == 0 and arch == "arm64", "请在 Apple 芯片 Mac 上原生构建或验证应用")
    return arch


def inspect_binary(binary, identifier, arch, team):
    actual = subprocess.check_output(["lipo", "-archs", binary], text=True).strip()
    require(actual == arch, f"{binary}: 只允许本机原生架构 {arch}，实际 {actual}")
    signature = subprocess.check_output(
        ["codesign", "-dvv", binary], text=True, stderr=subprocess.STDOUT
    )
    details = signature.splitlines()
    require(f"Identifier={identifier}" in details, f"{binary}: 签名标识不符")
    flags = re.search(r"^CodeDirectory\b.*\bflags=(0x[0-9a-fA-F]+)\b", signature, re.M)
    require(flags and int(flags[1], 16) & CS_RUNTIME, f"{binary}: 签名未启用强化运行时")
    if team != "LOCALBUILD":
        require(f"TeamIdentifier={team}" in details
                and any(line.startswith("Authority=Developer ID Application:") for line in details),
                f"{binary}: 非指定团队的 Developer ID Application 签名")
    claims = subprocess.check_output(["codesign", "-d", "--entitlements", "-", "--xml", binary])
    exceptions = [name for name in (plistlib.loads(claims) if claims else {}) if name.startswith("com.apple.security.cs.")]
    require(not exceptions, f"{binary}: 不应放宽强化运行时，实际 {exceptions}")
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


def preflight(core, helpers, work):
    """经控制接口预检一条 UU 线路，由内核自己确认随包组件配套，不拨号、不登录。"""
    token = Path(work) / "client.token"
    token.write_text(secrets.token_urlsafe(32))
    identity = {"endpointID": "exit", "serverName": "exit.wataru.test", "tokenFile": str(token)}
    uu = {"helper": str(helpers / "uu-client"), "stateDir": f"{work}/uu",
          "deviceID": "verify", "exitHost": "127.0.0.1", "exitPort": 57723}
    config = {
        **identity, "listenHost": "127.0.0.1", "listenPort": 57724, "selectedRouteID": "uu",
        "routes": [{"id": "uu", "kind": "uu", **identity, "uu": uu}], "routePolicy": "locked",
        "policy": {"mode": "smart", "rules": []}, "capture": {"mode": "manual"},
        "connectTimeoutMs": 15000, "heartbeatTimeoutMs": 90000, "stallTimeoutMs": 300000, "maxConnections": 16,
    }
    request = {"requestID": "verify", "action": "preflight", "config": config}
    with subprocess.Popen([core, "desktop", "--state-dir", f"{work}/state"], text=True, cwd=work,
                          env={"PATH": "/usr/bin:/bin", "HOME": work, "TMPDIR": work},
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE) as adapter:
        limit = threading.Timer(20, adapter.kill)
        limit.start()
        try:
            # 标准输入关闭表示控制台离开，会撤销未完成的请求，收到应答后才能关闭。
            print(json.dumps(request), file=adapter.stdin, flush=True)
            reply = adapter.stdout.readline()
            adapter.stdin.close()
            status = adapter.wait()
        finally:
            limit.cancel()
            if adapter.poll() is None:
                adapter.kill()
    require(status == 0, f"随包组件预检期间适配器异常退出: {status}")
    result = json.loads(reply) if reply else {}
    require(result.get("requestID") == request["requestID"] and result.get("outcome") == "succeeded",
            f"内核未通过随包组件预检: {reply.strip()}")


def check_uu(uu, application):
    require(uu["application"] == application and uu["name"] == "uu-client", "uu-client 与应用不配套")
    require(uu["version"] == VERSION, f"uu-client 版本与 VERSION 不符: {uu['version']}")


def inspect_helpers(contents, identifier, arch, team, application):
    helpers = contents / "Helpers"
    require({helper.name for helper in helpers.iterdir()} == set(HELPERS), "内置组件与清单不符")
    for helper, suffix in sorted(HELPERS.items()):
        inspect_binary(helpers / helper, f"{identifier}.{suffix}", arch, team)
    with tempfile.TemporaryDirectory() as work:
        def run(*args, request=None):
            return subprocess.check_output(
                args, text=True, cwd=work, timeout=20, input=request and json.dumps(request),
                env={"PATH": "/usr/bin:/bin", "HOME": work, "TMPDIR": work, "XDG_STATE_HOME": work}
            ).strip()

        # 集成测试用的构建信任公开的测试 CA，不能进入应用包。
        fixture = (ROOT / "core/test/fixtures/tls-ca.pem").read_text().splitlines()[1].encode()
        require(fixture not in (helpers / "wataru-core").read_bytes(), "内核是测试构建")
        core = run(helpers / "wataru-core", "version")
        require(core == VERSION, f"内核版本不符: {core}")
        rules = json.loads(run(helpers / "wataru-core", "recommended",
                               request={"action": "status", "path": f"{work}/recommended.json"}))
        database = hashlib.sha256((ROOT / "rules/database.json").read_bytes()).hexdigest()
        require(rules["ok"] and rules["bundled"] and rules["digest"] == database, "随包规则库与源码不符")
        cf = run(helpers / "cloudflared", "--version")
        require(cf.split()[:3] == ["cloudflared", "version", LOCK["cloudflared"]["version"]],
                f"cloudflared 版本不符: {cf}")
        run(helpers / "cloudflared", "access", "tcp", "--help")
        uu = json.loads(run(helpers / "uu-client", "--state-dir", work, "version", "--json"))["data"]
        check_uu(uu, application)
        preflight(helpers / "wataru-core", helpers, work)
        print(f"wataru-core {core} · {cf} · uu-client {uu['version']} ({application})")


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
    # SwiftPM 的旧构建引擎把资源直接放在资源包里，Swift 6.4 起默认的引擎放进它的 Contents/Resources。
    artwork = resources / "Wataru_Wataru.bundle"
    images = ("AppIcon.png", "WataruTemplate.png", "WataruTemplate@2x.png")
    require((resources / app["CFBundleIconFile"]).is_file()
            and any(all((artwork / place / name).is_file() for name in images) for place in ("", "Contents/Resources")),
            "应用缺少图标资源")
    notices.check(contents)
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
