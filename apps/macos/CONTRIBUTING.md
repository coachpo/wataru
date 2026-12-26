# 构建和验证 macOS 应用

从仓库根执行构建和验收命令。构建机需要 macOS 14 或更高版本、Swift 6 / SwiftPM 和 macOS SDK、Rust 1.100.1（含 Cargo）、Python 3.9+、curl 和系统命令行工具。应用内置 [Node.js 26.15.1 LTS](https://nodejs.org/en/blog/release/v26.15.1)、UU 组件和 cloudflared，运行时不需要开发工具、外部 Node.js 或项目目录。

只构建和验证本机原生目标。Apple Silicon 本机只生成 arm64，Intel x64 交给[原生 Intel CI](../../.github/workflows/macos.yml)。脚本按 [Apple 的进程转译检测](https://developer.apple.com/documentation/apple-silicon/about-the-rosetta-translation-environment) 拒绝 Rosetta，不提供跨架构选项。可用 `python3 -IB packaging/macos/verify.py --native-arch` 确认当前环境。

## 开发与回环构建

```bash
bin/build-macos
bin/build-macos --loopback --dmg
```

| 构建 | 应用路径 | 应用标识 | Application Support 下的目录 |
|---|---|---|---|
| 本地开发 | `apps/macos/.build/Wataru.app` | `local.wataru.app` | `Wataru` |
| Loopback | `apps/macos/.build/Wataru Loopback.app` | `local.wataru.loopback` | `Wataru Loopback` |

两者默认使用临时签名。Loopback 的 `uu-client` 仅使用合成回环应用，不能登录真实 UU；这不是对其他程序的网络隔离。不要给测试应用导入真实配置或账号。可选的 `--dmg` 生成带 `-local-` 或 `-Loopback-` 标记的本地测试镜像；已有同名镜像时先移走旧文件。临时签名包包含扩展以便检查，但不能据此启用系统扩展或分发。

构建使用 [Cargo.lock](../../transports/uu/Cargo.lock) 和[运行时锁定清单](../../packaging/runtime/lock.json)。首次在线构建会获取依赖；可将 `WATARU_RUNTIME_CACHE` 指向专用缓存目录。为兼容 macOS 14，Darwin 的 cloudflared 按[运行时构建说明](../../docs/runtime.md)由官方源码构建，不修改最低系统版本。准备好当前架构的缓存和 Cargo 依赖后，使用 `WATARU_RUNTIME_OFFLINE=1 CARGO_NET_OFFLINE=true bin/build-macos --loopback` 离线组装。锁定产物缺失或校验失败会中止。

程序、扩展和七个辅助程序采用独立签名标识；[组装脚本](../../bin/build-macos)与[资源清单](../../packaging/macos/stage.py)决定包内容。编译和嵌入不激活扩展。可写配置留在应用包外，升级前先停止后台。只有 arm64 的内置 Node 使用 [JIT 例外](https://developer.apple.com/documentation/bundleresources/entitlements/com.apple.security.cs.allow-jit)。

原生 Intel 构建的 Node 用 [`--jitless`](https://github.com/nodejs/node/blob/v26.15.1/doc/api/cli.md#--jitless) 解释执行，不申请 JIT 或未签名可执行内存例外。该选项可能降低脚本性能；规则更新使用 [Node HTTPS](../../networking/policy/source.js)，不依赖 WebAssembly。桌面控制桥固定提供选项，不使用终端传入的 `NODE_OPTIONS`；独立 Node 守卫使用自身启动参数，不把选项传给外层组件。

## 图标

控制台和应用图标共用 [AppIcon.png](Sources/Wataru/Resources/AppIcon.png)（1024 × 1024 RGBA），打包时生成多尺寸 ICNS。菜单栏使用[单色轮廓](Artwork/Wataru.svg)，更新时将透明背景的 18 和 36 像素版本分别导出为 `WataruTemplate.png` 和 `WataruTemplate@2x.png`，由系统按外观着色。

## 验证边界

按[线路验收场景](../../docs/product-acceptance.md#c--三种线路类型)分别验证 UU 远程、Cloudflare、通用 TCP 直连及复用已有映射。锁定通用 TCP 后不应触发 UU、Access 或受管转发组件；停用入口后独立转发器仍应可用。映射成功不代表内置组件可用。

仅在获准运行原生测试的机器上执行：

```bash
# Swift 原生回环测试要求 PATH 首选本机架构、版本与运行时锁定清单一致的 Node。
bin/test-macos
bin/build-macos --loopback --dmg
bash tests/packaging/macos.sh "apps/macos/.build/Wataru Loopback.app"

# 含正式 UU 服务描述的本地临时签名版；不使用任何真实账号。
bin/build-macos --dmg
bin/test-macos --with-local-tun --filter LocalTunRuntimeTests
bash tests/packaging/macos.sh --service apps/macos/.build/Wataru.app
```

[原生测试](../../bin/test-macos) 使用临时源码副本、独立用户目录、公开测试证书和隔离的 SwiftPM 缓存，可追加 `--filter`。为避免多个窗口同时争用同一个 NSApp，脚本让 [Swift Testing 串行调度用例](https://developer.apple.com/documentation/testing/parallelization)，不改变用例内部并发。默认 SDK 没有可用的 Swift 宏插件时，可用 `SDKROOT` 指向已安装的配套 SDK。

[构建检查](../../packaging/macos/verify.py) 核对主程序、扩展和七个辅助程序的架构、最低系统版本、动态库依赖及签名标识；对照扩展二进制和声明的三个 Provider 类名，检查 UU 应用类型和机器接口，实际执行内置 Node 预加载和 cloudflared 命令帮助。

[包级检查](../../tests/packaging/macos.sh) 将应用单独复制到临时目录，用包内 Node 从无项目依赖的目录启动桌面控制桥、监管者、入口及回环出口，验证规则库加载、扩展回环桥的[本代证书和独立令牌认证](../../docs/control.md#系统扩展)、HTTP、固定 TCP、错误凭据不能绕过出口、关闭控制管道后重新接管和停止清理。[单独编译的 Swift 进程](../../tests/packaging/PacketPeer.swift)也必须用扩展的实际通道连接包内后台并取得探测结果，不能只在 SwiftPM 测试宿主中检查。两种构建都只向真实线路组件查询版本或帮助，使用合成 Access 助手检查环境隔离。检查不操作真实系统代理、路由、登录项或扩展，不证明 GUI 交互、系统接管、真实跨网或干净机器安装已经通过。

普通包完成后，`--with-local-tun` 取本轮隔离副本的普通用户栈、规则解析器和 Node，测试接口与进程归属使用合成替身。包测另跑[签名链验证](../../tests/packaging/local-tun-proof.py)、[独立 XPC 检查](../../tests/packaging/local-tun-ipc.sh)与[真实协议栈](../../networking/local-tun/stack/tests/utun.py)；普通包还运行[持续传输](../../networking/local-tun/stack/tests/streams.py)。禁止在日常开发机测试真实特权安装和系统接管；[独立设备清单](../../docs/live-e2e.md#本地-tun-系统服务)列出需要另行授权的操作。

## 交付

[分发与公证](docs/operations.md#developer-id-分发)与本地临时签名分开授权。整机验收和版本切换见[整体运维](../../docs/operations.md)。[跨包检查](../../docs/native-pair-e2e.md)单独检查不具备系统扩展权限的独立通道进程。
