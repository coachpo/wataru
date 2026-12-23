# 桌面本地控制接口

[macOS 控制台](macos.md) · [架构与协议](architecture.md) · [验收记录](macos-acceptance.md)

接口只用于本机的 SwiftUI 入口。控制台及其菜单栏共用一个 [AppModel](../apps/macos/Sources/SimpleTunnel/Model/AppModel.swift)。UI 不接入业务字节流，也不维护第二个监管循环。

```text
SwiftUI → Foundation Process → desktop.js（匿名管道：一行一个 JSON）
                                 ├─ 预检：复用 client/main.loadConfig 和共享配置
                                 ├─ 启动：supervisor.js → daemon.main → client.js
                                 └─ 控制：私有 Unix socket → daemon → 客户端 IPC
```

[NodeControl.swift](../apps/macos/Sources/SimpleTunnel/Control/NodeControl.swift) 以选定的可执行文件、项目下的 [desktop.js](../desktop.js) 和绝对状态目录启动适配器，不拼 shell 字符串，不继承终端的 `TUNNEL_*`。标准输入关闭即撤销未交接的启动和未完成的检查，不终止已经独立运行的客户端。没有 HTTP 管理端口、远程管理协议或新运行依赖。普通 CLI 继续使用原有文本命令，不启用桌面采样。

## 请求和归属

请求均含字符串 `requestID` 与 `action`。终态为同号 `outcome`（`succeeded`、`failed`、`cancelled`、`unknown`）及 `data` 或 `error`（`code`、`message`、可选 `field`）。检查可先收到多条同号 `progress`。前端按结果与新快照核对状态，不从日志读取就绪或重发未确认的写操作。[Swift 数据结构](../apps/macos/Sources/SimpleTunnel/Control/Protocol.swift) 与 [JS 分派](../desktop.js) 是同版本内部约定。

| action | 输入 | 结果与约束 |
|---|---|---|
| runtime | 当前所选程序与目录 | 检查入口及运行时，返回 version |
| identity | identity：serverName、caFile、tokenFile | 校验身份及文件格式，不拨号，不回传文件内容 |
| preflight | config：[LaunchConfig](../apps/macos/Sources/SimpleTunnel/Configuration/Configuration.swift) | 校验参数、文件及可确定的自指；固定入口需回传 fixedTarget 原值。不等于端口可绑定或线路可用 |
| start | config、routeID、configRevision | 新的监管者和客户端完成同代监听认领后才返回快照；启动可取消 |
| snapshot | 可选 cursor：supervisorID、seq | C1 状态，附可用的 C4 快照和 C5 事件；仅查询，不测试链路 |
| stop | expected、可选 cursor | 核对实例和状态，等待监管清理应答；不直接操作 PID |
| probe | expected、probe | 逐项阶段和终态，完成后返回本轮结果 |
| cancel | 待撤销的原 requestID | 不产生新的确认回执；由原请求收尾。停止检查只关闭其专属连接 |

**C1 运行监管**。每个监管者拥有 supervisorID；每次拉起都有新的 runID，退避时保留刚退出的一代。expected 同时匹配 supervisorID、runID、state、routeID、configRevision。实际监听值取 server.address()，动态端口不得复制为 0。状态为 absent、starting、listening、backoff、stopping；无法确认时 UI 为 unknown，读取中为 loading。首次认领使用提议、接受、同代采样和最终回执，取消或通道中断不能把迟到实例当作可用。退避次数、retryAt 及退出记录来自监管者，而非倒计时推测。见 [daemon.js](../daemon.js)、[启动器](../src/control/supervisor.js) 和 [会话](../src/control/session.js)。

**C2 配置事务**。记录的 version 保护并发编辑；configRevision 是运行参数版本，不因重命名或偏好变更而变。切换或应用有效配置时，先校验、让用户确认中断、再次预检、原子记录候选与旧配置，再停止旧实例。新实例确认监听前不替换当前运行版本。重开时从记录的旧/新项目入口核对私有监管通道；未确认的变更不自动执行。上次可用只证明曾监听过，恢复不回滚无关线路和偏好。见 [配置存储](../apps/macos/Sources/SimpleTunnel/Configuration/ConfigStore.swift)、[应用](../apps/macos/Sources/SimpleTunnel/Model/Changes.swift)、[恢复](../apps/macos/Sources/SimpleTunnel/Model/Monitoring.swift)。

入口模式与线路类型独立。配置与启动请求中省略 `fixedTarget` 表示 SOCKS5 / HTTP 代理；非空目标字符串映射为客户端 `--target`，空字符串无效。更改模式或目标会改变运行参数版本。预检未确认相同目标时不启动固定入口，防止旧项目忽略参数后运行成代理。出口的 `--allow-target` 由服务端单独配置，控制台不改变它。UU 线路只提供转发地址与本次检查的出口 TLS 阶段状态，不管理外层会话。

## 主动链路检查

**C3**。每次检查有 probeID，单项有 caseID 和 protocol。检查在受管客户端内建立到实际入口端口的新 socket。发起连接前，用 `net.BoundSocket` 预先绑定源端口并登记本机 TCP 四元组，使固定入口在接入时即可识别检查，不等待首字节，不按同名目标或时间猜测。检查请求必须与正在监听的入口模式一致，否则拒绝执行。

| 入口 | 检查请求 | 成功条件 |
|---|---|---|
| 代理 | `quick` 只有 CONNECT；`full` 按 SOCKS5、HTTP、CONNECT 顺序。每项提供 url、expectedStatus 与可选 expectedText | 依次通过 LOCAL、TCP/TLS、AUTH、OPEN/RESULT、RESPONSE。验证完整响应，匹配状态和预期片段；不跟随重定向，目标站 TLS 使用独立信任 |
| 固定 TCP | `fixed` 只有一项 `{"caseID":"fixed","protocol":"TCP"}`，不带 URL 和响应预期 | 前四阶段通过，OPEN/RESULT 成功交接即返回；不发送代理或业务字节，不等目标响应，不进入 RESPONSE |

固定检查会真实拨通目标。成功后关闭检查写侧，后台排空可能的欢迎语，超过该项剩余期限时回收专属连接。成功结果不是排空完成或应用可用的证明。检查不计入业务连接数和流量。

每项默认 75 秒；已开始的任务可取消，未开始的项不发送。临时故障的自动复检由用户主动选择，每次用新 probeID，不重放业务。切线、重启、取消和检查目标变化使历史检查失效。检查与日志使用 probeID + caseID 关联，整轮汇总仅带 probeID；关联标识不进入线上字节。应用层收到 502 不能单独证明哪一阶段失败；出口字节 0x04 不能区分域名解析与主机不可达。见[探测](../src/control/probe.js)、[连接登记](../src/control/client-probes.js)、[结果归因](../apps/macos/Sources/SimpleTunnel/Diagnostics/ProbeFinding.swift)。

## 连接与事件

**C4**。成功交接的业务隧道每条占一行；固定入口按 TCP 连接，普通 HTTP 代理按请求，半关闭与等待真正关闭时保留。上传为本端 TLS 接受的 DATA 载荷字节（背压返回 false 也计一次），下载为分帧层交给流式读取的 DATA 字节。计入应用层头和应用自带加密开销，不计外层 TLS、隧道帧头、握手、OPEN/RESULT、END、心跳和诊断。不是远端持久化或成功完成证明。短连接在两次采样之间结束也保留总量。见[计量](../src/control/metrics.js) 和 [FramedSocket](../src/tunnel/framed-socket.js)。

同一 runID 内对累计量按单调时间差分，约一秒采样，保留最近 60 秒曲线。KB/MB 为十进制。恢复暂停、失去快照或跨实例时不跨断档计算。客户端重启才重置进程累计值，关掉窗口不清零。选中项由 runID 与 tunnelID 共同标识。

**C5**。事件含 supervisorID、seq、UTC 时间 at、source、level、kind、message，可带 runID、routeID、tunnelID、probeID、caseID、protocol、stage、code、resultByte、httpStatus、elapsedMs、target 和计数。只接收 client、daemon、probe；不拉取远端日志。客户端 IPC 背压跳过的事件有汇总。监管者保留最近 1024 条，按游标增量返回，落后时标 gap。约每 250 ms 批量追加，已有段达到 1024 行后下次写入前切换到上一段；正常停止时刷新，突发中断可能丢失最后一批。结构化文件不能替代原始文本日志。见 [事件记录](../src/control/journal.js)、[入口 IPC](../src/control/client.js)、[活动状态](../apps/macos/Sources/SimpleTunnel/Activity/ActivityStore.swift)。

**C6**。[偏好](../apps/macos/Sources/SimpleTunnel/Platform/Preferences.swift) 使用本机登录项和通知能力，仅主动开启时申请；菜单栏和窗口共用动作。复制配置区分固定配置、动态分配和实际绑定，通配地址转本机回环，IPv6 带方括号。固定映射只复制本地地址，不生成代理 URL、环境变量或命令。代理命令仅复制、不执行。脱敏报告和事件摘要只组合允许的字段，不直接复制目标、文件路径、完整错误或正文。
