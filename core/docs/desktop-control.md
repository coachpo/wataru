# 桌面本地控制接口

[macOS 控制台](../../docs/macos.md) · [配置和扩展接口](../../docs/control.md) · [架构与协议](architecture.md)

控制台和菜单栏共用一个 [AppModel](../../apps/macos/Sources/TwinFerry/Model/AppModel.swift)。SwiftUI 管理配置事务和[系统接管](../../docs/capture.md)，不搬运业务字节。Node 监管进程管理本地入口与内置线路，不在应用界面再开一个重连循环。

```text
SwiftUI → Foundation Process → desktop.js（匿名管道：一行一个 JSON）
                                 ├─ 预检：运行时、身份、监听、策略和传输配置
                                 ├─ 启动：supervisor.js → daemon.main
                                 │                       ├─ client.js（代理、分流、扩展桥）
                                 │                       └─ 传输池（UU、Cloudflare、通用 TCP）
                                 ├─ 控制：私有 Unix socket → daemon → 客户端 IPC
                                 └─ 独立操作：UU 账号、Access 登录、规则预览或更新
```

[NodeControl.swift](../../apps/macos/Sources/TwinFerry/Control/NodeControl.swift) 以包内 Node、[desktop.js](../desktop.js) 和绝对状态目录启动适配器，不拼 shell 字符串，不继承终端的代理、信任覆盖、Node 注入选项或 `TUNNEL_*`。查询、停止和检查可以复用已接通的适配器。环境校验、预检和启动从当前应用包执行，预检失败不替换旧通道。输出背压只延后普通任务，不阻塞撤销、停机或标准输入关闭。标准输入关闭会撤销未交接的启动和未完成的检查，不终止已经独立运行的客户端。

管理接口不向网络提供 HTTP 服务。可选的[本机扩展桥](../src/client/bridge.js)是独立的回环数据通道，使用同代会话密钥，不接收桌面管理命令。普通 CLI 不创建此桥，也不启用桌面采样。

## 请求和归属

请求均含字符串 `requestID` 与 `action`。终态为同号 `outcome`（`succeeded`、`failed`、`cancelled`、`unknown`）及 `data` 或 `error`（`code`、`message`，可附 `field`、`capability`、`routeID`）。检查可先收到多条同号 `progress`。前端按结果与新快照核对状态，不从日志读取就绪或重发未确认的写操作。[Swift 数据结构](../../apps/macos/Sources/TwinFerry/Control/Protocol.swift) 与 [JS 分派](../desktop.js) 是同版本内部约定。

| action | 输入 | 结果与约束 |
|---|---|---|
| runtime | 无 | 检查内置入口及运行时，返回 version |
| uu | uu：command（login、devices、logout、status）、helper、stateDir | 运行一次内置组件的命令并返回其 `data`。登录期间以 `progress` 转发二维码和扫码进度 |
| identity | identity：serverName、caFile、tokenFile | 校验身份、凭据及 PEM 信任证书束的各张证书，不拨号，不回传文件内容 |
| preflight | config：[LaunchConfig](../../apps/macos/Sources/TwinFerry/Configuration/Configuration.swift) | 校验运行时、身份文件、监听冲突、规则和辅助组件。回传 fixedTarget、uu（deviceID、exitHost、exitPort）、cloudflare（hostname）和 selectedRouteID 的适用字段，不等于端口可绑定、设备在线或线路可用 |
| start | config、routeID、configRevision | 新的监管者和客户端完成同代监听认领后才返回快照；启动可取消 |
| snapshot | 可选 cursor：supervisorID、seq，可带 previousSupervisorID | C1 状态，附可用的 C4 快照和 C5 事件；仅查询，不测试链路 |
| stop | expected、可选 cursor | 核对实例和状态，等待监管清理应答；不直接操作 PID |
| probe | expected、probe | 逐项阶段和终态，完成后返回本轮结果 |
| cancel | 待撤销的原 requestID | 不产生新的确认回执；由原请求收尾。停止检查只关闭其专属连接 |

规则预览与更新、学习清除、网络环境变化和 Access 登录的字段与回执见[状态和请求](../../docs/control.md#状态和请求)。策略预览不拨号，也不代表已经应用到运行实例。

**C1 运行监管**。每个监管者拥有 supervisorID；每次拉起都有新的 runID，退避时保留刚退出的一代。expected 同时匹配 supervisorID、runID、state、routeID、configRevision。实际监听值取 server.address()，动态端口不得复制为 0。状态为 absent、starting、listening、backoff、stopping；无法确认时 UI 为 unknown，读取中为 loading。首次认领使用提议、接受、同代采样和最终回执，取消或通道中断不能把迟到实例当作可用。取消启动与认领交错时，若停止请求被明确拒绝，先重新核对同一监管者、启动请求、线路和配置版本，再以实际代次和状态停止；结果未知则不重发。退避次数、retryAt 及退出记录来自监管者，而非倒计时推测。选中的 UU 线路产生会话状态后，快照附带 `transport`，见 [C7](#内置-uu-连接)。见 [daemon.js](../daemon.js)、[启动器](../src/control/supervisor.js) 和 [会话](../src/control/session.js)。

**C2 配置事务**。记录的 version 保护并发编辑；configRevision 是运行参数版本，不因重命名或偏好变更而变。确认存在版本冲突后，后续写入故障和还原输入都不能替代重新载入或锁内合并。切换或应用有效配置时，先校验、让用户确认中断、再次预检、原子记录候选与旧配置，再停止旧实例。新实例确认监听前不替换当前运行版本。已提交启动且仍待核对的编辑不再作为未提交草稿询问放弃；关闭窗口或导航不撤销它。不属于该请求的未保存输入仍须确认。重开时通过应用包内的适配器核对私有监管通道；未确认的变更不自动执行。取消时在配置锁内核对待完成的 requestID 和 configRevision，只更新该请求的阶段，保留并发保存的其他字段。取消标记写入失败时保留内存中的取消意图，显式刷新、重载或退出时重新核对并补写；同一请求仍不能写入时不丢弃内存状态，也不自动重发结果未知的停机请求。合并后的引导草稿也要同步；两边都改了草稿时保留本机输入并提示版本冲突。处于 `cancelling` 的请求只用于核对和清理，不会在重开或自动重启后提交。上次可用只证明曾监听过，恢复不回滚无关线路和偏好。

[字段错误](../../apps/macos/Sources/TwinFerry/Model/FieldValidation.swift) 按被拒绝的输入定位：运行环境使用包内组件，身份字段使用出口和对应值，转发冲突使用线路、转发地址和监听地址。相同出口的不同线路可共同验证同一身份文件，另一出口或另一份文件不行。预检通过不能证明端口可绑定；环境校验不能证明预检、监听、扩展启动或链路检查已经成功。组件接口不配套时，`ERR_PROJECT` 附带 `capability: "uu"`，普通 TCP 预检不能清除此错误。UU 设备和出口端点的错误按线路与对应字段定位。新一代监听会触发已打开表单按自己的输入复核，但监管者重拉客户端不等于控制台已重新校验应用包。重连同一代、重试写盘、修改无关字段都不能代替校验。

预检和停旧时保留原服务的展示，启动和取消期间进度使用候选。实际监听、业务计量和检查结果分别取自归属匹配的实例及请求。若命令已结束但仍有待停止或待写回的监听，引导验证页显示对应实例而非另一份草稿。候选可能覆盖的编辑须等待处置，启动已保存参数不锁定无关输入。见 [配置存储](../../apps/macos/Sources/TwinFerry/Configuration/ConfigStore.swift)、[应用](../../apps/macos/Sources/TwinFerry/Model/Changes.swift)、[恢复](../../apps/macos/Sources/TwinFerry/Model/Monitoring.swift)。

入口方式、业务分流、出口身份和线路策略独立。`config.routes` 提供已选线路及必要的候选；每条线路使用自己的 `uu`、`cloudflare` 或一组 `dialHost`、`dialPort`。[NodeControl](../../apps/macos/Sources/TwinFerry/Control/NodeControl.swift) 只在发送时补入本次安装的 `helper` 和 `stateDir`，它们不属于导入配置。所选线路与备用线路的拨号端点可以不同；预检失败时，按具体 `routeID` 定位。

省略 `fixedTarget` 表示 SOCKS5 / HTTP 代理；非空目标映射为客户端 `--target`，空字符串无效。更改模式或目标会改变运行参数版本。预检未确认相同目标、设备或线路时不启动，避免固定入口变成普通代理。出口的 `--allow-target` 由服务端单独配置，控制台不改变它。

**系统接管另有归属。** 监听回执无法证明系统设置成功；控制台在启动后核对实际监听和扩展通道，撤销接管后再停止后台。接管状态、配置冲突和异常恢复见[接管与恢复](../../docs/capture.md#停止异常与升级)。

## 主动链路检查

**C3**。每次检查有 probeID，单项有 caseID 和 protocol。检查在受管客户端内建立到实际入口端口的新 socket，始终检查所选出口线路，不走普通业务分流或自动换线。发起连接前，用 `net.BoundSocket` 预先绑定源端口并登记本机 TCP 四元组，使固定入口在接入时即可识别检查，不等待首字节，不按同名目标或时间猜测。检查请求必须与正在监听的入口模式一致，否则拒绝执行。

| 入口 | 检查请求 | 成功条件 |
|---|---|---|
| 代理 | `quick` 只有 CONNECT；`full` 按 SOCKS5、HTTP、CONNECT 顺序。每项提供 url、expectedStatus 与可选 expectedText | 依次通过 LOCAL、TCP/TLS、AUTH、OPEN/RESULT、RESPONSE。验证完整响应，匹配状态和预期片段；不跟随重定向，目标站 TLS 使用独立信任 |
| 固定 TCP | `fixed` 只有一项 `{"caseID":"fixed","protocol":"TCP"}`，不带 URL 和响应预期 | 前四阶段通过，OPEN/RESULT 成功交接即返回；不发送代理或业务字节，不等目标响应，不进入 RESPONSE |

UU 会话不可用时可报告 `UU` 阶段和组件给出的 `ERR_UU_*`；Cloudflare 线路可在外层连接失败时报告 Access 登录或拒绝信息。外层状态只能解释对应线路上的连接类错误，不能把证书、内层认证、目标拒绝或 HTTP 状态码误归因于传输组件。分项进度与最终结果使用同一次归因，后续状态变化不改写已结束分项。

固定检查会真实拨通目标。成功后关闭检查写侧，后台排空可能的欢迎语，超过该项剩余期限时回收专属连接。成功结果不是排空完成或应用可用的证明。检查不计入业务连接数和流量。

检查配置由客户端在整轮拨号前校验。代理检查按 URL 的主机部分校验，百分号解码和国际化域名转换后受 OPEN 的 255 字节域名上限约束；任一项超限时整轮不发起。`ERR_PROBE_CONFIG` 是明确的参数拒绝，诊断指向检查选项或入口设置；不把分项标成执行过，也不当作回执丢失。每项默认 75 秒；已开始的任务可取消，未开始的项不发送。普通 HTTP 检查的请求头受本地入口限制，响应头受 Node 检查客户端限制。代理检查已交接隧道时，即使目标 TLS 或响应检查失败，也会在该项剩余期限内等待专属连接正常关闭，最多 2 秒，再进入下一项。排空超时不改变已取得的检查结论。快速检查的临时传输故障可由用户主动选择自动复检，每次用新 probeID，不重放业务。

切线、重启、取消和检查目标变化使历史检查失效。检查与日志使用 probeID + caseID 关联，整轮汇总仅带 probeID；关联标识不进入线上字节。应用层收到 502 不能单独证明哪一阶段失败；出口字节 0x04 不能区分域名解析与主机不可达。见[探测](../src/control/probe.js)、[连接登记](../src/control/client-probes.js)、[结果归因](../../apps/macos/Sources/TwinFerry/Diagnostics/ProbeFinding.swift)。

## 连接与事件

**C4 业务指标**。每条已交接业务连接一行。固定入口、SOCKS5 和 CONNECT 等待本地连接和上游均关闭；普通 HTTP 按请求计量，等待本次请求与对应上游关闭，不等共享连接关闭。半关闭和排空时保留，排空超时按中断记录。透明 UDP 按目标会话记录；TUN 按 IP 会话汇总，不能将整条会话归给某个应用或网站。

- TCP 隧道上传统计本端 TLS 接受的 DATA 载荷字节（背压返回 false 也计一次），下载统计分帧层交给流式读取的 DATA 字节。TCP 直连使用上游 socket 的读写计数。两者计入应用层头和应用自带加密开销，不计外层 TLS、隧道帧头、握手、OPEN/RESULT、END、心跳和诊断。
- UDP 按载荷、IP 按完整包计，不含报文长度前缀。直连与代理分别累计；未进入双渡的系统流量无法采样。计数不证明远端持久化或成功完成。短连接在两次采样之间结束也保留总量。见[计量](../src/control/metrics.js)、[TCP 分帧](../src/tunnel/framed-socket.js) 和[数据报](../../docs/packet.md#业务报文)。
- 业务行按实际信息附加 `capture`、`app`、`action`、`reason`、`ruleID`、`endpointID`、`routeID`。快照顶层 `routeID` 用于所选线路与运行归属，不代表自动选路后的每条业务路径；`metrics.routes` 分别描述本地组件、健康检测和已确认的 UDP/IP 能力。

同一 runID 内对累计量按单调时间差分，约一秒采样，保留最近 60 秒曲线。KB/MB 为十进制。恢复暂停、唤醒、网络路径变更、失去快照或跨实例时不跨断档计算。客户端重启才重置进程累计值，关掉窗口不清零。选中项由 runID 与 tunnelID 共同标识。

**C5**。事件含 supervisorID、seq、UTC 时间 at、source、level、kind、message，可带 runID、routeID、tunnelID、probeID、caseID、protocol、stage、code、resultByte、httpStatus、elapsedMs、target 和计数。来源包括 client、daemon、probe 及各类线路组件，不拉取远端日志。线路事件记录本地状态、路径和已确认的故障。客户端 IPC 背压跳过的事件有汇总。监管者保留最近 1024 条，按游标增量返回，落后时标 gap。约每 250 ms 批量追加，已有段达到 1024 行后下次写入前切换到上一段；正常停止时刷新，突发中断可能丢失最后一批。游标可携带本代启动时已落盘的上一监管者标识 `previousSupervisorID`；即便实时窗口已完全换代，旧磁盘回放也不能倒退游标或覆盖新事件。结构化文件不能替代原始文本日志。见 [事件记录](../src/control/journal.js)、[入口 IPC](../src/control/client.js)、[活动状态](../../apps/macos/Sources/TwinFerry/Activity/ActivityStore.swift)。

**C6**。[偏好](../../apps/macos/Sources/TwinFerry/Platform/Preferences.swift) 使用本机登录项和通知能力，仅主动开启时申请；菜单栏和窗口共用动作。复制配置区分固定配置、动态分配和实际绑定，通配地址转本机回环，IPv6 带方括号。固定映射只复制本地地址，不生成代理 URL、环境变量或命令。代理命令仅复制、不执行。脱敏报告和事件摘要只组合允许的字段，不直接复制目标、文件路径、完整错误或正文。

## 内置 UU 连接

**C7**。[uu.js](../src/control/uu.js) 是唯一使用 `uu-client` [机器接口](../../transports/uu/docs/configuration.md#机器接口)的模块，双方以接口版本号确认兼容。组件由应用提供，只收到设备 ID、出口端点和自己的状态目录；环境变量只有 `PATH` 和 `LANG`，不含隧道凭据、证书路径或固定目标。

- **启动**：[传输池](../src/control/transports.js)按配置独立管理 `uu-client run` 与 `cloudflared access tcp`，取得实际绑定的回环地址后发送给入口。通用 TCP 没有辅助进程。同一 UU 授权目录只能启动一个设备会话。
- **恢复**：UU 会话断开由组件自己重连；辅助进程退出后单独退避重启并更新端点，不因此重启本地入口。入口进程退出由监管者重拉，已有业务不重放。手动变更运行配置可能需要停旧和重启。
- **停止**：监管者要求入口与本次拥有的传输组件退出，清理 PID 文件后再应答。组件的标准输入或 IPC 用于识别监管进程退出。外部转发器或共享连接器始终由原程序管理。
- **状态**：`transport` 中的 `session`、`identity`、`generation`、`route`、`deviceOnline`、`problem`、`retryAt`、`connections` 和 `version` 取自所选 UU 的实际状态。会话正常时，`problem` 可以表示最近一次未能接通隧道服务的原因，`ERR_UU_TARGET_BUSY` 也可能表示会话流数已满。Cloudflare Access 和多线路状态说明见[传输线路](../../docs/transports.md#状态和恢复)。

| 错误码 | 含义 |
|---|---|
| `ERR_UU_LOGIN_REQUIRED`、`ERR_UU_LOGIN_EXPIRED` | 没有登录；授权已失效 |
| `ERR_UU_DEVICE_OFFLINE`、`ERR_UU_DEVICE_MISSING`、`ERR_UU_DEVICE_UNAVAILABLE` | 设备离线；账号中没有这台设备；设备在线但没有接受会话 |
| `ERR_UU_SERVICE_UNREACHABLE`、`ERR_UU_SERVICE_REJECTED` | 无法连接 UU 服务；服务拒绝请求 |
| `ERR_UU_CONNECTING`、`ERR_UU_NEGOTIATION_FAILED`、`ERR_UU_SESSION_LOST` | 正在建立会话；未能建立数据通道；会话中断 |
| `ERR_UU_TARGET_REFUSED`、`_TIMEOUT`、`_BUSY`、`_FAILED` | 会话正常，但主机未能接通隧道服务 |
| `ERR_UU_LOGIN_BUSY`、`ERR_UU_LOGIN_TIMEOUT` | 另一次登录正在进行；无人确认 |
| `ERR_UU_HELPER`、`ERR_UU_ALREADY_RUNNING`、`ERR_UU_APPLICATION`、`ERR_UU_STORAGE` | 组件无法运行；同一登录已被另一个实例使用；内置应用描述不可用；登录状态无法读写 |

界面对它们的说明集中在 [UUProblem.swift](../../apps/macos/Sources/TwinFerry/Diagnostics/UUProblem.swift)。二维码只在内存中从组件传到界面，不写入事件、日志或配置。取消登录要等组件退出并释放登录锁后才应答。账号命令的期限由 `uu.js` 执行，计入 Mac 睡眠的时间：登录超过期限返回 `ERR_UU_LOGIN_TIMEOUT`，读取设备超过期限返回 `ERR_UU_SERVICE_UNREACHABLE`。Swift 端的期限更长且不计睡眠，只用于适配器没有应答的情况。
