# macOS 应用与镜像验收

普通版和 Loopback 使用不同的 UU 描述、应用标识和数据目录，须各自移包验收。只在另行授权的原生 Mac 上使用隔离源码、临时用户和公开夹具；不要启动已安装的应用、使用真实登录或激活扩展。

## 构建和移包

按[原生构建指南](../apps/macos/CONTRIBUTING.md#验证边界)准备锁定的 cloudflared，以及内核和 UU 两份锁文件的 Rust 依赖。离线运行：

```bash
bin/test-macos
bin/build-macos --dmg
bin/test-macos --with-local-tun --filter LocalTunRuntimeTests
bash tests/packaging/macos.sh --service "dist/Wataru-local-v$(cat VERSION)-macos-arm64.dmg"
bin/build-macos --loopback --dmg
bash tests/packaging/macos.sh "dist/Wataru-Loopback-v$(cat VERSION)-macos-arm64.dmg"
```

- [构建检查](../packaging/macos/verify.py)：逐个核对主程序、扩展和助手的架构、最低系统版本、动态库和签名标识。比对版本、资源包、[第三方许可证声明](runtime.md#第三方许可证声明)、三个 Provider 名称及 UU 描述。分别核验 DMG 完整性并记录成品摘要。
- [移包检查](../tests/packaging/macos.sh)：在独立目录运行包内内核，确认不含脚本和测试凭据，桌面重连后接回同一监管实例，HTTP 和固定 TCP 流量到达预期目标，错误凭据不能绕过出口。独立 Swift 进程必须与包内本机桥完成探测。
- [图标与界面](../apps/macos/Tests/WataruTests/AssetTests.swift)：核对 1024 像素的应用图标、菜单栏模板的两种分辨率与状态标记。另验[多入口与备份](entries-e2e.md)、[本地 TUN](local-tun-e2e.md)和[扩展通道](extensions-e2e.md)。

以上验包从只读镜像复制应用，核对安装链接，并在卸载镜像后运行。[标签发布](ci.md#正式发布)复用普通版临时签名镜像。单独验证 Developer ID 分发件时，对附票后的 DMG 改用 `--distribution "$WATARU_TEAM_ID"` 验包，检查指定团队的签名和描述文件。独立 Linux 出口另按[成品互通](native-pair-e2e.md)复验；干净系统安装、正式签名、系统授权和跨网业务另见[现场清单](live-e2e.md)。
