# TwinFerry 最终产品验收标准

**换一台全新的 Mac，删除开发环境、历史项目和手工脚本，只保留安装包、必要身份材料和可选的产品配置备份，用户能否仅通过图形界面恢复全部网络能力，之后自行管理、排障和回退？**

假定远端出口和第三方服务可用。没有备份时应能从零配置；有备份时不应手抄规则或编辑 JSON。Linux 另以独立成品的安装、运行和恢复为准，不要求 GUI。以下三个条件必须同时成立：

- **独立**：内置模式不能依赖用户另外安装 UU Remote、cloudflared、Node、Rust、Python、Homebrew、Xcode 或源码。外部模式须指出哪项映射由谁维护，外部模式成功不算内置模式通过。
- **完整**：一个应用管理多个入口；用户能保存、重开、换机、升级、停用和恢复。允许应用监管子进程，不用两份手工启动的客户端替代。
- **可控**：用户能查到业务的实际去向，故障时不会错误直连、串线或重放。停止只影响所选服务及其拥有的资源；系统恢复不能覆盖后续外部修改。

**结论：本机已分别验证双内置和外部 UU 配合内置 Cloudflare，整体验收仍有待验项。** 内置 UU 连接官方 macOS 被控端、原端口恢复、并发和故障隔离见[专项实测](../transports/uu/docs/official-macos.md)。托管身份、外部映射落点及第二个主控加入失败见[身份迁移与实机切换](entry-switch-e2e.md)。干净系统安装、其他网络条件、系统接管、升级与系统重启仍需现场证据；临时签名成品不等于正式分发件。新增的独立本地 TUN 另按 [H](#h--本地-tun-与连接管理) 核对；这些实机代理验收没有启用它。

## 如何判定

这里按用户任务判定。[工程计划](plan.md)描述实现依赖，[候选证据索引](product-e2e.md)记录各版本实际结果，[多入口与换机验收](entries-e2e.md)列出这些场景的检查方法和状态，[现场清单](live-e2e.md)列出尚需单独授权的操作。不要把不同构件的结果合并为一次通过。

任务括号标明核查范围：5.1 安装与首启、5.2 多入口、5.3 线路客户端、5.4 出口身份、5.5 备份恢复、5.6 生命周期、5.7 分流与接管、5.8 可观察性、5.9 操作体验、5.10 Linux 出口、5.11 运行独立性。

- **已验**：已实现，且仅在该行明确写出的范围内有直接通过证据。**待验**：有实现，缺少一项或多项最终检查。**底层**：有底层能力，GUI 未形成闭环。**缺失**：没有实现。**受阻**：需要指定设备、账号、签名、授权或网络。**不适用**：该目标不要求此能力。
- **Mac 复验**：应用界面和配置逻辑有源码与用例，但使用 Rust 内核的应用还没有在 Mac 上构建、运行原生套件和包级检查。缺少的是对 Mac 宿主机构建与测试的授权。
- “GUI”列指操作入口是否具备，不代表已通过。证据分为源码与用例、公开夹具、合成控制面、真实组件离线、成品、系统实机和真实跨网业务；链接到测试源码只说明如何复验。“问题”与“处置”分别描述要防止的失败和必要的改动或核对。
- 按[端到端验收规则](../CONTRIBUTING.md#端到端验收)更新。实现、运行时、部署或夹具变化时先检查证据是否仍适用。工作树结果记实际版本、命令、环境、摘要与观察，不更新“通过提交”；真实操作还需记录是否恢复。只记录脱敏现象，不收集身份材料。

## A · 全新 Mac 与独立交付

| 任务 | 实现位置 | GUI | 现有证据 | 问题 | 处置 | 验收方法 | 状态与阻塞 |
|---|---|---|---|---|---|---|---|
| A1 从安装包启动（5.1、5.11） | [组装](../bin/build-macos)、[控制桥](../apps/macos/Sources/TwinFerry/Control/CoreControl.swift) | Finder 安装 | [移包检查](macos-e2e.md)、[本次记录](entries-e2e.md) | 开发机可能掩盖缺件 | 校验架构、内核、辅助程序、图标和最低系统 | 仅拷 App，清空缓存、隔离 PATH 和用户目录，执行包内代理与检查；移走源码仍能运行 | 待验：Mac 复验、干净 Mac 首启 |
| A2 首次配置、修复缺件（5.1、5.9） | [向导](../apps/macos/Sources/TwinFerry/Forms/SetupView.swift)、[文件预检](../apps/macos/Sources/TwinFerry/Forms/SetupValidation.swift) | 向导、设置 | [表单测试](../apps/macos/Tests/TwinFerryTests/MountedConsoleTests.swift) | 仅监听不代表工作；组件可能不匹配 | 提示补材料或重装，区分 Loopback 与普通包 | 空配置从入口到目标响应；另用缺件副本，核对错误、重装及再次打开 | 待验：原生桌面实操 |
| A3 正式交付（5.1） | [分发入口](../apps/macos/docs/operations.md#developer-id-分发) | 用户安装；签名非用户操作 | [扩展与本机桥](extensions-e2e.md) | 临时签名不能部署扩展 | 核验正式身份、描述文件、能力、公证票据 | 分架构验证 Gatekeeper、安装、授权和升级；核对拒绝时的恢复说明 | 受阻：正式签名、原生 Intel CI、设备 |
| A4 Linux 独立出口（5.10、5.11） | [安装与身份](../packaging/linux/manager/src/)、[运维](linux.md) | 不适用：Linux CLI | [GNU 包](linux-e2e.md)、[协议](protocol-e2e.md)、[本次记录](entries-e2e.md) | 环境变量、旧安装可能遮蔽依赖 | 从空用户目录仅装匹配架构成品 | 初始化身份，取服务器名、CA 和客户端凭据；分别以 UU、Cloudflare、已有 TCP 映射启停并诊断，复验旧 TCP 和旧 UU 主机 | 已验：在没有 Node.js 的精简系统中运行的 GNU arm64 成品；待验：实体 Linux |
| A5 服务与权限恢复（5.10） | [用户单元](../packaging/linux/systemd/twinferry.service)、[IP 出口](linux-tun.md) | 不适用：Linux CLI | [单元检查](linux-e2e.md)、[双栈转发](linux-tun-e2e.md) | 进程正常不证明开机恢复；普通 TCP 不需要 TUN 权限 | 分开维护服务、身份和管理员网络配置 | 开机及注销后查询；轮换、升级、回退、卸载；检查旧身份仍在、独立转发器未停、专属规则和接口已收回 | 受阻：完整 systemd 会话及授权测试机 |

## B · 同一应用恢复两个独立入口

验收实例：两者只监听回环，手动接入、全局代理、无额外直连规则，分别锁定所选线路，建链超时 45 秒。保留必要的系统及防循环排除；验证内网、回环等目标与所需行为是否一致。逐条核对实际服务器名、CA、客户端凭据及远端；不能由端口、同名线路或相同文件推断出口相同。

| 入口 | 应用连接的本地地址 | 双内置验收的线路与输入 | 对照用的外部映射 |
|---|---|---|---|
| A | `127.0.0.1:57724` | Cloudflare → 内置客户端，已发布的 TCP 域名 | `127.0.0.1:57725` |
| B | `127.0.0.1:40513` | UU 远程 → 内置客户端，兼容主机设备和设备上的出口端点 | `127.0.0.1:40512` |

内置模式需通过 [C1、C2](#c--五种线路选择) 的真实登录和业务验证。先核对主机兼容性及设备占用，按[逐路切换](../apps/macos/docs/migration.md#独立命令行客户端逐路切换)操作。外部客户端可以长期选用，也可用于回退；通过已有映射不能证明内置模式可独立工作。

以上是场景参数，不是自动探测结果。先在隔离环境用动态端口和可区分的两个出口复验；真实端口另行确认占用与回退方法。分别在两侧运行 SOCKS5h、普通 HTTP 和 HTTPS CONNECT；向相同目标提交带唯一标记的请求，对照入口、出口解析器、目标接收次数和响应。**既要证明指定路径收到，也要证明另一条路径和本机直连没有收到。**

| 任务 | 实现位置 | GUI | 现有证据 | 问题 | 处置 | 验收方法 | 状态与阻塞 |
|---|---|---|---|---|---|---|---|
| B1 新增、重命名、编辑、移除（5.2） | [入口栏](../apps/macos/Sources/TwinFerry/Presentation/EntryBar.swift)、[入口集合](../apps/macos/Sources/TwinFerry/Model/EntryCollection.swift) | 是 | [管理用例](../apps/macos/Tests/TwinFerryTests/EntryCollectionTests.swift)、[多入口记录](entries-e2e.md) | 共享草稿、重名、移除运行中入口 | 入口分目录、停用后移除附加入口 | 复制配置，修改监听、连接上限、超时、出口和线路；重开比对；移除后主入口及外部文件不变 | 待验：Mac 复验、真实重装 |
| B2 同时运行及独立停止（5.2、5.6） | [控制台](../apps/macos/Sources/TwinFerry/Platform/TwinFerryApp.swift)、[归属](control.md) | 是 | [双实例用例](../apps/macos/Tests/TwinFerryTests/NativeIntegrationTests.swift)、[本次记录](entries-e2e.md)、[官方 macOS 实测](../transports/uu/docs/official-macos.md)、[身份迁移与实机切换](entry-switch-e2e.md) | 误停同名进程、错误沿用其他入口状态 | 独立控制通道、实例和日志 | 执行上表；保持 A 长连接，停止、修改并重启 B；再反向操作；交叉停止必须被拒绝 | 待验：Mac 复验、真实端口与业务；旧内核另有实机记录 |
| B3 按策略选线（5.2、5.7） | [分流](policy.md)、[选路](routing.md) | 是 | [真实目标落点](routing-e2e.md)、[双线路](uu-e2e.md)、[本次记录](entries-e2e.md)、[官方 macOS 实测](../transports/uu/docs/official-macos.md) | 默认智能策略改变全代理行为 | 区分手动接入和全局代理；分别配置锁定、自动及自定义规则 | 依次断开线路；锁定失败不改道，同身份自动只影响新连接；目标收到 POST 后断开也不得重放 | 已验：内核锁线、换线与不重放；待验：Mac 复验、真实双线路；旧内核另有实机记录 |
| B4 解释连接与错误（5.8、5.9） | [活动](../apps/macos/Sources/TwinFerry/Activity/)、[诊断](../apps/macos/Sources/TwinFerry/Diagnostics/) | 是 | [活动](../apps/macos/Tests/TwinFerryTests/ActivityTests.swift)、[检查](../apps/macos/Tests/TwinFerryTests/ProbeTests.swift)、[本次记录](entries-e2e.md)、[官方 macOS 实测](../transports/uu/docs/official-macos.md) | 混淆所选线路、实际路径和局部就绪 | 按入口查看流量、连接数、日志、实际出口、规则、组件与检查阶段 | 切换入口并比较目标记录；未知信息留空；在窄窗、深浅色、键盘与读屏下查找错误并修正 | 待验：Mac 复验、真实桌面与辅助功能；旧内核另有实机记录 |

## C · 五种线路选择

每一行均需在首次引导、新增、编辑、保存重开、切换、诊断和停用中复验。核对[表单](../apps/macos/Sources/TwinFerry/Forms/TransportFields.swift)、[线路配置](../apps/macos/Sources/TwinFerry/Configuration/Configuration.swift)和[进程归属](../core/crates/transports/src/pool.rs)一致，不能只核对标签。

| 任务 | 实现位置 | GUI | 现有证据 | 问题 | 处置 | 验收方法 | 状态与阻塞 |
|---|---|---|---|---|---|---|---|
| C1 内置 UU（5.3） | [UU 授权与设备](../apps/macos/Sources/TwinFerry/Forms/UUFields.swift) | 是 | [合成控制面与真实传输](uu-e2e.md)、[本次记录](entries-e2e.md)、[官方 macOS 实测](../transports/uu/docs/official-macos.md) | 映射端口不是远端服务；主机有单主控约束 | 扫码选设备和设备上的出口；按实际会话显示直连或中继 | 无官方客户端配置；再在已有会话占用时检查提示、主动释放后重试，不抢占 | 已验：真实组件离线传输；待验：Mac 复验；受阻：账号和主机待核；旧内核另有实机记录 |
| C2 内置 Cloudflare（5.3） | [Access](../apps/macos/Sources/TwinFerry/Model/AccessLogin.swift) | 是 | [真实组件离线 WSS](network-e2e.md#cloudflare-离线互通)、[本次记录](entries-e2e.md)、[官方 macOS 实测](../transports/uu/docs/official-macos.md) | 发布主机名与出口证书名不同 | 单独授权与恢复接管 | 无外部程序登录、拒绝、过期再登录，核对浏览器和连接器，最终目标响应正确 | 已验：真实组件离线 WSS；待验：Mac 复验；受阻：公网和 Access；旧内核另有实机记录 |
| C3 外部 UU（5.3） | [线路表单](../apps/macos/Sources/TwinFerry/Forms/TransportFields.swift) | 需已有映射 | [配置用例](../apps/macos/Tests/TwinFerryTests/ConfigurationTests.swift)、[本次记录](entries-e2e.md)、[官方 macOS 实测](../transports/uu/docs/official-macos.md)、[双向切换](entry-switch-e2e.md#同一窗口双向实操) | 用户可能误填被控端地址 | 选择外部客户端，拨号至官方 UU Remote 已有端口 | 不扫码、不拉起内置客户端；关闭外部映射应提示恢复；停入口不关闭官方客户端 | 待验：Mac 复验；受阻：官方映射；旧内核另有实机记录 |
| C4 外部 Cloudflare（5.3） | [同一 TCP 通路](../core/crates/control/src/preflight.rs) | 需已有映射 | [表单用例](../apps/macos/Tests/TwinFerryTests/MountedConsoleTests.swift)、[本次记录](entries-e2e.md) | 外部会话不归应用 | 保留提供方选择，拨号至独立 cloudflared | 不请求内置 Access；映射失效指向外部工具，恢复后重试；停入口不停止转发器 | 待验：Mac 复验；受阻：真实转发 |
| C5 通用 TCP（5.3、5.11） | [旧配置导入](../apps/macos/Sources/TwinFerry/Configuration/LegacyImport.swift) | 是 | [旧版兼容](protocol-e2e.md)、[配置用例](../apps/macos/Tests/TwinFerryTests/ConfigurationTests.swift) | 旧地址不足以推断提供方 | 保留 TCP 类型及原拨号参数 | 旧手动映射和新通用 TCP 保存重开；无需登录，直接拨号，固定目标另按出口视角验证 | 待验：升级后的真实映射 |
| C6 同一出口内置双线的离线切换（5.3、5.7） | [受管线路](../core/crates/transports/src/pool.rs) | 自动选路 | [两组件离线记录](uu-e2e.md#真实双组件离线双线路) | 不能因另一条线能用就突破锁定 | 断开其中一侧的外层通路，不终止本地监听 | 对照真实出口套接字及目标接收次数，核对仅新请求改线、锁定失败拒绝 | 已验：仅所列 Linux arm64 组件与合成边缘，非 GUI 或实网 |

## D · 换机恢复

| 任务 | 实现位置 | GUI | 现有证据 | 问题 | 处置 | 验收方法 | 状态与阻塞 |
|---|---|---|---|---|---|---|---|
| D1 保存与轮换身份（5.4） | [身份表单](../apps/macos/Sources/TwinFerry/Forms/FileFields.swift)、[材料库](../apps/macos/Sources/TwinFerry/Configuration/IdentityLibrary.swift) | 按出口 | [身份与移动用例](../apps/macos/Tests/TwinFerryTests/IdentityLibraryTests.swift)、[本次记录](entries-e2e.md)、[身份迁移与实机切换](entry-switch-e2e.md) | 仅保存路径会依赖原件 | 区分导入托管与文件引用；明确保留要求 | 用两组测试身份，导入后移走原件，重开并重新建立连接；引用缺失须可重选；替换一份不能改变其他出口 | 待验：Mac 复验、实际换机；旧内核另有实机记录 |
| D2 完整配置备份（5.5） | [备份格式](../apps/macos/Sources/TwinFerry/Configuration/ConfigurationBackup.swift) | 产品配置，不是规则导出 | [换机检查](entries-e2e.md) | 规则文件没有完整入口关系 | 版本化导出，剥离文件路径、账号授权及运行状态 | 检查备份没有身份材料、旧绝对路径、PID、套接字、动态端口和登录数据；对照入口、出口、线路、规则引用及偏好 | 待验：Mac 复验、未来跨版本 |
| D3 在空用户目录恢复（5.4、5.5） | [备份界面](../apps/macos/Sources/TwinFerry/Forms/BackupControls.swift)、[配置存储](../apps/macos/Sources/TwinFerry/Configuration/ConfigStore.swift) | 需重新关联材料 | [换机检查](entries-e2e.md) | 有效配置不等于已获授权 | 校验再导入；保留缺件配置；重新授权而非继承会话 | 导入未知版本、断裂引用和损坏文件不得改变旧配置；正常导入后补材料，复验 B；登录、服务选择及系统权限分别确认 | 待验：Mac 复验、新设备真实恢复 |

**最小恢复材料**：安装包、各出口的服务器名、使用私有信任时的 CA、独立客户端凭据、线路信息及所需的重新授权途径。要恢复原有全部配置，另存产品备份；外部映射须由用户单独恢复。仅保留旧路径或已登录设备不够。不要把服务器私钥交给 Mac，也不要把应用内的唯一身份副本当作异机备份。

## E · 故障识别与恢复

按“入口监听 → 映射或组件 → 传输会话 → TLS 身份 → 客户端认证 → 出口能力 → 目标解析与连接 → 业务响应”定位。每次只破坏一环，先记录 GUI 反馈，再从界面修复并核对新请求；另一入口和外部资源全程作为对照。

| 任务 | 实现位置 | GUI | 现有证据 | 问题 | 处置 | 验收方法 | 状态与阻塞 |
|---|---|---|---|---|---|---|---|
| E1 端口与配置冲突（5.2、5.6） | [入口集合](../apps/macos/Sources/TwinFerry/Model/EntryCollection.swift)、[配置事务](../apps/macos/Sources/TwinFerry/Model/Changes.swift) | 是 | [生命周期用例](../apps/macos/Tests/TwinFerryTests/LifecycleTests.swift)、[本次记录](entries-e2e.md) | 端口被占或应用配置失败 | 预检、保留候选，拒绝覆盖其他实例 | 入口重复、第三方占用、保存竞争；修改端口或恢复上次配置，不停占用者 | 待验：Mac 复验、实机异常恢复 |
| E2 线路故障（5.3、5.8） | [组件监管](../core/crates/supervisor/src/)、[诊断](../apps/macos/Sources/TwinFerry/Diagnostics/) | 外部仅诊断 | [离线故障注入](uu-e2e.md)、[官方 macOS 实测](../transports/uu/docs/official-macos.md) | 上游未开、助手退出、断网、登录过期 | 分开提示恢复映射、监管重试或重新授权 | 分别撤销映射、终止受管助手、断开外层和使会话过期；仅所属组件允许自动恢复 | 待验：真实账号与断线；旧内核另有实机记录 |
| E3 身份和目标故障（5.4、5.8） | [链路检查](../core/crates/client/src/checks.rs)、[握手](../core/crates/tunnel/src/handshake.rs) | 是 | [协议证据](protocol-e2e.md)、[双入口用例](../apps/macos/Tests/TwinFerryTests/NativeIntegrationTests.swift)、[本次记录](entries-e2e.md) | 错 CA、名称、凭据、能力或目标不可达 | 区分身份修复、出口升级、目标重试 | 分别注入错误；认证前无目标访问，旧出口不伪报新能力；拒绝访问不能静默走其他线路 | 已验：内核对测试身份、凭据、能力及目标错误的区分；待验：Mac 复验、实机诊断 |
| E4 网络切换与睡眠（5.6、5.7） | [监控](../apps/macos/Sources/TwinFerry/Model/Monitoring.swift) | 自动恢复 | [路径学习](routing-e2e.md)、[DNS](dns-e2e.md) | 陈旧缓存、健康状态和路由 | 各入口按新网络重新判定 | Wi-Fi、有线、热点、休眠唤醒；复验 DNS、锁定、断流、重连和防循环 | 受阻：真实网络切换 |
| E5 崩溃及局部重启（5.6） | [控制桥](../apps/macos/Sources/TwinFerry/Control/CoreControl.swift)、[后台归属](control.md) | 是 | [恢复用例](../apps/macos/Tests/TwinFerryTests/ControlRecoveryTests.swift)、[官方 macOS 实测](../transports/uu/docs/official-macos.md) | 应用意外退出、旧回执误停新服务 | 重连核对实例，不依赖手删 PID | 关闭控制管道、重开，验证不重复启动；只让一路失败重启，另一路长连接和统计连续 | 待验：实机强退与重开；旧内核另有实机记录 |

## F · 业务与系统路径

| 任务 | 实现位置 | GUI | 现有证据 | 问题 | 处置 | 验收方法 | 状态与阻塞 |
|---|---|---|---|---|---|---|---|
| F1 DNS 和业务分流（5.7） | [策略](../networking/policy/)、[解析](../networking/dns/) | 是 | [解析实测](dns-e2e.md)、[落点实测](routing-e2e.md)、[官方 macOS 实测](../transports/uu/docs/official-macos.md) | 预览不证明实际落点 | 区分接管范围与业务策略 | 手动、系统、透明分别覆盖强制直连、代理、智能、自动与自定义规则；比对本地和出口 A/AAAA、IPv4/IPv6 及实际请求 | 已验：手动 SOCKS5h 域名交付与真实代理落点；待验：解析器侧对照和各系统模式 |
| F2 原有系统接管（5.2、5.7） | [接管控制器](../apps/macos/Sources/TwinFerry/Capture/)、[扩展](../apps/macos/Extensions/) | 仅主入口 | [设置对象及本机桥](extensions-e2e.md)、[跨包](native-pair-e2e.md) | 多入口争写、转发器回环、错误恢复 | 主入口独占，附加入口只手动；按归属恢复 | 系统代理、透明、DNS Proxy、TUN 逐项授权；附加入口操作不改全机，检查外层排除、双栈、DNS 互斥、回程和他人改动 | 受阻：签名、系统批准与实机 |
| F3 日常应用等价（5.8、5.9） | [应用入口](../apps/macos/docs/operations.md)、[连接](../apps/macos/Sources/TwinFerry/Activity/ConnectionsView.swift) | 需业务应用 | [隔离网络](network-e2e.md) | 合成业务不能代表用户工作流 | 按入口分别核对实际应用 | 授权后测试 Codex 流式响应、GitHub CLI、Git 读取、浏览器 HTTPS、HTTP API、并发与长连接；用请求标记排除重放 | 受阻：专用业务账号及跨网授权 |
| F4 长期运行与背压（5.7、5.8） | [TCP](../core/docs/tcp.md)、[UU](transports.md) | GUI 观察 | [压力采样](network-e2e.md)、[旧主机反例](../transports/uu/docs/legacy-upload-e2e.md)、[官方 macOS 实测](../transports/uu/docs/official-macos.md) | 旧主机慢目标上传可能截断 | 逐流背压需主控和主机共同支持 | 并行大文件双向传输、慢目标与断流；校验字节、连接数、资源趋势及退出释放 | 已验：官方 macOS 被控端并发、慢读写与有限回显；待验：实网长期大流量和其他对端 |

## G · 升级、停用与回退

| 任务 | 实现位置 | GUI | 现有证据 | 问题 | 处置 | 验收方法 | 状态与阻塞 |
|---|---|---|---|---|---|---|---|
| G1 登录、关窗、退出（5.6） | [偏好](../apps/macos/Sources/TwinFerry/Platform/Preferences.swift)、[菜单](../apps/macos/Sources/TwinFerry/Presentation/TunnelMenu.swift) | 是 | [原生用例](../apps/macos/Tests/TwinFerryTests/LifecycleTests.swift)、[本次记录](entries-e2e.md)、[官方 macOS 实测](../transports/uu/docs/official-macos.md) | 关窗不是停用，自动启动可能抢端口 | 分开应用登录项和逐入口自动启动 | 仅勾一路自动启动；关窗、菜单切换、停止指定入口、保留后台、全部停止并退出；核对另一入口与外部映射 | 待验：Mac 复验；受阻：真实登录生命周期；旧内核另有实机记录 |
| G2 升级或回退（5.5、5.6、5.11） | [迁移](../apps/macos/docs/migration.md)、[恢复](operations.md) | 配置用 GUI，版本由用户安装 | [历史兼容](history-e2e.md)、[官方 macOS 实测](../transports/uu/docs/official-macos.md)、[GNU 升级与退回](linux-e2e.md#升级与退回) | 旧受管配置、独立 CLI 和备份不是同一种输入 | 保留原安装、身份及已验证的回退方式 | 导入旧配置；停止后移动、覆盖和重装，核对原数据与实例；配置失败恢复上次可用版本，必要时逐路退回原客户端 | 已验：GNU 包在 1.0.0 旧内核与现行内核之间升级、退回；待验：Mac 跨版、原客户端实机回退；旧内核另有实机记录 |
| G3 卸载与独立资源（5.6、5.7） | [接管与恢复](../apps/macos/docs/capture.md)、[退役边界](retirement.md) | 停服务后用 Finder | [恢复事务](extensions-e2e.md) | 误删身份、误停外部进程或遗留系统配置 | 先恢复所属网络设置，再移除应用 | 检查监听、扩展、登录项、DNS、代理、虚拟接口、日志与用户数据；独立 UU、cloudflared、后续他改保持不变 | 受阻：真实卸载与系统权限 |

产品验收与一次切换授权分离：正式接管之前逐路核对当前占用、材料与可回退点。先验证新入口再迁移使用者；固定端口不能同时绑定，也不能继承现有 TCP 连接。任一路失败只回退该路；不因隔离通过而移除原服务或材料。

## H · 本地 TUN 与连接管理

[本地 TUN 专项](local-tun-e2e.md)按层记录工作树实测，不以模拟结果替代管理员安装。以下按用户行为判断，均与旧远端 IP 隧道的授权和验收分开。

| 任务 | 实现位置 | GUI | 现有证据 | 问题 | 处置 | 验收方法 | 状态与阻塞 |
|---|---|---|---|---|---|---|---|
| H1 安装、修复、停用与升级 | [服务](../apps/macos/Sources/LocalTunService/)、[IPC](../apps/macos/Sources/LocalTunIPC/) | 系统服务 | [签名测试](../tests/packaging/TunPeer.swift) | 版本冲突或错误控制权 | 固定构件和安装用户，租约只交付 fd | 初次批准、异主拒绝、重复启停、卸载 | 已验：受限签名和匿名 XPC；待验：系统授权和真实 launchd |
| H2 不改远端复用代理 | [数据面](../networking/local-tun/src/stack/) | 接管与入口 | [真实 TCP 测试](../networking/local-tun/tests/utun.py) | 误拨映射端口或回环 | 核验入口和接受连接的进程 | 双栈、并发、慢读、程序重绑、交接后失败 | 已验：虚拟帧与动态监听；待验：macOS 真实接口 |
| H3 域名与规则 | [选路引擎](../networking/local-tun/src/engine/) | DNS、规则与诊断 | [DNS 与规则测试](../networking/local-tun/src/engine/tests/) | 假地址误投、未授权解析 | 授权分离、按首条决定 | 核对 TTL、清理、真实落点、未知身份拒绝 | 已验：合成应答、实际进程套接字；待验：系统解析器选择 |
| H4 组与稳定出口 | [策略组](local-tun.md#策略组) | 策略组 | [组测试](../networking/local-tun/src/engine/tests/groups.rs) | 静默直连或重复交付 | 按新连接调度，健康独立核对 | 主备切断、抖动、恢复、固定组和轮转 | 已验：回环业务和故障；待验：跨网长期行为 |
| H5 规则订阅和推荐 | [规则来源](rule-sources.md) | 规则订阅、推荐方案 | [解析器](../networking/rule-import/src/)、[下载与更新](../networking/rule-sources/src/) | 错误映射和非预期外部访问 | 关联审批、候选验证和保留上版 | 断网首启、模拟 HTTPS、原子切换和一键恢复 | 已验：离线快照与合成来源；待验：公网持续更新 |
| H6 连接归属和快捷覆盖 | [连接中心](../apps/macos/docs/connections.md) | 连接、概览 | [计量](../apps/macos/Tests/TwinFerryTests/CenterTests.swift)、[运行验证](../apps/macos/Tests/TwinFerryTests/LocalTunRuntimeTests.swift) | 跨代串线、旧连接被重放 | 核对实际落点、按层计数、新连接更新 | 短连接、端口复用、未知应用、热覆盖 | 已验：临时进程和受控端点；待验：受保护进程和真实浏览器 |
| H7 异常释放和防回环 | [工作区控制](../apps/macos/Sources/TwinFerry/LocalTun/Runtime.swift) | 状态和诊断 | [租约与系统待验项](live-e2e.md#本地-tun-系统服务) | 失败留下错误网络设置 | 监测归属、续租、隔离失败成员 | 休眠、换网、退出、意外终止与系统重启 | 已验：进程结束、仿真租约；受阻：独立测试机与授权 |
