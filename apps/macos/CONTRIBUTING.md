# 构建和验证 macOS 应用

从仓库根执行构建和验收命令。构建机需要 macOS 14 或更高版本、Swift 6 / SwiftPM 和 macOS SDK、Rust 1.100.1（含 Cargo）、Python 3.9+、curl 和系统命令行工具。应用内置内核、UU 组件和 cloudflared，运行时不需要开发工具、语言运行时或项目目录。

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

构建使用[内核](../../core/Cargo.lock)和 [UU](../../transports/uu/Cargo.lock) 各自的 Cargo.lock，以及 [cloudflared 锁定清单](../../packaging/runtime/lock.json)。首次在线构建会获取依赖；可将 `WATARU_RUNTIME_CACHE` 指向专用缓存目录。为兼容 macOS 14，Darwin 的 cloudflared 按[构建来源说明](../../docs/runtime.md)由官方源码构建，不修改最低系统版本。准备好当前架构的缓存和 Cargo 依赖后，使用 `WATARU_RUNTIME_OFFLINE=1 CARGO_NET_OFFLINE=true bin/build-macos --loopback` 离线组装。锁定产物缺失或校验失败会中止。

程序、扩展和五个辅助程序采用独立签名标识，都启用[强化运行时](https://developer.apple.com/documentation/security/hardened-runtime)且不申请例外权限。`wataru-core`、`uu-client`、`cloudflared`、`LocalTunOwner` 的标识是应用标识加文件名，例如 `local.wataru.app.wataru-core`；特权服务 `LocalTunService` 的后缀是 `localtun`。[组装脚本](../../bin/build-macos)决定包内容，内核由[单独的脚本](../../packaging/macos/build-core.sh)构建。编译和嵌入不激活扩展。可写配置留在应用包外，升级前先停止后台。

## 图标

控制台和应用图标共用 [AppIcon.png](Sources/Wataru/Resources/AppIcon.png)（1024 × 1024 RGBA），打包时生成多尺寸 ICNS。菜单栏使用[单色轮廓](Artwork/Wataru.svg)，更新时将透明背景的 18 和 36 像素版本分别导出为 `WataruTemplate.png` 和 `WataruTemplate@2x.png`，由系统按外观着色。

## 验证边界

按[线路验收场景](../../docs/product-acceptance.md#c--三种线路类型)分别验证 UU 远程、Cloudflare、通用 TCP 直连及复用已有映射。锁定通用 TCP 后不应触发 UU、Access 或受管转发组件；停用入口后独立转发器仍应可用。映射成功不代表内置组件可用。

仅在获准运行原生测试的机器上执行：

```bash
# 原生测试离线构建内核和测试对端，依赖须先按锁文件取得。
cargo fetch --locked --target "$(rustc -vV | sed -n 's/^host: //p')" --manifest-path core/Cargo.toml
bin/test-macos
bin/build-macos --loopback --dmg
bash tests/packaging/macos.sh "apps/macos/.build/Wataru Loopback.app"

# 含正式 UU 服务描述的本地临时签名版；不使用任何真实账号。
bin/build-macos --dmg
bin/test-macos --with-local-tun --filter LocalTunRuntimeTests
bash tests/packaging/macos.sh --service apps/macos/.build/Wataru.app
```

[原生测试](../../bin/test-macos) 使用临时源码副本、独立用户目录、公开测试证书和隔离的 SwiftPM 缓存，可追加 `--filter`。脚本从当前源码构建内核和[测试对端](../../tests/lab/)；这份内核在链路检查中信任公开测试 CA，不能放进应用。为避免多个窗口同时争用同一个 NSApp，脚本让 [Swift Testing 串行调度用例](https://developer.apple.com/documentation/testing/parallelization)，不改变用例内部并发。默认 SDK 没有可用的 Swift 宏插件时，可用 `SDKROOT` 指向已安装的配套 SDK。

[构建检查](../../packaging/macos/verify.py) 核对主程序、扩展和五个辅助程序的架构、最低系统版本、动态库依赖和签名标识，不接受强化运行时例外；对照扩展二进制和声明的三个 Provider 类名，检查 UU 应用类型和内核版本，拒绝信任公开测试 CA 的内核构建，实际执行 cloudflared 命令帮助，并让内核经控制接口预检随包组件。

[包级检查](../../tests/packaging/macos.sh) 将应用单独复制到临时目录，用包内内核从无项目依赖的目录启动控制台适配器、监管者、入口及回环出口，验证规则库加载、扩展回环桥的[本代证书和独立令牌认证](../../docs/control.md#系统扩展)、HTTP、固定 TCP、错误凭据不能绕过出口、关闭控制管道后重新接管和停止清理。[单独编译的 Swift 进程](../../tests/packaging/PacketPeer.swift)也必须用扩展的实际通道连接包内后台并取得探测结果，不能只在 SwiftPM 测试宿主中检查。两种构建都只向真实线路组件查询版本或帮助，使用合成 Access 助手检查环境隔离。检查不操作真实系统代理、路由、登录项或扩展，不证明 GUI 交互、系统接管、真实跨网或干净机器安装已经通过。

普通包完成后，`--with-local-tun` 改用这个包里的内核运行本地 TUN 用例，虚拟接口与进程归属使用合成替身。包测用包内程序核对规则解析、映射和[离线推荐](../../tests/packaging/local-tun.py)，另跑[签名链验证](../../tests/packaging/local-tun-proof.py)、[独立 XPC 检查](../../tests/packaging/local-tun-ipc.sh)与[真实协议栈](../../networking/local-tun/tests/utun.py)；普通包还运行[持续传输](../../networking/local-tun/tests/streams.py)。禁止在日常开发机测试真实特权安装和系统接管；[独立设备清单](../../docs/live-e2e.md#本地-tun-系统服务)列出需要另行授权的操作。

## 交付

[分发与公证](docs/operations.md#developer-id-分发)与本地临时签名分开授权。整机验收和版本切换见[整体运维](../../docs/operations.md)。[跨包检查](../../docs/native-pair-e2e.md)单独检查不具备系统扩展权限的独立通道进程。
