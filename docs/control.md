# 桌面监管与系统扩展接口

> **读取时机**：改动桌面控制、实例归属、采样或本机桥之前
> **适用路径**：`hosts/control/**`、`hosts/supervisor/**`、`hosts/transports/**`、`hosts/process/src/instance.rs`、`hosts/process/src/ipc.rs`、`hosts/roles/src/client/desktop.rs`、`core/crates/config/**`、`core/crates/client/src/engine.rs`、`core/crates/client/src/bridge.rs`、`core/crates/client/src/checks.rs`、`core/crates/client/src/ip_routes.rs`、`core/crates/client/src/metrics.rs`、`core/crates/client/src/probe.rs`、`core/crates/tls/src/bridge.rs`、`apps/macos/Sources/Wataru/Configuration/KernelConfiguration.swift`、`apps/macos/Sources/Wataru/Control/**`、`apps/macos/Sources/Wataru/Sharing/**`、`apps/macos/Extensions/Bridge*.swift`、`apps/macos/Extensions/Channel.swift`

控制台和菜单栏共用一个[入口集合](../apps/macos/Sources/Wataru/Model/EntryCollection.swift)，每个入口独占一个 [AppModel](../apps/macos/Sources/Wataru/Model/AppModel.swift)、控制通道、配置事务、监管状态和事件游标。选中项只决定展示和操作对象；其他入口继续采样并接收网络变化。只有主入口能管理[系统接管](../apps/macos/docs/capture.md)；[本地 TUN](local-tun.md)由工作区单独持有，不能与之同时接管。这台 Mac 提供的[网络出口](../apps/macos/docs/exit.md)另有自己的模型和适配器，不属于任何入口。SwiftUI 不搬运业务字节，也不为内置组件另开重连循环。

[CoreControl.swift](../apps/macos/Sources/Wataru/Control/CoreControl.swift) 以 `wataru-core desktop --state-dir <绝对路径>` 启动包内[适配器](../hosts/control/src/adapter.rs)，管理网络出口时追加 `--role server`，不拼 shell 字符串，不继承终端的代理、动态库注入、信任覆盖或 `TUNNEL_*`。监管者、入口和 cloudflared 守卫是同一可执行文件的其他角色，父子进程之间经私有通道通信。查询、停止和检查可以复用已接通的适配器。环境校验、预检和启动从当前应用包执行，预检失败不替换旧通道。输出背压只延后普通任务，不阻塞撤销、停机或标准输入关闭。标准输入关闭会撤销未交接的启动、未发布的切换和未完成的检查，不终止已经独立运行的后台。

管理接口不向网络提供 HTTP 服务。可选的[本机扩展桥](../core/crates/client/src/bridge.rs)是独立的回环数据通道，使用同代会话密钥，不接收桌面管理命令。普通 CLI 不创建此桥，也不启用桌面采样。

## 配置

初始工作区的主入口沿用应用数据目录。新增入口位于工作区的 `entries/<UUID>/`，名称仅用于展示；重命名不会移动目录或更换运行版本。每个入口各自保存配置、状态和内置组件授权。不以同名线路或相同端口推断实例归属，也不从独立 CLI 接管进程。移除已停止的附加入口会将其目录移至工作区的 `Removed Entries/`，不改动共享身份库或外部文件。

[配置恢复](../apps/macos/docs/backup.md)在应用数据目录的 `Workspaces/<UUID>/` 中创建新的工作区。所有入口都写入并核对后才原子发布 `workspace.json`，记录当前和上一个工作区。读取时只有新包能决定运行位置；恢复不加载旧绝对路径、设备绑定和进程状态。所有工作区的托管材料位于应用数据目录的 `Identities/`，由用户逐次选择导入，版本目录相互独立，不自动轮换其他出口。

### 运行配置

`start`、`apply`、`preflight` 等动作的 `config` 由三部分组成，编解码见[控制台一侧](../apps/macos/Sources/Wataru/Configuration/KernelConfiguration.swift)和[监管者一侧](../hosts/supervisor/src/work.rs)：

| 字段 | 内容 |
|---|---|
| `configuration` | [业务配置](../core/crates/config/src/lib.rs)，`version` 为 2：监听与期限、出口的身份引用、线路、选择、线路偏好、分流规则、接管方式、DNS。未知版本以 `ERR_CONFIG_VERSION` 拒绝 |
| `components` | 本次安装的 UU 与 cloudflared 位置和各自的状态目录。只在本机有效，不属于可以导出的配置 |
| `networkID` | 当前网络类别与代次 |

控制台交出全部出口和线路，不筛选也不排序。哪些线路会用到、要读取哪些身份、规则实际怎样生效，都由内核的[运行安排](../core/crates/config/src/plan.rs)得出：启动预检、规则预览、切换代价和实际运行使用同一份。用不到的线路不启动组件，不读取身份，字段不完整也不影响启动。

- `selection` 记录默认出口：`direct` 为真时使用本机直连，其余字段是保留的上一次远端选择；`policy` 为 `locked` 时只用 `routeID` 指定的线路，否则在 `endpointID` 的线路之间自动选择。本机直连在快照和请求里的 `routeID` 是空串。
- 省略 `fixedTarget` 表示 SOCKS5 / HTTP 代理；非空时监听只通往这一个出口侧目标，空字符串无效，也不能与本机直连同时使用。预检应答写明实际的目标、线路和出口，与请求不符时控制台不启动，避免固定 TCP 映射变成普通代理。出口的 `--allow-target` 由服务端单独配置，控制台不改变它。
- 线路种类 `uu` 只有设备和出口端点，`cloudflare` 只有主机名，`tcp` 是一组拨号地址。[通用 TCP](transports.md#通用-tcp)只拨指定地址，包括复用已有映射，控制桥不为它补入组件或账号参数。
- 主锁定优先于按网络设置的线路偏好。外层地址排除、DNS、业务策略和线路身份独立；换网即使回到同一类别也不能沿用旧代学习。规则预览、导出与实时结果见[规则管理](policy.md)。

## 状态和请求

Swift 与[适配器](../hosts/control/src/adapter.rs)通过匿名管道逐行交换 JSON。跨进程字段以[协议类型](../apps/macos/Sources/Wataru/Control/Protocol.swift)、[活动模型](../apps/macos/Sources/Wataru/Activity/ActivityData.swift)及[策略消息](../apps/macos/Sources/Wataru/Policy/PolicyWire.swift)为准。每个请求有独立标识，进度和终态都归原请求。取消不额外产生第二个回执；没有确认的操作先核对实例，不自动重发。查询快照不会探测链路，`ready` 也不证明目标可达。

- 运行环境检查、身份检查和启动预检的范围不同。身份检查不拨号或回传文件内容。预检不绑定端口，成功后仍须实际监听。启动的最终应答必须来自本次认领的实例。
- 线路检查 `checkRoute` 只核对一条线路：准备它的组件，完成到出口的认证后释放。它不要求线路正在使用，不改变选择，也不访问业务目标。
- 准备线路可能较久，监管者每 3 秒发一次只含 `stage` 的进度，表示仍在进行。它不是检查结果，不能当作应答。
- 预览不拨号，也不表示草稿已生效。更新数据库和重载运行实例是两个结果；清除学习、切网与主动检查都要核对实例。Access 登录与 UU 扫码各自独立，不能当作内层认证。
- 控制快照中的 `bridge` 只含本代端口、证书与令牌，供 Provider 配置使用；不能写入事件和诊断摘要。线路的本地状态、认证成功、能力与实际目标结果分别记录；最近成功路径不是全部业务流的路由。

## 请求和归属

**运行监管。** 每个监管者拥有 supervisorID；每次拉起都有新的 runID，退避时保留刚退出的一代。expected 同时匹配 supervisorID、runID、state、routeID、configRevision。切换出口后只有 requestID、routeID、configRevision 和 generation 变化，supervisorID、runID、进程和监听不变：判断“是不是同一个监听”看前者，判断“是不是同一份配置”看后者。控制请求另按入口标识和 PID 文件核对实例：标识写作 `<内核目录>/client.js`，应用包内的内核目录是 `Contents/Resources/core`。它只是字符串，对应的文件不存在，但须与携带 Node.js 的旧监管者逐字一致，否则升级后无法查询和停止仍在运行的旧实例。实际监听值以监听成功的回执为准，动态端口不得复制为 0。状态为 absent、starting、listening、backoff、stopping；无法确认时 UI 为 unknown，读取中为 loading。首次认领使用提议、接受、同代采样和最终回执，取消或通道中断不能把迟到实例当作可用。取消启动与认领交错时，若停止请求被明确拒绝，先重新核对同一监管者、启动请求、线路和配置版本，再以实际代次和状态停止；结果未知则不重发。退避次数、retryAt 及退出记录来自监管者，而非倒计时推测。选中的 UU 线路产生会话状态后，快照附带 `transport`，见 [内置 UU 连接](#内置-uu-连接)。见[监管循环](../hosts/supervisor/src/supervisor.rs)、[启动交接](../hosts/supervisor/src/launch.rs)和[会话](../hosts/supervisor/src/session.rs)。

**配置事务。** 记录的 version 保护并发编辑；configRevision 是运行参数版本，不因重命名或偏好变更而变。确认存在版本冲突后，后续写入故障和还原输入都不能替代重新载入或锁内合并。应用影响运行的更改时，先由正在运行的入口[比较代价](#运行中切换)：可以直接生效的在运行中切换；需要重新监听的，让用户确认中断，再次预检，原子记录候选与旧配置，再停止旧实例。新实例确认监听前不替换当前运行版本。已提交启动且仍待核对的编辑不再作为未提交草稿询问放弃；关闭窗口或导航不撤销它。不属于该请求的未保存输入仍须确认。重开时通过应用包内的适配器核对私有监管通道；未确认的变更不自动执行。取消时在配置锁内核对待完成的 requestID 和 configRevision，只更新该请求的阶段，保留并发保存的其他字段。取消标记写入失败时保留内存中的取消意图，显式刷新、重载或退出时重新核对并补写；同一请求仍不能写入时不丢弃内存状态，也不自动重发结果未知的停机请求。合并后的引导草稿也要同步；两边都改了草稿时保留本机输入并提示版本冲突。处于 `cancelling` 的请求只用于核对和清理，不会在重开或自动重启后提交。上次可用只证明曾监听过，恢复不回滚无关线路和偏好。

[字段错误](../apps/macos/Sources/Wataru/Model/FieldValidation.swift) 按被拒绝的输入定位：运行环境使用包内组件，身份字段使用出口和对应值，转发冲突使用线路、转发地址和监听地址。相同出口的不同线路可共同验证同一身份文件，另一出口或另一份文件不行。预检通过不能证明端口可绑定；环境校验不能证明预检、监听、扩展启动或链路检查已经成功。内置内核无法运行，或磁盘上的内核与适配器版本不同时为 `ERR_CORE`，字段为 `corePath`。组件接口不配套时，`ERR_PROJECT` 附带 `capability: "uu"`，普通 TCP 预检不能清除此错误。UU 设备和出口端点的错误按线路与对应字段定位。新一代监听会触发已打开表单按自己的输入复核，但监管者重拉客户端不等于控制台已重新校验应用包。重连同一代、重试写盘、修改无关字段都不能代替校验。

预检和停旧时保留原服务的展示，启动和取消期间进度使用候选。实际监听、业务计量和检查结果分别取自归属匹配的实例及请求。若命令已结束但仍有待停止或待写回的监听，引导验证页显示对应实例而非另一份草稿。候选可能覆盖的编辑须等待处置，启动已保存参数不锁定无关输入。见 [配置存储](../apps/macos/Sources/Wataru/Configuration/ConfigStore.swift)、[应用](../apps/macos/Sources/Wataru/Model/Changes.swift)、[恢复](../apps/macos/Sources/Wataru/Model/Monitoring.swift)。

**系统接管另有归属。** 监听回执无法证明系统设置成功；控制台在启动后核对实际监听和扩展通道，撤销接管后再停止后台。接管状态、配置冲突和异常恢复见[接管与恢复](../apps/macos/docs/capture.md#停止异常与升级)。

## 运行中切换

更换默认出口、线路、规则、DNS、期限，以及在手动代理与系统代理之间切换，都不重启入口。`apply` 带上候选配置、新的 configRevision 和 expected：

1. **比较。** `compare` 为真时只应答代价：`none` 没有变化，`live` 可以直接生效，`restart` 附带原因，例如 `listenPort`、`maxConnections`、`capture`，以及 UU 登录目录正被另一台设备的会话占用时的 `uu`。没有加 `compare` 而代价是 `restart` 时，以 `ERR_RESTART_REQUIRED` 拒绝，不改变任何东西。凭据文件内容更换而路径不变时比较看不出差别，要用 `reload` 强制重新读取。
2. **准备。** 监管者为候选准备缺少的组件，没有变化的线路沿用原来的。入口随后读取身份、编译规则，等待默认出口的线路可用并完成认证，不访问业务目标。快照的 `switching` 写明正在进行的请求和目标线路，`routeID` 仍是旧的。
3. **发布。** 入口换上新的选路快照并回执，监管者这时才更换自己记录的 requestID、routeID 和 configRevision，`generation` 加一。应答是新的快照。入口进程以后被拉起时使用最后确认的配置。
4. **写盘。** 控制台在准备之前把候选记为 `applying`，收到回执后提交为当前配置。写盘失败时界面以运行中的为准，重试只补写，不再切换一次。

准备期间的失败、取消和超时都以明确的错误结束，原来的快照、监听和连接没有变化。只有要求生效之后、收到回执之前入口退出，结果才是未知，此时重新查询快照。入口确认生效后随即退出时，应答里的状态是 `backoff`，它会以新的配置重启。后来的请求取代仍在准备的请求，被取代的以 `ERR_SUPERSEDED` 结束；调用方断开也会撤销尚未提交的请求。重新打开控制台时，磁盘上的 `applying` 与快照核对：requestID 相同说明已经生效，补写当前配置；`switching` 仍是它就继续等待；都不是则丢弃候选，提示仍使用原来的配置。

已有连接、请求和旧组件怎样收尾见[选路与切换](routing.md#更换默认出口)。远端 IP 隧道、透明代理和独立 DNS 代理的变化需要重新接管，属于 `restart`。更早版本启动的监管者不认识 `apply` 和 `checkRoute`，以 `ERR_ACTION` 回应，控制台改为询问是否重启；重启之后由新的监管者接手。

## 本机网络出口

加 `--role server` 的适配器管理这台 Mac 提供的出口，使用独立的状态目录，PID 文件、日志和事件都以 `server` 命名。出口没有线路和选路，对它发送 `apply`、`probe` 等入口动作一律被拒绝。设置放在请求的 `exit` 字段里，内容见[适配器](../hosts/control/src/exit.rs)。

| 动作 | 行为 |
|---|---|
| `issue` | 在一个尚不存在的目录里签发一套 CA、证书和客户端凭据，不改动已有身份 |
| `identity` | 读取身份的到期时间、指纹，以及可以交给客户端的两个文件的位置 |
| `preflight`、`start` | 核对名称、监听地址、证书与私钥是否匹配、客户端能否信任它，以及连接器。监听地址须是写明的 IP，端口不能为 0 |
| `verify` | 以客户端身份连接正在运行的出口，核对 TLS、凭据和能力，不访问任何目标，也不能说明其他设备能连进来 |
| `snapshot`、`stop` | 与入口相同。`metrics` 是活动的客户端连接和累计字节，`connector` 是 Cloudflare 连接器的状态 |

应答、事件和日志不提到私钥的位置，也不含凭据内容。连接器的状态见[线路说明](transports.md#mac-出口的连接器)。

## 主动链路检查

每次检查及分项都有独立标识。始终通过本地实际入口检查所选出口线路，不走业务分流或自动换线。默认出口是本机直连时没有出口可查，只依次通过 LOCAL、DIRECT、RESPONSE。固定 TCP 映射一接受连接，[探测登记](../core/crates/client/src/checks.rs)就必须能区分检查和业务，不能等待首字节或按同名目标、时序猜测。检查请求与入口模式不符时拒绝执行。

| 入口 | 检查请求 | 成功条件 |
|---|---|---|
| 代理 | `quick` 只有 CONNECT；`full` 按 SOCKS5、HTTP、CONNECT 顺序。每项提供 url、expectedStatus 与可选 expectedText | 依次通过 LOCAL、TCP/TLS、AUTH、OPEN/RESULT、RESPONSE。验证完整响应，匹配状态和预期片段；不跟随重定向，目标站 TLS 只信任内置的公共根证书，与出口身份使用的 CA 无关 |
| 固定 TCP | `fixed` 只有一项 `{"caseID":"fixed","protocol":"TCP"}`，不带 URL 和响应预期 | 前四阶段通过，OPEN/RESULT 成功交接即返回；不发送代理或业务字节，不等目标响应，不进入 RESPONSE |

UU 会话不可用时可报告 `UU` 阶段和组件给出的 `ERR_UU_*`；Cloudflare 线路可在外层连接失败时报告 Access 登录或拒绝信息。通用 TCP 只报告可观察到的拨号结果，不能据此推断设备或登录状态。外层状态只能解释对应线路上的连接类错误，不能把证书、内层认证、目标拒绝或 HTTP 状态码误归因于传输组件。分项进度与最终结果使用同一次归因，后续状态变化不改写已结束分项。进度带有实际拨号的线路 `routeID` 和组件代次 `componentGeneration`，只有同一代组件的状态才能用来解释它。

固定检查会真实拨通目标。成功后关闭检查写侧，后台排空可能的欢迎语，超过该项剩余期限时回收专属连接。成功结果不是排空完成或应用可用的证明。检查不计入业务连接数和流量。

检查配置由客户端在整轮拨号前校验。代理检查按 URL 的主机部分校验，百分号解码和国际化域名转换后受 OPEN 的 255 字节域名上限约束；任一项超限时整轮不发起。`ERR_PROBE_CONFIG` 是明确的参数拒绝，诊断指向检查选项或入口设置；不把分项标成执行过，也不当作回执丢失。每项默认 75 秒；已开始的任务可取消，未开始的项不发送。普通 HTTP 检查的请求头受本地入口限制，响应头累计不超过 16 KiB。代理检查已交接隧道时，即使目标 TLS 或响应检查失败，也会在该项剩余期限内等待专属连接正常关闭，最多 2 秒，再进入下一项。排空超时不改变已取得的检查结论。快速检查的临时传输故障可由用户主动选择自动复检，每次用新 probeID，不重放业务。

控制台按入口显式开启[定时检查](../apps/macos/docs/operations.md#定时检查链路)。每轮使用新的 quick 或 fixed 请求；同一入口不积压轮次，手动检查优先。只有可重试的 UU 或传输阶段故障会缩短下次间隔，依次等待 2、5、10 秒，持续失败则按配置间隔继续。证书、认证、目标和响应错误不加速重试。定时结果独立于手动检查、出口能力采样及本地 TUN 组员检测。

切换出口或线路、重启、取消和检查目标变化使历史检查失效。检查与日志使用 probeID + caseID 关联，整轮汇总仅带 probeID；关联标识不进入线上字节。应用层收到 502 不能单独证明哪一阶段失败；出口字节 0x04 不能区分域名解析与主机不可达。见[探测](../core/crates/client/src/probe.rs)、[连接登记](../core/crates/client/src/checks.rs)、[结果归因](../apps/macos/Sources/Wataru/Diagnostics/ProbeFinding.swift)。

## 连接与事件

**业务指标。** 每条已交接业务连接一行。固定 TCP 映射、SOCKS5 和 CONNECT 等待本地连接和上游均关闭；普通 HTTP 按请求计量，等待本次请求与对应上游关闭，不等共享连接关闭。半关闭和排空时保留，排空超时按中断记录。透明 UDP 按目标会话记录；远端 IP 隧道按 IP 会话汇总，不能将整条会话归给某个应用或网站。

**工作区连接中心。** 私有控制快照提供本代实际监听、外层排除提示及[普通 TCP 的活动与短连接回执](../core/crates/client/src/metrics.rs)。它们不是应用身份凭据。用入口、监管者、运行代次、回环套接字和握手证据核对 [TUN 连接](local-tun.md)，不能凭目标名称或连接编号合并。只对已证实的来源开放相应快捷规则；明细、速率和聚合口径见[连接中心](../apps/macos/docs/connections.md#统计边界)。

- TCP 隧道上传统计已交给本端 TLS 的 DATA 载荷字节，下载统计已从分帧层取走的 DATA 字节。TCP 直连统计上游 socket 实际读写的字节。两者计入应用层头和应用自带加密开销，不计外层 TLS、隧道帧头、握手、OPEN/RESULT、END、心跳和诊断。
- UDP 按载荷、IP 按完整包计，不含报文长度前缀。直连与代理分别累计；未经 Wataru 处理的系统流量无法采样。计数不证明远端持久化或成功完成。短连接在两次采样之间结束也保留总量。见[计量](../core/crates/client/src/metrics.rs)、[TCP 分帧](../core/crates/tunnel/src/link.rs)和[数据报](packet.md#业务报文)。
- 业务行按实际信息附加 `capture`、`app`、`action`、`reason`、`ruleID`、`endpointID`、`routeID`。`action` 为 `reject` 的请求没有连接任何地方。快照顶层 `routeID` 用于所选线路与运行归属，`selection` 是最近确认生效的选择，`routeIDs` 是生效配置会用到的线路，三者都不代表自动选路后的每条业务路径；切换之后，旧连接的行仍写着它实际使用的线路；`metrics.routes` 分别描述本地组件、健康检测和已确认的 UDP/IP 能力。

同一 runID 内对累计量按单调时间差分，约一秒采样，保留最近 60 秒曲线。KB/MB 为十进制。恢复暂停、唤醒、网络路径变更、失去快照或跨实例时不跨断档计算。客户端重启才重置进程累计值，关掉窗口不清零。选中项由 runID 与 tunnelID 共同标识。

**事件。** 按监管者、事件序号及请求标识关联 UTC 时间和本地事件，不抓取远端日志。事件游标落后要报告缺口，入口通道背压跳过的事件有汇总。磁盘回放不能倒退游标或覆盖新事件，突发中断可能丢失最后一批。结构化文件不能替代原始文本日志。见[事件记录](../hosts/supervisor/src/journal.rs)和[活动状态](../apps/macos/Sources/Wataru/Activity/ActivityStore.swift)。

[偏好](../apps/macos/Sources/Wataru/Platform/Preferences.swift) 使用本机登录项和通知能力，仅主动开启时申请；菜单栏和窗口共用动作。复制配置区分固定配置、动态分配和实际绑定，通配地址转本机回环，IPv6 带方括号。固定映射只复制本地地址，不生成代理 URL、环境变量或命令。代理命令仅复制、不执行。脱敏报告和事件摘要只组合允许的字段，不直接复制目标、文件路径、完整错误或正文。

## 内置 UU 连接

[uu.rs](../hosts/transports/src/uu.rs) 是唯一使用 `uu-client` [机器接口](../transports/uu/docs/configuration.md#机器接口)的模块，双方以接口版本号确认兼容。组件由应用提供，只收到设备 ID、出口端点和自己的状态目录；环境变量只有 `PATH` 和 `LANG`，不含隧道凭据、证书路径或固定目标。

- **启动**：[线路池](../hosts/transports/src/pool.rs)按线路独立管理 `uu-client run` 与 `cloudflared access tcp`，取得实际绑定的回环地址后发送给入口，切换时怎样共享和停止见[组件的生命周期](transports.md#组件的生命周期)。通用 TCP 没有辅助进程。同一 UU 授权目录只能启动一个设备会话。
- **恢复**：UU 会话断开由组件自己重连；辅助进程退出后单独退避重启并更新端点，不因此重启本地入口。入口进程退出由监管者重拉，已有业务不重放。
- **停止**：监管者要求入口与本次拥有的传输组件退出，清理 PID 文件后再应答。不能确认组件已全部退出时，以结果未知的错误应答并指出线路，不当作已经停止；取消启动也要等到这个结论。UU 组件凭标准输入、cloudflared 守卫凭私有通道识别监管进程退出。外部转发器或共享连接器始终由原程序管理。
- **状态**：仅描述所选 UU 的实际会话。会话正常时仍可能有最近一次目标失败，流数已满也会报告繁忙。不得把它套到其他候选上。另见[线路状态](transports.md#状态和恢复)。

失败类别以[组件错误](../transports/uu/crates/uu-client/src/error.rs)和[内核映射](../hosts/transports/src/uu.rs)为准。界面对它们的说明集中在 [UUProblem.swift](../apps/macos/Sources/Wataru/Diagnostics/UUProblem.swift)。二维码只在内存中从组件传到界面，不写入事件、日志或配置。取消登录要等组件退出并释放登录锁后才应答。账号命令的期限由 `uu.rs` 执行，计入 Mac 睡眠的时间：登录超过期限返回 `ERR_UU_LOGIN_TIMEOUT`，读取设备超过期限返回 `ERR_UU_SERVICE_UNREACHABLE`。Swift 端的期限更长且不计睡眠，只用于适配器没有应答的情况。

## 系统扩展

[三个 Provider](../apps/macos/docs/extensions.md) 只主动连接监管者发布的 `127.0.0.1:bridgePort`。本机握手与 Linux 出口分别认证，不共用身份或协议：

1. [监管者](../hosts/supervisor/src/session.rs)仅为需要扩展的会话生成[独立临时身份](../core/crates/tls/src/bridge.rs)。`certificate` 是完整叶证书 DER、`token` 是另行随机生成的 32 字节，均用标准 Base64 写入私有快照与 Provider 配置。P-256 私钥只在监管者与受管入口的内存中，经父子通道交接；不在用户配置、恢复记录、控制快照或线路助手中。
2. 连接只允许 TLS 1.3、`TLS_CHACHA20_POLY1305_SHA256`、ALPN `wataru/local-1`。扩展[禁用会话恢复并核对本代证书](../apps/macos/Extensions/BridgeTLS.swift)，只在这次验证中指定信任锚，验证服务器身份 `127.0.0.1`，不得从网络获取证书或改动系统信任。有效期从生成前一天至生成后 365 天；长期连续运行到期须停止并重新启动服务以建立新身份。
3. TLS 校验通过后，扩展单独发送 32 个原始令牌字节。入口只在令牌正确且未夹带请求时应答单字节 `00`。无效令牌或同批提前请求得到 `01` 后关闭，令牌截断则直接关闭。只允许在收到单独的 `00` 后发送目标、应用标识或 DNS 查询。不要把令牌放进业务 JSON、日志或连接事件。

认证后每条连接以一行 UTF-8 JSON + LF 开始。请求为 `{kind,host?,port?,domain?,app?,protocol?,query?}`，其中 host 是目标端点，domain 是该流可靠的目标名称。应答为 `{ok:true,...}` 或 `{ok:false,code}` 加 LF。规则拒绝的目标以 `ERR_POLICY_REJECT` 应答。扩展在成功前不发送后续数据，撤销则关闭通道。

| kind | 成功后的方向和边界 |
|---|---|
| probe | 只检查本机桥能否认证和应答，不证明已到达出口 |
| tcp | 一条 TCP 流。沿用[DATA/END](../core/docs/tcp.md#帧与应用字节流)，类型 0/1，uint16BE 长度，DATA 为 1 至 16384 字节，END 必须为空。各方向独立结束，不依赖 TLS 半关闭，本机不发心跳 |
| udp | 每个目标一条连接。双向 uint16BE 长度 + 数据报，保留零长度包 |
| ip | 每个 IP 会话一条连接。应答包含 mtu、includedRoutes、excludedRoutes 和 dnsServers，随后双向 uint16BE 长度 + 原始 IP 包 |
| routes | 仅在已有 IP 会话时订阅。确认后发送首份和变更后的完整路由投影，每行一份，失联时重新建链 |
| dns | 每个查询一条连接。protocol 为 tcp 或 udp，query 为无长度前缀的 base64。响应 direct:true 由 Provider 直发原解析器，或 answer 为出口回复的 base64；任何错误不得解释为直连许可 |

监管者经私有通道向入口更新组件就绪、实际拨号端口和 远端 IP 隧道防环地址。同一监管者重启入口时保留桥端口、证书与令牌，监管者换代必须全部重新核对。核心实现：[本机桥](../core/crates/client/src/bridge.rs)、[路由订阅](../core/crates/client/src/ip_routes.rs)、[客户端监管](../hosts/supervisor/src/session.rs)。
