# macOS 控制台与系统扩展

[安装、配置与排障](docs/operations.md) · [迁入与应用升级](docs/migration.md) · [构建和验证](CONTRIBUTING.md) · [整体架构](../../ARCHITECTURE.md)

[本地 TUN 使用指南](docs/local-tun.md) · [提供网络出口](docs/exit.md) · [连接中心](docs/connections.md)

[SwiftPM 清单](Package.swift)包含四个可执行目标：用户控制台 Wataru、系统扩展 WataruNetwork、独立的 LocalTunService 和普通权限的 LocalTunOwner。控制台与系统服务共用 [LocalTunIPC](Sources/LocalTunIPC/)。最低版本为 macOS 14；各组件生命周期和授权相互独立。

## 从用户选择到业务流量

1. **保存或应用。** [配置存储](Sources/Wataru/Configuration/)区分已保存的业务配置、待确认的切换与运行身份，旧格式首次改写前保留原件。界面只编辑出口、线路、选择和规则；哪些线路会用到、规则怎样生效由[内核得出](../../docs/control.md#运行配置)，Swift 不另行推断。内核运行路径由当前应用包提供。[身份库](Sources/Wataru/Configuration/IdentityLibrary.swift)按用户选择保管文件副本，独立于程序包和[换机配置](docs/backup.md)。
2. **控制后台。** [入口集合](Sources/Wataru/Model/EntryCollection.swift)维护各入口的应用模型。窗口和菜单栏选择的是同一入口；切换视图不切换后台。每个模型经自己的[控制层](Sources/Wataru/Control/)发起预检、启动、切换、检查和停止，重连后按实例核实归属。[更换出口](Sources/Wataru/Model/Outbounds.swift)在运行中进行，收到入口的回执才更新当前配置；[状态](Sources/Wataru/Model/OutboundStatus.swift)取自回执和线路报告，监听正常与出口可用分别显示。监管者管理本入口的 UU 远程和 Cloudflare 组件。通用 TCP 直接拨号到出口或已有映射，不管理转发程序。协议见[桌面监管](../../docs/control.md)。
3. **选择接管。** 只有主入口的[接管控制器](Sources/Wataru/Capture/)能根据实际监听确认及归属记录更改系统设置。系统代理按网络服务管理；[系统扩展](Extensions/)通过已认证的回环通道处理透明流、独立 DNS 或远端 IP 会话。不从 SwiftUI 搬运流量，也不在扩展内复制分流引擎。见[接管与恢复](docs/capture.md)和[扩展数据路径](docs/extensions.md)。
4. **展示与诊断。** [规则界面](Sources/Wataru/Policy/)编辑配置和解释预览，[活动视图](Sources/Wataru/Activity/)展示实际路径与计量，[诊断](Sources/Wataru/Diagnostics/)单独检查所选路线。没有应用签名、域名或实际路径时保持未知。
5. **工作区级本地 TUN。** [运行协调](Sources/Wataru/LocalTun/)向[特权服务](Sources/LocalTunService/)申请接口，普通用户栈复用当前代理入口。应用身份由[普通权限助手](Sources/LocalTunOwner/)核实。[订阅](Sources/Wataru/Subscriptions/)及[推荐方案](Sources/Wataru/Recommended/)提供规则和映射，不控制系统服务。详见[跨单元契约](../../docs/local-tun.md)。
6. **提供网络出口。** [出口模型](Sources/Wataru/Sharing/)用另一个适配器管理本机的出口进程，设置、身份、状态和日志都在自己的目录里，不属于任何入口，也不随配置备份和工作区切换。见[使用说明](docs/exit.md)和[决策](../../docs/adr/0012-mac-exit.md)。

## 交付边界

签名后的程序、内置组件和只读规则快照与可写用户目录分开。本机签名可用于本地 TUN 的构件身份核对，不等于管理员已批准。要使用系统扩展接管真实流量，需要[正式分发与系统批准](docs/operations.md#developer-id-分发)。更换应用前先停止服务；仅关闭窗口或保留后台不能释放接管。
