# Wataru v1 产品验收标准

在全新的 Apple 芯片 Mac 上，只使用 Wataru.app、出口身份和可选的配置备份，完成配置、接入、更换出口、排障与恢复。Linux 端只依赖对应架构的软件包和运行环境，Mac 出口只依赖另一份 Wataru.app。外部映射由原工具维护。

下表列出验收条件，不表示已经通过。按[验证索引](product-e2e.md)区分源码用例、隔离成品和[实机](live-e2e.md)结果。不同入口、不同线路及不同架构不能互相代验。

## A · 全新 Mac 与独立交付

| 任务 | 实现位置 | 验收方法 |
|---|---|---|
| A1 从安装包启动 | [组装](../bin/build-macos)、[控制桥](../apps/macos/Sources/Wataru/Control/CoreControl.swift) | 仅拷 App，清空缓存、隔离 PATH 和用户目录，执行包内代理与检查；移走源码仍能运行 |
| A2 没有出口时使用 | [向导](../apps/macos/Sources/Wataru/Forms/SetupView.swift)、[默认出口](routing.md#默认出口) | 全新用户选「先使用本机直连」，SOCKS5h、HTTP 和 CONNECT 都由本机访问；之后添加出口并切换，应用里的代理地址不变；全程没有改动系统网络 |
| A3 首次配置、修复缺件 | [向导](../apps/macos/Sources/Wataru/Forms/SetupView.swift)、[文件预检](../apps/macos/Sources/Wataru/Forms/SetupValidation.swift) | 空配置从入口到目标响应；另用缺件副本，核对错误、重装及再次打开 |
| A4 正式交付 | [分发入口](../apps/macos/docs/operations.md#developer-id-分发) | 验证 Gatekeeper、安装、授权和升级；核对拒绝时的恢复说明 |
| A5 Linux 独立出口 | [安装与身份](../packaging/linux/manager/src/)、[运维](linux.md) | 初始化身份，取服务器名、CA 和客户端凭据；分别以 UU、Cloudflare、已有 TCP 映射启停并诊断 |
| A6 服务与权限恢复 | [用户单元](../packaging/linux/systemd/wataru.service)、[IP 出口](linux-tun.md) | 开机及注销后查询；轮换、升级、回退、卸载；检查旧身份仍在、独立转发器未停、专属规则和接口已收回 |

## B · 同一应用恢复两个独立入口

验收实例：两者只监听回环，手动接入、全局代理、无额外直连规则，分别锁定所选线路，建链超时 45 秒。保留必要的系统及防循环排除；验证内网、回环等目标与所需行为是否一致。逐条核对实际服务器名、CA、客户端凭据及远端；不能由端口、同名线路或相同文件推断出口相同。

| 入口 | 应用连接的本地地址 | 双内置验收的线路与输入 | 通用 TCP 对照场景的映射地址 |
|---|---|---|---|
| A | `127.0.0.1:57724` | Cloudflare，已发布的 TCP 域名 | 独立 cloudflared：`127.0.0.1:57725` |
| B | `127.0.0.1:40513` | UU 远程，兼容主机设备和设备上的出口端点 | 官方 UU Remote：`127.0.0.1:40512` |

使用内置组件时需通过 [C1、C2](#c--三种线路类型) 的真实登录和业务验证。先核对主机兼容性及设备占用，按[逐路切换](../apps/macos/docs/migration.md#独立命令行客户端逐路切换)操作。另按 C3、C4 验证通用 TCP 复用映射，可长期使用，也可用于回退。

以上是场景参数，不是自动探测结果。先在隔离环境用动态端口和可区分的两个出口复验；真实端口另行确认占用与回退方法。分别在两侧运行 SOCKS5h、普通 HTTP 和 HTTPS CONNECT；向相同目标提交带唯一标记的请求，对照入口、出口解析器、目标接收次数和响应。**既要证明指定路径收到，也要证明另一条路径和本机直连没有收到。**

| 任务 | 实现位置 | 验收方法 |
|---|---|---|
| B1 新增、重命名、编辑、移除 | [入口管理](../apps/macos/Sources/Wataru/Presentation/EntryManager.swift)、[入口集合](../apps/macos/Sources/Wataru/Model/EntryCollection.swift) | 复制配置，修改监听、连接上限、超时、出口和线路；重开比对；移除后主入口及外部文件不变 |
| B2 同时运行及独立停止 | [控制台](../apps/macos/Sources/Wataru/Platform/WataruApp.swift)、[归属](control.md) | 执行上表；保持 A 长连接，停止、修改并重启 B；再反向操作；交叉停止必须被拒绝 |
| B3 按策略选线 | [分流](policy.md)、[选路](routing.md) | 依次断开线路；锁定失败不改道，同身份自动只影响新连接，不会改用另一个出口；目标收到 POST 后断开也不得重放 |
| B4 解释连接与错误 | [活动](../apps/macos/Sources/Wataru/Activity/)、[诊断](../apps/macos/Sources/Wataru/Diagnostics/) | 切换入口并比较目标记录；未知信息留空；在窄窗、深浅色、键盘与读屏下查找错误并修正 |

## C · 三种线路类型

首次引导、添加和编辑的[表单](../apps/macos/Sources/Wataru/Forms/TransportFields.swift)都只列「UU 远程」「Cloudflare」「通用 TCP」，没有客户端模式或映射工具选择器。分别核对保存重开、切换、诊断、停用后的[线路配置](../apps/macos/Sources/Wataru/Configuration/Configuration.swift)与[进程归属](../hosts/transports/src/pool.rs)。首次手动代理分别验证保留原设置和主动开启「沿用固定代理设置」，不把 B 的 45 秒预设当作通用 TCP 默认值。

C3–C5 是同一种线路的独立场景。锁定通用 TCP 后只拨填写的地址和端口，不请求 UU 登录、设备连接或 Access 验证，不拉起受管转发组件。对照连接拒绝、超时和中断的提示，不得推断账号、设备或 Access 状态；另查证书与出口认证失败的归因。

| 任务 | 实现位置 | 验收方法 |
|---|---|---|
| C1 UU 远程 | [UU 授权与设备](../apps/macos/Sources/Wataru/Forms/UUFields.swift) | 无官方客户端配置；再在已有会话占用时检查提示、主动释放后重试，不抢占 |
| C2 Cloudflare | [Access](../apps/macos/Sources/Wataru/Model/AccessLogin.swift) | 不另装 cloudflared，测试登录、拒绝、过期再登录，核对浏览器和连接器，最终目标响应正确 |
| C3 通用 TCP：官方 UU Remote 映射 | [线路表单](../apps/macos/Sources/Wataru/Forms/TransportFields.swift) | 关闭映射后核对拨号错误，恢复后重试；停入口不关闭官方客户端或映射 |
| C4 通用 TCP：独立 cloudflared 映射 | [TCP 预检](../hosts/control/src/preflight.rs) | 在原工具恢复失效映射后重试；停入口后转发器仍可用 |
| C5 通用 TCP：直连出口 | [拨号参数](../apps/macos/Sources/Wataru/Configuration/Validation.swift) | 不运行映射工具，核对出口实际接入、TLS 与认证；固定目标另按出口视角验证 |
| C6 同一出口内置双线的离线切换 | [受管线路](../hosts/transports/src/pool.rs) | 对照真实出口套接字及目标接收次数，核对仅新请求改线、锁定失败拒绝；切换后没有变化的组件继续使用，不再使用的等连接结束后停止 |

## D · 换机恢复

| 任务 | 实现位置 | 验收方法 |
|---|---|---|
| D1 保存与轮换身份 | [身份表单](../apps/macos/Sources/Wataru/Forms/FileFields.swift)、[材料库](../apps/macos/Sources/Wataru/Configuration/IdentityLibrary.swift) | 用两组测试身份，导入后移走原件，重开并重新建立连接；引用缺失须可重选；替换一份不能改变其他出口 |
| D2 完整配置备份 | [备份格式](../apps/macos/Sources/Wataru/Configuration/ConfigurationBackup.swift) | 检查备份没有身份材料、旧绝对路径、PID、套接字、动态端口和登录数据；对照入口、出口、线路、规则引用及偏好 |
| D3 在空用户目录恢复 | [备份界面](../apps/macos/Sources/Wataru/Forms/BackupControls.swift)、[配置存储](../apps/macos/Sources/Wataru/Configuration/ConfigStore.swift) | 导入未知版本、断裂引用和损坏文件不得改变旧配置；正常导入后补材料，复验 B；登录、服务选择及系统权限分别确认 |
| D4 线路恢复和回退 | [入口配置](../apps/macos/Sources/Wataru/Configuration/ConfigStore.swift)、[备份与恢复](../apps/macos/docs/backup.md) | 恢复新旧两种格式的备份并切回上一份配置，核对线路类型、身份关联、端口、规则和超时；复用映射不能启动内置组件 |
| D5 旧配置迁移 | [配置格式](../apps/macos/docs/migration.md#配置格式) | 用旧版的单入口和双入口配置首次打开新版：标识、端口、规则引用、锁定和接管意图不变，两个入口仍可分别启停；首次修改后留有 `config.v1.json`，按说明退回旧版可以使用；更高版本的配置拒绝载入且原件不变 |
| D6 接续旧后台 | [请求和归属](control.md#请求和归属) | 旧版启动的后台由新版查询、停止；切换出口时询问是否重启，不重复启动，也不接管未知进程 |

**最小恢复材料**：安装包、各出口的服务器名、使用私有信任时的 CA、独立客户端凭据、线路信息及所需的重新授权途径。要恢复原有全部配置，另存产品备份；外部映射须由用户单独恢复。仅保留旧路径或已登录设备不够。不要把服务器私钥交给 Mac，也不要把应用内的唯一身份副本当作异机备份。

## E · 故障识别与恢复

按“入口监听 → 映射或组件 → 传输会话 → TLS 身份 → 客户端认证 → 出口能力 → 目标解析与连接 → 业务响应”定位。每次只破坏一环，先记录 GUI 反馈，再从界面修复并核对新请求；另一入口和外部资源全程作为对照。

| 任务 | 实现位置 | 验收方法 |
|---|---|---|
| E1 端口与配置冲突 | [入口集合](../apps/macos/Sources/Wataru/Model/EntryCollection.swift)、[配置事务](../apps/macos/Sources/Wataru/Model/Changes.swift) | 入口重复、第三方占用、保存竞争；修改端口或恢复上次配置，不停占用者 |
| E2 线路故障 | [组件监管](../hosts/supervisor/src/)、[诊断](../apps/macos/Sources/Wataru/Diagnostics/) | 分别撤销映射、终止受管助手、断开外层和使会话过期；仅所属组件允许自动恢复 |
| E3 身份和目标故障 | [链路检查](../core/crates/client/src/checks.rs)、[握手](../core/crates/tunnel/src/handshake.rs) | 分别注入错误；认证前无目标访问，协议不匹配或能力未启用时均明确失败；拒绝访问不能静默走其他线路 |
| E4 网络切换与睡眠 | [监控](../apps/macos/Sources/Wataru/Model/Monitoring.swift) | Wi-Fi、有线、热点、休眠唤醒；复验 DNS、锁定、断流、重连和防循环 |
| E5 崩溃及局部重启 | [控制桥](../apps/macos/Sources/Wataru/Control/CoreControl.swift)、[后台归属](control.md) | 关闭控制管道、重开，验证不重复启动；只让一路失败重启，另一路长连接和统计连续 |

## F · 业务与系统路径

| 任务 | 实现位置 | 验收方法 |
|---|---|---|
| F1 DNS 和业务分流 | [策略](../core/crates/policy/)、[解析](../core/crates/dns/) | 手动、系统、透明分别覆盖强制直连、代理、拒绝、智能、自动与自定义规则；比对本地和出口 A/AAAA、IPv4/IPv6 及实际请求 |
| F2 系统接管 | [接管控制器](../apps/macos/Sources/Wataru/Capture/)、[扩展](../apps/macos/Extensions/) | 系统代理、透明、DNS Proxy、远端 IP 隧道逐项授权；核对跨入口活动线路和启动预留，未知上游不得启用透明代理或远端 IP 隧道；检查外层排除、双栈、DNS 互斥、回程和他人改动 |
| F3 日常应用等价 | [应用入口](../apps/macos/docs/operations.md)、[连接](../apps/macos/Sources/Wataru/Activity/ConnectionsView.swift) | 授权后测试 Codex 流式响应、GitHub CLI、Git 读取、浏览器 HTTPS、HTTP API、并发与长连接；用请求标记排除重放 |
| F4 长期运行与背压 | [TCP](../core/docs/tcp.md)、[UU](transports.md) | 并行大文件双向传输、慢目标与断流；校验字节、连接数、资源趋势及退出释放 |

## G · 升级、停用与回退

| 任务 | 实现位置 | 验收方法 |
|---|---|---|
| G1 登录、关窗、退出 | [偏好](../apps/macos/Sources/Wataru/Platform/Preferences.swift)、[菜单](../apps/macos/Sources/Wataru/Presentation/TunnelMenu.swift) | 仅勾一路自动启动；关窗、菜单切换、停止指定入口、保留后台、全部停止并退出；核对另一入口与外部映射 |
| G2 升级或回退 | [迁移](../apps/macos/docs/migration.md)、[恢复](operations.md) | 恢复备份；停止后移动、覆盖和重装，核对原数据与实例；配置失败恢复上次可用版本，必要时逐路退回原客户端 |
| G3 卸载与独立资源 | [接管与恢复](../apps/macos/docs/capture.md) | 检查监听、扩展、登录项、DNS、代理、虚拟接口、日志与用户数据；独立 UU、cloudflared、用户另行更改的设置保持不变 |

产品验收与一次切换授权分离：正式接管之前逐路核对当前占用、材料与可回退点。先验证新入口再迁移使用者；固定端口不能同时绑定，也不能继承现有 TCP 连接。任一路失败只回退该路；不因隔离通过而移除原服务或材料。

## H · 本地 TUN 与连接管理

[本地 TUN](local-tun-e2e.md) 与远端 IP 隧道分开验收。模拟网卡不代替系统服务的安装与实际接管。

| 任务 | 实现位置 | 验收方法 |
|---|---|---|
| H1 安装、修复、停用与升级 | [服务](../apps/macos/Sources/LocalTunService/)、[IPC](../apps/macos/Sources/LocalTunIPC/) | 初次批准、异主拒绝、重复启停、卸载 |
| H2 不改远端复用代理 | [数据面](../networking/local-tun/src/stack/) | 双栈、并发、慢读、程序重绑、交接后失败 |
| H3 域名与规则 | [选路引擎](../networking/local-tun/src/engine/) | 核对 TTL、清理、真实落点、未知身份拒绝 |
| H4 组与稳定出口 | [策略组](local-tun.md#策略组) | 主备切断、抖动、恢复和轮转；核对推荐顺序只看实际线路类型，保留用户指定的顺序、固定入口和锁线 |
| H5 规则订阅和推荐 | [规则来源](rule-sources.md) | 断网首启、模拟 HTTPS、原子切换和一键恢复 |
| H6 连接归属和快捷覆盖 | [连接中心](../apps/macos/docs/connections.md) | 短连接、端口复用、未知应用、热覆盖 |
| H7 异常释放和防回环 | [工作区控制](../apps/macos/Sources/Wataru/LocalTun/Runtime.swift) | 复用映射允许分域 Fake-IP，但禁止精确 IP 接管；另验直连数字地址及休眠、换网、退出、意外终止与系统重启 |

## I · 固定入口与出口切换

准备两个身份不同的出口，每个出口至少一条线路，其中一个有两条。目标站点、解析器和出口都要能分别计数，**既证明新出口收到，也证明旧出口、另一个出口和本机直连没有收到**。

| 任务 | 实现位置 | 验收方法 |
|---|---|---|
| I1 更换出口不中断 | [选路快照](../core/crates/routing/src/router.rs)、[切换协议](control.md#运行中切换) | 同一个端口依次使用本机直连、两个出口的「自动」和指定线路；监听、进程和应用设置不变；切换期间持续下载和流式响应不中断，新请求到达新出口 |
| I2 失败、取消和连续切换 | [控制台事务](../apps/macos/Sources/Wataru/Model/Changes.swift) | 选用不可达、证书不符、凭据错误和需要登录的线路，原来的出口照常使用并说明原因；准备期间取消；快速点选多个出口后以最后一次为准 |
| I3 状态与实际一致 | [状态](../apps/macos/Sources/Wataru/Model/OutboundStatus.swift)、[菜单栏](../apps/macos/Sources/Wataru/Presentation/TunnelMenu.swift) | 对照未启动、已监听、正在连接、已连接、正在切换、需要登录、出口不可用和待确认；断开出口后不得仍显示已连接；没有测到延迟时显示未知 |
| I4 异常后的恢复 | [监管者](../hosts/supervisor/src/session.rs)、[恢复](../apps/macos/Sources/Wataru/Model/Monitoring.swift) | 切换中分别结束控制台和入口进程，占住配置文件；重开后显示实际生效的出口，入口被拉起时使用最后确认的出口 |
| I5 系统接管期间切换 | [接管](../apps/macos/docs/capture.md) | 系统代理下切换不改系统设置；透明代理下扩展通道不变；远端 IP 隧道先询问再重新接管；本地 TUN 选用的入口拒绝改为自动选路或本机直连 |

## J · Mac 网络出口

| 任务 | 实现位置 | 验收方法 |
|---|---|---|
| J1 创建与连接 | [出口模型](../apps/macos/Sources/Wataru/Sharing/ExitModel.swift)、[使用说明](../apps/macos/docs/exit.md) | 在一台 Mac 创建身份、启动并导出材料，另一台 Mac 按说明添加；目标记录的来源是出口 Mac；关闭 Linux 出口后仍可用 |
| J2 身份边界 | [签发](../hosts/roles/src/identity.rs) | 默认只监听回环；错误凭据、错误 CA 和未认证的连接不访问任何目标；导出材料、备份、诊断和日志中没有私钥；更换身份后旧材料失效，退回后恢复 |
| J3 独立启停 | [适配器](../hosts/control/src/exit.rs) | 同一台 Mac 同时运行代理和出口，分别停止、重启和异常退出；另一方的连接、日志和状态不受影响；退出应用时分别询问 |
| J4 接入方式 | [线路](transports.md#mac-出口的连接器) | 局域网直连、Cloudflare 连接器、官方 UU 被控端各完成一次业务；连接器令牌无效、失效和网络中断时状态正确；停止应用不影响官方 UU 程序 |
| J5 系统条件 | [运维](../apps/macos/docs/exit.md#能做什么不能做什么) | 睡眠唤醒、换网、防火墙拒绝、端口占用；远端 IP 隧道与出口互斥；能力协商明确没有 IP 隧道 |
