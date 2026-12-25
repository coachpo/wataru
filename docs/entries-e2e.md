# 双入口与换机验收

对应[最终产品验收矩阵](product-acceptance.md)的 A 至 E、G。入口集合、配置事务、备份格式、[控制接口](control.md)或内核的归属判断变化时重跑。真实双入口、官方 macOS 被控端、身份迁移与线路切换的现场记录见[官方 macOS 实测](../transports/uu/docs/official-macos.md)和[身份迁移与实机切换](entry-switch-e2e.md)，它们使用当时的 Node.js 内核。

**状态：待验，没有通过提交。** 使用 Rust 内核的应用还没有在 Mac 上构建。[旧内核的记录](product-e2e.md#旧内核的记录)通过过这些场景，但控制接口和内核都已更换，不能沿用。Linux 一侧的管理、换机恢复与升级见 [GNU 软件包验收](linux-e2e.md)。

## 场景

在获准的 Mac 上按[原生验证流程](../apps/macos/CONTRIBUTING.md#验证边界)运行，使用隔离源码、临时用户目录和公开测试身份。

| 场景 | 需要观察到的结果 | 通过后仍不能推断 |
|---|---|---|
| B、C、E | [原生集成](../apps/macos/Tests/TwinFerryTests/NativeIntegrationTests.swift)的 `managedCloudflareAndUUShareOneConsoleButNotTheirTraffic`：同一入口集合、两个监听、锁定和全局代理，Access 与 UU 由本地助手模拟。SOCKS5h、HTTP、CONNECT 经实际内核到达各自的出口和解析器；拒绝 Access 后该入口返回 502，UU 仍成功；停 Cloudflare 后 UU 代次和端口不变，没有本机直连。 | 实际扫码、P2P 或中继、公网 Tunnel 和真实业务线路。真实组件经合成控制面的结果见[双线路](uu-e2e.md)。 |
| B、E、G | 同文件的 `independentEntriesKeepTheirRoutesAndOwnership`：外部映射、交叉归属拒停、重开、单路错误凭据、停止一路时另一路的长连接不断。[集合测试](../apps/macos/Tests/TwinFerryTests/EntryCollectionTests.swift)涵盖切换、复制、选择性自动启动、移除保护、全部停止、过期确认和接管冲突。 | 用户实际监听端口上的表现，以及注销、切网和重启系统。 |
| D | `portableBackupNeedsFreshIdentityBeforeBothEntriesCanServeTraffic`：两路配置导入空目录，缺身份时拒绝启动，重新关联并导入副本，移走原材料后重开仍能传送业务。[备份测试](../apps/macos/Tests/TwinFerryTests/ConfigurationBackupTests.swift)核对损坏文件、版本、材料路径、私有 CA、旧进程记录、并发新增和回退；[身份库](../apps/macos/Tests/TwinFerryTests/IdentityLibraryTests.swift)覆盖轮换与失败清理。 | 两台物理设备之间迁移真实材料和账号。 |
| A、C、D、G | 离屏挂载[表单](../apps/macos/Tests/TwinFerryTests/MountedConsoleTests.swift)与[恢复预览](../apps/macos/Tests/TwinFerryTests/BackupControlsTests.swift)，核对选项、重新关联和上下游参数；[包级检查](../tests/packaging/macos.sh)核对独立 Swift 进程、本机桥、移包、HTTP、固定 TCP、后台重接和停止回收。 | 在没有开发环境的全新 Mac 上从 Finder 完整走通，以及系统设置和真实授权。 |

```bash
bin/test-macos
bin/build-macos --dmg
bash tests/packaging/macos.sh --service apps/macos/.build/TwinFerry.app
bin/build-macos --loopback --dmg
bash tests/packaging/macos.sh "apps/macos/.build/TwinFerry Loopback.app"
```

普通版含正式 UU 服务描述，构建它需要单独授权；只检查实现时可以只构建 Loopback。

## 切换真实入口之前

先核实原 Cloudflare 发布的 TCP 主机名与源站，另核实兼容的被控端（自建 Linux 使用 uu-host）、设备、实际目标与是否被占用。原有本地映射不是内置客户端连接目标。请按[迁移与逐路回退](../apps/macos/docs/migration.md)另行验收。
