# macOS 控制台与系统扩展

[安装、配置与排障](docs/operations.md) · [迁移与逐路回退](docs/migration.md) · [构建和验证](CONTRIBUTING.md) · [整体架构](../../ARCHITECTURE.md)

[SwiftPM 清单](Package.swift)在一个单元中生成两个独立的可执行目标：用户会话中的 TwinFerry 和系统上下文中的 TwinFerryNetwork。应用支持 macOS 14 起的原生架构，控制台、菜单栏和系统扩展不是同一个生命周期。

## 从用户选择到业务流量

1. **保存或应用。** [配置与迁移](Sources/TwinFerry/Configuration/)区分已保存的业务配置、待确认的切换与运行身份。应用包提供内核运行路径，不从旧配置恢复程序路径。[身份库](Sources/TwinFerry/Configuration/IdentityLibrary.swift)按用户选择保管文件副本，独立于程序包和[换机配置](docs/backup.md)。
2. **控制后台。** [入口集合](Sources/TwinFerry/Model/EntryCollection.swift)维护各入口的应用模型。窗口和菜单栏选择的是同一入口；切换视图不切换后台。每个模型经自己的[控制层](Sources/TwinFerry/Control/)发起预检、启动、检查和停止，重连后按实例核实归属。监管者只管理本入口的内置组件；外部客户端映射只提供拨号点。协议见[桌面监管](../../docs/control.md)。
3. **选择接管。** 仅主入口的[接管控制器](Sources/TwinFerry/Capture/)能根据实际监听确认及归属记录更改系统设置。系统代理按网络服务管理；[系统扩展](Extensions/)通过已认证的回环通道处理透明流、独立 DNS 或远端 IP 会话。不从 SwiftUI 搬运流量，也不在扩展内复制分流引擎。见[接管与恢复](docs/capture.md)和[扩展数据路径](docs/extensions.md)。
4. **展示与诊断。** [规则界面](Sources/TwinFerry/Policy/)编辑配置和解释预览，[活动视图](Sources/TwinFerry/Activity/)展示实际路径与计量，[诊断](Sources/TwinFerry/Diagnostics/)单独检查所选路线。没有应用签名、域名或实际路径时保持未知。

## 交付边界

签名后的程序、内置组件和只读规则快照与可写用户目录分开。临时签名仅能证明可组装和离线运行；要在系统接管真实流量，需要[正式分发与系统批准](docs/operations.md#developer-id-分发)。更换应用前先停止服务；仅关闭窗口或保留后台不能释放接管。
