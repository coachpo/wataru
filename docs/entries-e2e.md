# 双入口、换机与本地成品验收

2026-12-25 的成品和原生测试与[线路简化后的隔离回归](#线路简化后的隔离回归)使用不同工作树。后续的[官方 macOS 被控端验收](../transports/uu/docs/official-macos.md)使用另一份 DMG，已覆盖本页未做的真实双入口与 UU 接管。入口共用身份文件、选用外部 UU 及释放原依赖的后续结果见[身份迁移与实机切换](entry-switch-e2e.md)。

对应[最终产品验收矩阵](product-acceptance.md)。版本 1.0.0，基线 `717dc80a7fdb16f4ffc6fa8860d84b704dc95ede` **加本轮未提交工作树**，不是该提交或此前同版本包的结论。结果限于 macOS 原生 arm64 与 OrbStack GNU Linux arm64 隔离环境，不覆盖[真实系统](live-e2e.md)。

## 成品与复核

| 本地文件 | SHA-256 | 本次实测 |
|---|---|---|
| `dist/entries-macos/TwinFerry-local-v1.0.0-macos-arm64.dmg` | `6d474f1cc580792db0f69052d513a44ada0a1dc1e0947e23efd66c70339418f6` | 正式 UU 服务描述、临时签名，包级 2/2 |
| `dist/entries-macos/TwinFerry-Loopback-v1.0.0-macos-arm64.dmg` | `10054d4520b84eefee9561a863741aa377eaacce22031137cccc793f696ad981` | 回环 UU 描述、临时签名，包级 2/2 |
| `dist/entries-linux/twinferry-v1.0.0-linux-arm64.tar.gz` | `11c77bb23cf1e90cb3dc2502fa75205325b7aabc7018222af24d12f029893514` | 原 arm64 包更新随包指南，其他文件逐项 SHA-256 一致，管理与 IP 测试通过 |

每个成品旁有同名 `.sha256`。两个镜像均经 `hdiutil verify`、只读挂载、`codesign --verify --deep --strict`、与构建出的应用目录逐文件比对及最终 SHA-256 核对。包内为 Node.js 26.15.1、cloudflared 2026.12.2 和 uu-client 0.1.0。未使用 Rosetta、Intel 或正式分发身份。此签名不具备系统扩展部署条件。

## 原生用例与证据分层

[原生验证流程](../apps/macos/CONTRIBUTING.md#验证边界)：隔离源码、临时用户与缓存，锁定运行时与 Cargo 依赖预取后离线组装。最终版本的原生套件 `bin/test-macos` **314 项、19 组通过**。产品源码、资源和测试目录与隔离副本一致。分别取 `apps/macos/Sources`、`Tests` 中普通文件，按路径排序，每个仓库相对路径 UTF-8 加换行后接文件 SHA-256 的 32 字节原始值，依次送入 SHA-256；目录摘要分别为 `8d6d1bf9721ec5c15fe4b5284843a726d1b4792723736b3b1c40ba42d5dc79ec`、`a55fc9bae841f7dcc475a609f99868c1332d21fb4421213c0ab06964a9e868af`。

| 场景 | 实际观察 | 不能推断 |
|---|---|---|
| B、C、E | [原生集成](../apps/macos/Tests/TwinFerryTests/NativeIntegrationTests.swift)的 `managedCloudflareAndUUShareOneConsoleButNotTheirTraffic` 用同一入口集合、两个临时监听、45 秒、锁定和全局代理；Access 与 UU 由本地助手模拟。经实际 Node 控制桥、监管进程、客户端、TLS 出口和目标传送 SOCKS5h、HTTP、CONNECT；相同目标的 POST 核对各自解析落点，拒绝 Access 后该入口返回 502，UU 仍成功；停 Cloudflare 后 UU 代次和端口不变，无本机直连标记。 | 不是实际 UU 扫码、P2P/TURN、公网 Tunnel 或当前两条真实业务线路。此前真实组件经合成控制面的结果另见[双线路](uu-e2e.md)。 |
| B、E、G | 同文件 `independentEntriesKeepTheirRoutesAndOwnership` 覆盖外部映射路径、交叉归属拒停、重开、单路错误凭据、停止与另一入口原有长连接。 [集合测试](../apps/macos/Tests/TwinFerryTests/EntryCollectionTests.swift)涵盖界面切换、复制、选择性自动启动、移除保护、全部停止、过期确认和接管冲突。 | 未抢占用户实际监听端口，未实际注销、切网或重启系统。 |
| D | `portableBackupNeedsFreshIdentityBeforeBothEntriesCanServeTraffic` 把两路配置导入空目录，拒绝缺身份启动，重新关联公开身份并导入副本，移走原材料后重开并再次传送业务。[备份测试](../apps/macos/Tests/TwinFerryTests/ConfigurationBackupTests.swift)验证损坏文件、版本、材料路径、私有 CA、旧进程记录、并发新增和回退；[身份库](../apps/macos/Tests/TwinFerryTests/IdentityLibraryTests.swift)覆盖轮换与失败清理。 | 未迁移真实材料，不代表两台物理设备和实际账号恢复通过。 |
| A、C、D、G | 离屏挂载 [SwiftUI 表单](../apps/macos/Tests/TwinFerryTests/MountedConsoleTests.swift)与[恢复预览](../apps/macos/Tests/TwinFerryTests/BackupControlsTests.swift)，验证选项、重新关联入口和上下游参数；包级验证独立 Swift 进程、本机桥、应用移包、鉴权、HTTP、固定 TCP、后台重接和停止回收。 | 不是在无开发环境的全新 Mac 上从 Finder 完整走通，未操作系统设置或真实授权。 |

最终包级命令：

```bash
bin/build-macos --dmg
bash tests/packaging/macos.sh --service apps/macos/.build/TwinFerry.app
bin/build-macos --loopback --dmg
bash tests/packaging/macos.sh "apps/macos/.build/TwinFerry Loopback.app"
```

早期定向验证曾有离屏表单的 `Expectation failed: done()`、初始化时 `'self' used in property access 'workspace' before all stored properties are initialized`、恢复预览按钮未暴露给辅助功能，以及一次 `swiftpm-testing-helper` 的 `unexpected signal code 11`。调整初始化顺序、表单展示和挂载方式、恢复弹窗关闭归属后，复查新旧用例并完整通过；没有把崩溃样本算作成功或推断确定的系统原因。

## Linux 交付与未验项

在两个独立的 `docker --context orbstack` 临时 arm64 容器运行以下命令。两者均禁外网；常规成品测试以非 root 用户且不预装 Node，IP 测试只在独立网络空间授予 TUN 和 NET_ADMIN。

```bash
python3 -IB tests/packaging/linux.py /packages/twinferry-v1.0.0-linux-arm64.tar.gz
python3 -IB tests/packaging/linux-ip.py /packages/twinferry-v1.0.0-linux-arm64.tar.gz
```

新用户目录、旧身份路径失效、显式重关联、指纹与 Mac 参数一致、v6 TCP 业务收发通过；另覆盖 v7 UDP、认证、启停归属、同版本双目录升级回退、前台、卸载、真实 Linux TUN 双栈和回收。未重编未变的 Linux 运行时代码。systemd 开机、跨版本升级、真实远端、正式签名、原生 Intel CI、真实全机接管和长期业务需分别验证。

**切换条件**：先核实原 Cloudflare 发布的 TCP 主机名与源站，另核实兼容的被控端（自建 Linux 使用 uu-host）、设备、实际目标与是否被占用。原有本地映射不是内置客户端连接目标。本轮没有操作远端、账号或运行中的代理；请按[迁移与逐路回退](../apps/macos/docs/migration.md)另行验收。

## 线路简化后的隔离回归

2026-12-26，基线 `bf02a2f5b34351d1d5a5cb2f38f32c242310cfd8` 加线路简化的**未提交工作树**。在原生 arm64 Mac 上按[验证边界](../apps/macos/CONTRIBUTING.md#验证边界)使用隔离副本、临时用户目录、公开夹具和 Node.js 26.15.1。不把基线或后续提交记作通过提交或“已评估至”。

| 命令 | 结果 | 退出码 |
|---|---|---|
| `bin/test-macos --filter ConfigurationTests` | 26 项通过 | 0 |
| `bin/test-macos --filter EntryCollectionTests` | 29 项通过 | 0 |
| `bin/test-macos --filter LifecycleTests` | 94 项通过 | 0 |
| `bin/test-macos --filter LocalTunSettingsTests` | 12 项通过 | 0 |
| `CARGO_NET_OFFLINE=true TWINFERRY_RUNTIME_OFFLINE=1 bin/build-macos` | 普通包构建通过 | 0 |
| `bash tests/packaging/macos.sh --service apps/macos/.build/TwinFerry.app` | 独立进程、本机桥和匿名 XPC 检查通过 | 0 |
| `bin/test-macos --with-local-tun --filter LocalTunRuntimeTests` | 9 项通过 | 0 |
| `bin/test-macos --with-local-tun` | 35 组、458 项通过，不另加定向测试数 | 0 |

- **迁移与回退**：[配置](../apps/macos/Tests/TwinFerryTests/ConfigurationTests.swift)和[备份](../apps/macos/Tests/TwinFerryTests/ConfigurationBackupTests.swift)使用旧格式原始 JSON，区分 Simple Tunnel 的映射与 TwinFerry 的受管 Cloudflare。核对主、附加入口的当前、回退、待处理配置、向导草稿和备份恢复，保留线路引用、选线、端口与超时。
- **接管互斥**：[跨入口用例](../apps/macos/Tests/TwinFerryTests/EntryCollectionTests.swift)覆盖并发启动、未撤销的扩展接管和运行状态未知。入口、工作区或拨号身份变化后，旧确认不能授权新线路。附加入口登录 Access 与主入口启用系统接管相互阻止，主入口临时暂停期间也不能插入另一路登录。
- **业务落点与恢复**：[双入口集成](../apps/macos/Tests/TwinFerryTests/NativeIntegrationTests.swift)在备份恢复前后分别通过直连出口和独立模拟映射发送请求，核对只有指定出口解析了目标。映射故障时该路返回 502，另一路仍为 200；恢复后原路再返回 200。停止入口后映射进程仍在。健康检查也会连接映射端口，单看连接数不能证明业务路径。

本地 TUN 使用真实用户态栈和模拟接口，未启用系统接管或登录真实服务。后续安装构件的[官方映射升级实测](entry-switch-e2e.md#官方映射升级为通用-tcp)单独判定。
