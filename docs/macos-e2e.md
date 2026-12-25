# macOS 应用与镜像验收

调整应用身份、内核、嵌入内容或签名时重跑。普通版与 Loopback 的区别是内置的 UU 应用描述与本机身份，不是签名等级，两类包必须分别验收。

**状态：待验，没有通过提交。** 使用 Rust 内核的应用还没有在 Mac 上构建。包的结构、签名范围和检查项目已改为单一内核，[包级检查](../tests/packaging/macos.py)的全部步骤在 Linux 上用同一内核和独立的 Python 对端预演通过，不能代替 Mach-O、签名和 Swift 对端的检查。[旧内核的记录](product-e2e.md#旧内核的记录)不适用于现在的包。

## 需要核对的内容

```bash
bin/build-macos --dmg
bash tests/packaging/macos.sh --service apps/macos/.build/TwinFerry.app
bin/build-macos --loopback --dmg
bash tests/packaging/macos.sh "apps/macos/.build/TwinFerry Loopback.app"
```

- 使用独立源码副本，隔离 HOME、XDG、TUNNEL 状态目录、Cargo 和 SwiftPM 缓存。先取得校验过的 cloudflared 和三个锁文件的 Rust 依赖，再设置 `TWINFERRY_RUNTIME_OFFLINE=1`、`CARGO_NET_OFFLINE=true` 组装。
- [构建检查](../packaging/macos/verify.py)核对主程序、扩展和 `Contents/Helpers` 下的全部程序：只有原生架构，标识匹配，没有非系统动态库，不含 JIT 或可执行内存例外，最低系统版本不高于 14.0，三种 Provider 的实际类名与扩展清单一致。它还经内核确认内置 UU 的应用描述，并确认内核不信任测试证书。
- [包级用例](../tests/packaging/macos.py)只从移到独立目录的应用启动组件，PATH 仅含系统目录。核对桌面管道重建后仍接回同一个监管实例、真实回环 HTTP、固定 TCP、错误凭据不能绕过出口、停止后移除 PID 文件，以及单独编译的 [Swift 进程](../tests/packaging/PacketPeer.swift)用扩展实际的 `Channel` 和证书检查拒绝错误令牌、接受正确令牌。
- 两个应用通过 `codesign --verify --deep --strict`，两个镜像通过 `hdiutil verify`。

[合成描述文件检查](../tests/packaging/macos-profiles.py)使用公开证书和合成 plist，不代表使用真实 Developer ID。临时签名不能证明系统扩展可激活、实际系统代理与 DNS 恢复、物理 Intel 兼容性或干净系统安装；后续见[扩展证据](extensions-e2e.md)和[现场清单](live-e2e.md)。x64 由 [Intel CI 任务](../.github/workflows/macos.yml)构建和验证，尚未运行。

## 图标来源

应用图标为内置 `image_gen` 生成的原创双渡图形，交付源文件 [AppIcon.png](../apps/macos/Sources/TwinFerry/Resources/AppIcon.png) 是 1024 × 1024 RGBA。打包时从这个源文件生成多尺寸 ICNS。图标生成提示词：

```text
Original TwinFerry macOS app icon. 1024x1024 transparent PNG. Single centered macOS continuous-curvature rounded square, 824px wide with transparent padding outside, deep saturated maritime ultramarine-to-azure subtle gradient with an elegant fine highlight at the top bevel. Bold, unmistakable white folded paper ferry sailing right, a second smaller vivid aqua folded ferry going left below it. Their two sweeping parallel wakes connect the opposite shores as two curved separated strokes. Geometric folded-paper silhouettes, minimal faceted shadows, restrained dimensional Apple-style materials, one compact iconic glyph grouped centrally, balanced, calm, high contrast legible at 16px, straight-on. No typography, letters, badges, scenery, fine detail, extra frames or other icons.
```
