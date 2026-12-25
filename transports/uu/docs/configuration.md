# 命令、状态和可选配置

> **读取时机**：改动设备身份、授权状态、本机监听和主控机器接口之前
> **适用路径**：`transports/uu/crates/uu-identity/src/**`、`transports/uu/crates/uu-client/src/**`、`transports/uu/crates/uu-host/src/**`、`transports/uu/crates/uu-runtime/src/**`

正式包不要求 TOML；启动时不搜索工作目录，也不导入其他应用的账号。[uu-host](#uu-host) 运行在 Linux，不设置映射规则；[uu-client](#uu-client) 运行在 Mac，每个进程固定一个设备和一个目标。

## uu-host

| 命令 | 行为 |
| --- | --- |
| `uu-host` | 前台运行。若本地没有有效授权，先在控制终端显示登录二维码，确认后自动上线。 |
| `uu-host login` | 单独登记、登录或重新授权，返回 `{"state":"authorized"}` 后退出。支持带 PTY 的 SSH。 |
| `uu-host run` | 无需终端，未授权时等待另一个终端执行 `login`，不会自动扫码。 |
| `uu-host status` | 读取本地授权和运行状态，不向服务端请求。 |
| `uu-host devices` | 联网查询本账号绑定和共享的其他设备：ID 和在线状态，不含本机。 |
| `uu-host check-config` | 检查应用和本地配置，不登记、不建房、不监听。 |
| `uu-host version` | 查看版本。 |

命令可显式指定 `--config PATH`。进程以前台方式运行，SIGTERM 或 Ctrl-C 停止，不自动安装系统服务。SSH 断开后如需继续运行，请使用已有的进程管理器。

### 身份和状态

使用绝对路径 `$XDG_STATE_HOME/uu-transport/`，否则使用 `$HOME/.local/state/uu-transport/`。两者都不可用时拒绝操作。默认目录为用户独占，程序创建时设为 0700。授权文件 `host.account.json` 和登录、写入锁文件为 0600。授权中有明文账号令牌、设备标识及 CSRF，不能上传、复制到另一设备或随程序打包。

状态接口位于账号文件旁，文件名附加 `.status.sock`。同一状态文件只能运行一个实例。不要在运行时手动删除锁或套接字。重新登录和重启均须使用相同系统用户、环境和状态目录。

- `stopped`：未发现运行实例；`identity` 表示已保存的授权状态。
- `waiting_login`：没有有效授权。在另一终端执行 `uu-host login`。
- `waiting_peer` 且 `signaling=online`：已上线，等待从官方客户端打开端口映射。仅看到设备在线不代表已经建立映射。
- `negotiating`：正在建立数据通道。`connected`：可接收映射请求；`route` 为 `p2p` 或 `relay`。单条规则仍可能因目标拒连而失败。
- `draining`：信令中断，拒绝新连接并限时排空；`reconnecting`：等待新房间。检查 `error` 及 `streams.last_failure`。

设备首次登记上报安装标识、设备名和系统摘要，详见[身份层](../crates/uu-identity/README.md)。授权有效时重启无需扫码。账号失效时保留登记，执行 `login` 恢复。

### 设备卡片

登录成功后，主机尝试上传[固定提示图](../crates/uu-identity/assets/port-mapping.png)。已有授权的主机无需重扫：每次成功建房后，会在等待连接的同时检查是否需要补传。图片同步失败不阻塞配对和 TCP 转发。

账号文件旁的 `.card.sha256` 保存安装、设备、账号和图片的联合摘要，兼作同步锁。同一账号重扫或重启不重复上传。不要在运行时删除该文件。详见[同步协议](../crates/uu-identity/README.md#主机设备卡片)。

### 可选设置

所有文件路径相对于配置文件。未知字段会报错，特别是旧的 `services`、`mapping` 和 `identity.provider`，以免把受限服务表误认为仍然有效。**本版本允许主控端自由指定目标，不提供白名单模式。**

字段和校验分别以[主机配置](../crates/uu-runtime/src/config.rs)、[身份选项](../crates/uu-identity/src/application.rs)和[映射限制](../crates/uu-mapping/src/lib.rs)为准。非默认 profile 需要独立的状态文件，设备名在首次登记时确定。HTTPS、WSS 和 TURN/TLS 的信任根分开配置。`UU_SIGN_KEY` 非空时优先于配置覆盖及打包值；正式包不能重定向服务源。[回环示例](../examples/direct-host.toml)只用于隔离测试。

并发流数、每流待写入目标的缓存、目标拨号期限和停滞期限是不同的限制。后者也影响失去信令后的排空。缓存上限不代表进程总内存，不能替代[协商流控](transport-contract.md#twinferry-可选的上传流控)。

## uu-client

| 命令 | 行为 |
| --- | --- |
| `uu-client login` | 在终端显示二维码，扫码确认后保存授权。首次使用时先登记本机。不会替换仍然有效的授权，直到新的登录成功。 |
| `uu-client devices` | 联网查询同一账号下的其他设备：ID、名称（账号中有登记时）和是否在线。 |
| `uu-client run --device <ID>` | 保持到该设备的会话，并转发本地连接。不会自动扫码，未授权时等待 `login`。 |
| `uu-client logout` | 删除本机保存的授权。使用这份授权的会话随即断开。设备登记保留在账号中，不影响官方客户端和其他设备。 |
| `uu-client status` | 有运行实例时返回它的状态，否则返回已保存的授权状态；`identity` 始终取自本机保存的授权。不联网。 |
| `uu-client version` | 查看版本。加 `--json` 时返回 `name`、`version`、`control`（机器接口版本）、`application`（`service` 或 `loopback`）、`os` 和 `arch`。 |

`run` 以设备 ID 而非显示名称确定主机。目标从 Linux 侧解析、拨号；监听只接受本机回环，端口为 0 时读取实际绑定结果。`--avoid-port` 给后续监听保留端口，`--half-close-timeout` 控制本地关闭写方向后的空闲期限。语法和默认值见[主控命令](../crates/uu-client/src/cli.rs)，使用示例见[快速开始](../README.md#使用)。

所有命令都可以指定 `--state-dir <绝对路径>`。默认目录与 `uu-host` 相同，授权文件是 `client.account.json`，权限和保管要求也相同。同一状态目录只能有一个 `run`，登录也不能同时进行两次。Ctrl-C 或 SIGTERM 停止，通常在一秒内、最多四秒结束会话。

### 状态

状态快照的 `channels` 是这次主控协商的证据。依次核对 `stage`、CONTROL 和 FILE 的 DCEP 确认、CONTROL 初始化和 Echo、`syn_written`（已成功交给数据通道）、`ack_received`（识别到确认帧，不表示关联成功）。未识别的外壳、非映射消息、DATA_ACK、未知类型和解码错误分开统计。`last_ack_keys` 只提供编码类型，不含任何键值。

`streams.mapping` 按组件运行期累计，没有发生映射事件时可省略。先看 `syn_queued`、`ack_matched`、`ack_rejected`、`ack_unmatched`、`malformed`。区分入队前等待、已提交但未取得匹配应答、被控端明确报告超时。未匹配的正应答不增加 `opened`；只有一个已提交待建流时，`unmatched_fields` 记录各位置差异次数，仅供诊断。没有待建流时的迟到帧单独计数。结合 `target_state` 和 `last_target_failure` 判断最近目标，而不是把历史取消或重连前的错误当成本次失败。最后仍需验证 TLS、认证和应用响应。

没有运行实例时，`status` 只报告角色、`session=stopped` 与本地授权状态。有实例时，`identity` 仍以本地保存的授权为准，运行实例对登录和退出的观察可能稍后更新。完整输出见[状态结构](../crates/uu-client/src/state.rs)和[命令处理](../crates/uu-client/src/cli.rs)。

- 监听端口在进程期间保持不变；会话可以在其后更换，代次递增。实际 ICE 候选决定 P2P 或中继；设备在线、会话已连、目标接受 TCP、目标业务成功互不等价。未得到在线状态时不能显示离线。
- 目标忙可能来自主机拒绝或本机排队超时。重试时间是 Unix 毫秒。按[错误码](../crates/uu-client/src/error.rs)区分未登录、设备不可用、协商失败、登录失败和本机配置错误；说明文字只供人阅读。
- 连接计数中，`credited` 表示协商上传额度的流数，`unconfirmed_bytes` 是目标正常关闭时交叉在途的上行字节，不是请求失败数。

### 机器接口

加 `--json` 后，标准输出每行一个 JSON 对象，诊断文字只写标准错误。供启动它的程序使用：

- `run` 输出 `{"event":"state","asked":N,"state":{…}}`，状态变化时立即输出，仅连接计数变化时每秒至多一次。向标准输入写一行即索取当前状态，`asked` 是已应答的行数，因此可以判断一份状态是否晚于某次索取。
- 仅在管道或套接字上，`run --json` 的 `state.outside` 另含当前外层路由提示，格式为去重的字符串数组。包括 HTTPS 账号服务主机名或 IP，建房时的 WSS 候选主机，进入房间后替换为实际 WSS 对端 IP，另包含有效 STUN/TURN 服务器的主机及已选 ICE 对端 IP。只交给监管者用于防环；不含端口、URL 路径、认证参数或映射目标，普通状态查询和持久化日志不包含此字段。
- `login` 先输出 `{"event":"qr","width":W,"modules":"0101…"}`，`modules` 按行排列，`1` 为深色。随后是 `{"event":"progress","state":…}`：`waiting`、`scanned`、`expired`、`interrupted`（后两者之后会有新的二维码）和 `confirmed`。
- 其他命令和 `login` 成功时输出 `{"event":"result","data":{…}}`。命令失败时输出 `{"event":"error","code":…,"message":…}`，并以非零状态退出。命令行本身无法解析时（缺少必填参数或格式错误）只写标准错误，退出码为 2。
- 标准输入关闭时，`run` 正常停止，`login` 取消，因此调用方意外退出不会留下进程。

二维码内容等同于一次登录机会。`login --json` 只把它写入管道或套接字，标准输出是文件或终端时拒绝执行。状态和其他事件不含账号令牌、二维码、信令或房间票据。

外层路由提示不是 UDP 流量清单。ICE 尚未选定时不知道未来对端，STUN/TURN 可能只提供域名。系统需要在隧道外完成引导解析，并随网络、房间和 ICE 路径变化重新计算排除路由；不能从这里推断用户业务域名、应用或连通性。

### 可选配置

正式包不需要配置文件。可选的 [TOML](../crates/uu-client/src/config.rs) 只设置身份、信任和会话环境，不保存设备选择和目标。仅在回环构建、给出 `--state-dir`、未显式给 `--config` 且状态目录中确有 `client.toml` 时，才自动读取该文件。显式状态目录用于该次运行的授权存放。
