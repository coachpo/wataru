# 构建和验证 macOS 应用

在仓库根执行。构建机需要 macOS 14 或更高版本、Swift 6 / SwiftPM 和 macOS SDK、Rust 1.100.1（含 Cargo）、Python 3.9+、curl 和系统命令行工具。应用内置 [Node.js 26.15.1 LTS](https://nodejs.org/en/blog/release/v26.15.1)、UU 组件和 cloudflared，运行时不需要开发工具、外部 Node.js、UU 客户端、cloudflared 或项目目录。

只构建和验证本机原生目标。Apple Silicon 本机只生成 arm64，Intel x64 交给[原生 Intel CI](../.github/workflows/macos.yml)。脚本按 [Apple 的进程转译检测](https://developer.apple.com/documentation/apple-silicon/about-the-rosetta-translation-environment) 拒绝 Rosetta，不提供跨架构选项。可用 `python3 -IB packaging/macos/verify.py --native-arch` 确认当前环境。

## 开发与回环构建

```bash
bin/build-macos
bin/build-macos --loopback --dmg
```

| 构建 | 应用路径 | 应用标识 | Application Support 下的目录 |
|---|---|---|---|
| 本地开发 | `apps/macos/.build/TwinFerry.app` | `local.twinferry.app` | `TwinFerry` |
| Loopback | `apps/macos/.build/TwinFerry Loopback.app` | `local.twinferry.loopback` | `TwinFerry Loopback` |

两者默认使用临时签名。Loopback 的 `uu-client` 仅使用合成回环应用，不能登录真实 UU；这不是对其他程序的网络隔离。不要给测试应用导入真实配置或账号。可选的 `--dmg` 生成带 `-local-` 或 `-Loopback-` 标记的本地测试镜像；已有同名镜像时先移走旧文件。临时签名包包含扩展以便检查，但不能据此启用系统扩展或分发。

构建使用 [Cargo.lock](../transports/uu/Cargo.lock) 和[运行时锁定清单](../packaging/runtime/lock.json)。首次在线构建会获取依赖；可将 `TWINFERRY_RUNTIME_CACHE` 指向专用缓存目录。为兼容 macOS 14，Darwin 的 cloudflared 按[运行时构建说明](../packaging/runtime/README.md)由官方源码构建，不修改最低系统版本。准备好当前架构的缓存和 Cargo 依赖后，使用 `TWINFERRY_RUNTIME_OFFLINE=1 CARGO_NET_OFFLINE=true bin/build-macos --loopback` 离线组装。锁定产物缺失或校验失败会中止。

应用与网络扩展分别由 [SwiftPM](../apps/macos/Package.swift) 的 `TwinFerry`、`TwinFerryNetwork` 生成。签名前生成以下目录：

- `Contents/MacOS/TwinFerry`：原生控制台。
- `Contents/Helpers/{node,uu-client,cloudflared}`：独立可执行程序，签名标识分别为应用标识加 `.node`、`.uu-client`、`.cloudflared`。仅 arm64 的 Node 签名包含 [JIT 例外](https://developer.apple.com/documentation/bundleresources/entitlements/com.apple.security.cs.allow-jit)。
- `Contents/Resources/`：Swift 资源包、图标、`core`、`networking`、线路适配器和规则数据。程序文件与可写配置分离，更新应用前先停止后台。
- `Contents/Library/SystemExtensions/<应用标识>.network.systemextension`：透明代理、DNS Proxy 与 Packet Tunnel 的独立系统扩展。编译和嵌入不会安装或激活扩展。

原生 Intel 构建的 Node 用 [`--jitless`](https://github.com/nodejs/node/blob/v26.15.1/doc/api/cli.md#--jitless) 解释执行，不申请 JIT 或未签名可执行内存例外。该选项可能降低脚本性能；规则更新使用 [Node HTTPS](../networking/policy/source.js)，不依赖 WebAssembly。桌面控制桥固定提供选项，不使用终端传入的 `NODE_OPTIONS`；独立 Node 守卫使用自身启动参数，不把选项传给外层组件。

## 验证边界

仅在获准运行原生测试的机器上执行：

```bash
# Swift 原生回环测试要求 PATH 首选本机架构、版本与运行时锁定清单一致的 Node。
bin/test-macos
bin/build-macos --loopback --dmg
bash tests/packaging/macos.sh "apps/macos/.build/TwinFerry Loopback.app"

# 含正式 UU 服务描述的本地临时签名版；不使用任何真实账号。
bin/build-macos --dmg
bash tests/packaging/macos.sh --service apps/macos/.build/TwinFerry.app
```

[原生测试](../bin/test-macos) 使用临时源码副本、独立用户目录、公开测试证书和隔离的 SwiftPM 缓存，可追加 `--filter`。为避免多个窗口同时争用同一个 NSApp，脚本让 [Swift Testing 串行调度用例](https://developer.apple.com/documentation/testing/parallelization)，不改变用例内部并发。默认 SDK 没有可用的 Swift 宏插件时，可用 `SDKROOT` 指向已安装的配套 SDK。

[构建检查](../packaging/macos/verify.py) 核对主程序、扩展和三个辅助程序的架构、最低系统版本、动态库依赖及签名标识；对照扩展二进制和声明的三个 Provider 类名，检查 UU 应用类型和机器接口，实际执行内置 Node 预加载和 cloudflared 命令帮助。

[包级检查](../tests/packaging/macos.sh) 将应用单独复制到临时目录，用包内 Node 从无项目依赖的目录启动桌面控制桥、监管者、入口及回环出口，验证规则库加载、扩展回环桥的[本代证书和独立令牌认证](control.md#系统扩展)、HTTP、固定 TCP、错误凭据不能绕过出口、关闭控制管道后重新接管和停止清理。[单独编译的 Swift 进程](../tests/packaging/PacketPeer.swift)也必须用扩展的实际通道连接包内后台并取得探测结果，不能只在 SwiftPM 测试宿主中检查。两种构建都只向真实线路组件查询版本或帮助，使用合成 Access 助手检查环境隔离。检查不操作真实系统代理、路由、登录项或扩展，不证明 GUI 交互、系统接管、真实跨网或干净机器安装已经通过。

## Developer ID 分发

直接分发采用 [System Extension](https://developer.apple.com/documentation/technotes/tn3134-network-extension-provider-deployment)。正式签名、提交 Apple 公证、发布和真实激活各自需要授权；本地构建或 CI 不会自动提交公证或发布。

分发检查按 [Apple TN3125](https://developer.apple.com/documentation/technotes/tn3125-inside-code-signing-provisioning-profiles) 分别核对两个描述文件的有效期、设备范围、实际签名叶证书、团队与应用标识，以及签名和描述文件中三类网络扩展能力与 App 的安装权限。它使用可读的 plist 做构建诊断，不替代系统对 DER 描述文件的验证。可在隔离容器内运行 `python3 -IB tests/packaging/macos-profiles.py`，仅用合成描述文件和公开测试证书检查拒绝分支。

1. 在获准的签名环境设置 `TWINFERRY_SIGN_IDENTITY`（Developer ID Application 身份）、`TWINFERRY_TEAM_ID`、`TWINFERRY_APP_PROFILE` 和 `TWINFERRY_NETWORK_PROFILE`（两个独立的 Developer ID 描述文件路径）。两个标识分别是 `local.twinferry.app` 与 `local.twinferry.app.network`。能力与 [App.entitlements](../apps/macos/Extensions/App.entitlements)、[Network.entitlements](../apps/macos/Extensions/Network.entitlements) 一致，`TEAMID` 在组装时替换。App 包含安装系统扩展的能力，两个签名都需要对应的 Network Extension 能力和应用组。
2. 运行 `bin/build-macos --distribution --dmg`。脚本嵌入描述文件，按[从内到外的顺序](https://developer.apple.com/documentation/xcode/creating-distribution-signed-code-for-the-mac)签名并检查包和镜像。不要在签名后修改包内运行时或脚本。镜像名为 `dist/TwinFerry-v<版本>-macos-arm64.dmg` 或 `dist/TwinFerry-v<版本>-macos-x64.dmg`。
3. 仅在明确获准上传对应镜像后，在目标原生架构的机器上执行 `bash packaging/macos/notarize.sh --submit arm64 <钥匙串配置名>` 或原生 Intel 环境对应的 `x64` 命令。脚本使用已有的 [notarytool 钥匙串配置](https://developer.apple.com/documentation/security/customizing-the-notarization-workflow)，等待 Apple 应答；通过后附加票据、检查 Gatekeeper 结果并输出最终 SHA-256。发布清单使用附加票据**之后**的摘要。
4. 在获准的干净机器上验证安装、应用启动、[扩展激活和替换](https://developer.apple.com/documentation/systemextensions/installing-system-extensions-and-drivers)及实际网络路径。应用应先复制到“应用程序”，不要在镜像内启动服务。升级和卸载前先停止接管，检查系统代理、路由与 DNS 已恢复。
