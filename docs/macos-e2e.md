# macOS 应用与镜像验收 · 2026-12-24

调整应用身份、运行时、嵌入内容和签名时，两类包必须分别验收；测试描述不能顶替正式服务描述。 这是工作树或构件记录，未标记为整库提交通过。

**当前范围：TwinFerry 1.0.0，内置 Node.js 26.15.1 LTS，仅本机原生 arm64。** 普通包与 Loopback 的区别是内置的 UU 应用描述与本机身份，不是签名等级。原生 Intel 构建和验证由 [Intel CI 任务](../.github/workflows/macos.yml)负责，本记录不把该工作流的定义当作已执行结果。

| 镜像 | 字节 | UU 应用描述 | 移包测试 |
|---|---:|---|---|
| `TwinFerry-local-v1.0.0-macos-arm64.dmg` | 92,694,201 | service | 2/2 |
| `TwinFerry-Loopback-v1.0.0-macos-arm64.dmg` | 92,693,852 | loopback | 2/2 |

## 原生环境与源码

Darwin 25.6.0，Command Line Tools、Swift 6.3.3、macOS 26.5 SDK、Rust 1.100.1。使用独立源码副本，隔离 HOME、XDG、TUNNEL 状态目录、Cargo 和 SwiftPM 缓存。预先准备已校验的运行时及锁定的 Rust 依赖，最终组装使用 `TWINFERRY_RUNTIME_OFFLINE=1`、`CARGO_NET_OFFLINE=true`。

- `sysctl.proc_translated` 为 `0`，`python3 -IB packaging/macos/verify.py --native-arch` 返回 `arm64`。原生测试的 `--arch`、`--triple`，打包入口的架构选项和 UU 脚本的多余目标参数均以无效占位值检查，在调用编译器前返回 2。未启动转译进程，也未用非本机产物做检查。
- [官方发行摘要](https://nodejs.org/en/blog/release/v26.15.1)与 Darwin arm64 归档的 SHA-256 匹配。解包得到的 Node 报告 `v26.15.1 arm64 Lithium`，最低系统 13.5。
- `python3 -IB tests/packaging/runtime.py darwin arm64` 通过，覆盖离线缓存缺失、内容损坏、目标目录冲突、Mach-O 架构、系统版本和两个二进制的实际版本调用。

```bash
bin/build-macos --dmg
bash tests/packaging/macos.sh --service apps/macos/.build/TwinFerry.app
bin/build-macos --loopback --dmg
bash tests/packaging/macos.sh "apps/macos/.build/TwinFerry Loopback.app"
```

- 上述四条命令退出码均为 0。构建前后逐文件比对本机副本与工作区产品源码、资源、Cargo 清单及锁文件、运行时锁定源和包检查脚本，一致。用 `cmp` 将每个实际应用中的 58 个运行文件（含 JS、`package.json` 和规则库）、10 个 PNG 以及 UU 许可证与源码核对，均一致。包中未检出测试目录、TLS 测试材料、`tunnel.env` 或令牌文件。
- [构建检查](../packaging/macos/verify.py) 验证主程序、扩展和三个助手均为 arm64，标识匹配、无非系统动态库依赖。最低系统版本：主程序、扩展、uu-client 0.1.0 为 14.0，Node.js 26.15.1 为 13.5，cloudflared 2026.12.2 为 13.0。实包的 Node 仅有 `com.apple.security.cs.allow-jit`，未设置 `NODE_OPTIONS`；三种 Provider 的实际类名均与扩展清单匹配。
- 两个 `.app` 的 `codesign --verify --deep --strict`、两个镜像的 `hdiutil verify` 均通过。镜像移交前后使用 `shasum -a 256` 得到相同结果，摘要见[验收索引](product-e2e.md#构件与完整性)。未单独挂载镜像、打开真实图形应用或安装扩展。

## 验证边界

[包级用例](../tests/packaging/macos.cjs) 使用包内 Node 和仅含系统目录的 PATH。确认桌面管道重建后仍接回同一个监管实例；验证真实回环 HTTP、固定 TCP、错误凭据不能绕过出口、停止后移除 PID 文件、扩展回环桥在 TLS 1.3 和本代叶证书核对后拒绝错令牌，正确令牌可完成探测。两个包都由单独编译的 [Swift 进程](../tests/packaging/PacketPeer.swift) 使用扩展实际的 `Channel` 和证书检查再次完成 `probe`。Loopback 到 Linux 成品的双栈 TCP、DNS 和 QUIC 另见[离线跨包验收](native-pair-e2e.md)。Access 使用进程替身检查守卫启动及环境隔离，真实线路程序仅执行版本或帮助查询，没有账号登录和跨网业务。检查对象是从构建目录单独复制的应用，不是从镜像安装后的验收。

五项[合成描述文件检查](../tests/packaging/macos-profiles.py)使用公开证书和合成 plist，不代表使用真实 Developer ID。两个本地应用的 `TwinFerryNetworkProvisioned` 均为 `false`。临时签名不能证明系统扩展可激活、实际系统代理与 DNS 恢复、物理 Intel 兼容性或干净系统安装；后续见[扩展证据](extensions-e2e.md)和[现场清单](live-e2e.md)。

## 包内图标和控制台

应用图标为内置 `image_gen` 生成的原创双渡图形，交付源文件 [AppIcon.png](../apps/macos/Sources/TwinFerry/Resources/AppIcon.png) 是 1024 × 1024 RGBA。打包时从这个源文件生成多尺寸 ICNS。图标生成提示词：

```text
Original TwinFerry macOS app icon. 1024x1024 transparent PNG. Single centered macOS continuous-curvature rounded square, 824px wide with transparent padding outside, deep saturated maritime ultramarine-to-azure subtle gradient with an elegant fine highlight at the top bevel. Bold, unmistakable white folded paper ferry sailing right, a second smaller vivid aqua folded ferry going left below it. Their two sweeping parallel wakes connect the opposite shores as two curved separated strokes. Geometric folded-paper silhouettes, minimal faceted shadows, restrained dimensional Apple-style materials, one compact iconic glyph grouped centrally, balanced, calm, high contrast legible at 16px, straight-on. No typography, letters, badges, scenery, fine detail, extra frames or other icons.
```

应用、扩展和界面测试由 `bin/test-macos` 在隔离副本中执行。离屏检查包括浅色概览、规则、线路、连接、设置、首次引导、深色窄窗和菜单；不是用户真实桌面或授权系统设置。使用[合成旧配置](../apps/macos/Tests/TwinFerryTests/ConfigurationTests.swift)核对版本、凭据文件路径、旧手动 Cloudflare、外部 UU、内置 UU 设备和迁移退出条件。系统代理、停止确认和 Access 恢复分别用[系统代理事务](../apps/macos/Tests/TwinFerryTests/CaptureTests.swift)、[隧道事务](../apps/macos/Tests/TwinFerryTests/CaptureTunnelTests.swift)和[控制器恢复](../apps/macos/Tests/TwinFerryTests/ControlRecoveryTests.swift)验证。

## 历史说明，不作为当前验收

旧 Node 24 候选曾在转译环境中遇到 `v8::base::OS::SetPermissions` 与 `Check failed: 12 == (*__error()).`，关闭 JIT 后全局 `fetch` 又出现 `ReferenceError: WebAssembly is not defined`。这些记录仅说明为什么 Intel CI 保留 [`--jitless`](https://github.com/nodejs/node/blob/v26.15.1/doc/api/cli.md#--jitless) 并使用 [Node HTTPS](../networking/policy/source.js)；不据此推断新版本的 Intel 运行结果。本轮不复用、执行或验证旧包。
