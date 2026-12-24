# 命令、状态和可选配置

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

| TOML 字段 | 说明 |
| --- | --- |
| `identity.profile` | 默认 `host`，非默认配置名需要独立的状态文件。 |
| `identity.direct.state_file` | 指定其他账号文件时，使用独占、持久化的私有路径。 |
| `identity.direct.device_name` | 可选的首次登记名称，默认 `uu-host-` 加安装标识前八位。 |
| `identity.direct.api_ca`、`session.signaling_ca`、`session.turn_ca` | HTTPS、WSS 和 TURN/TLS 各自的 PEM 信任根，正常不填。 |
| `identity.direct.api_base`、`session.loopback_only` | [回环测试配置](../examples/direct-host.toml)限定本机 IP。固定源发行包禁止覆盖 API 地址。 |
| `identity.direct.sign_key` | 可选的应用签名参数；非空 `UU_SIGN_KEY` 优先于此字段，其次使用打包值。 |

下列设置为默认值，无需创建文件：

```toml
[limits]
max_streams = 128
buffer_bytes = 4194304
connect_timeout_ms = 10000
stall_timeout_ms = 300000
```

分别为单会话并发流数、每流待写入目标的缓存上限、目标拨号期限、写入停滞和信令丢失后的排空期限。上限不代表进程总内存。网络缓冲、协议队列和系统套接字还会占用额外空间。

## uu-client

| 命令 | 行为 |
| --- | --- |
| `uu-client login` | 在终端显示二维码，扫码确认后保存授权。首次使用时先登记本机。不会替换仍然有效的授权，直到新的登录成功。 |
| `uu-client devices` | 联网查询同一账号下的其他设备：ID、名称（账号中有登记时）和是否在线。 |
| `uu-client run --device <ID>` | 保持到该设备的会话，并转发本地连接。不会自动扫码，未授权时等待 `login`。 |
| `uu-client logout` | 删除本机保存的授权。使用这份授权的会话随即断开。设备登记保留在账号中，不影响官方客户端和其他设备。 |
| `uu-client status` | 有运行实例时返回它的状态，否则返回已保存的授权状态；`identity` 始终取自本机保存的授权。不联网。 |
| `uu-client version` | 查看版本。加 `--json` 时返回 `name`、`version`、`control`（机器接口版本）、`application`（`service` 或 `loopback`）、`os` 和 `arch`。 |

`run` 的选项：

| 选项 | 默认值 | 说明 |
| --- | --- | --- |
| `--device` | 必填 | `devices` 返回的稳定 ID，不是设备名称。 |
| `--target` | `127.0.0.1:57723` | 从 Linux 主机访问的目标，`主机:端口` 或 `[IPv6]:端口`，域名由主机解析。 |
| `--listen` | `127.0.0.1:0` | 本机监听地址，只接受回环地址。端口 0 由系统分配，实际地址见状态中的 `listen`。 |
| `--avoid-port` | 无 | 系统分配端口时避开的端口，供随后要占用它的调用方使用。 |
| `--half-close-timeout` | `300` | 应用关闭写方向后，允许连接空闲的秒数。原因见[传输契约](transport-contract.md#uu-client-的本地行为)。 |

所有命令都可以指定 `--state-dir <绝对路径>`。默认目录与 `uu-host` 相同，授权文件是 `client.account.json`，权限和保管要求也相同。同一状态目录只能有一个 `run`，登录也不能同时进行两次。Ctrl-C 或 SIGTERM 停止，通常在一秒内、最多四秒结束会话。

### 状态

`status` 和机器接口的 `state` 事件共有以下字段：

| 字段 | 含义 |
| --- | --- |
| `role`、`version`、`control` | 固定为 `client`、程序版本和机器接口版本。 |
| `listen` | 实际监听的本地地址，运行期间不变。能连接它不表示会话可用。 |
| `identity` | `authorized`、`login_required` 或 `expired`。 |
| `device`、`device_online` | 选定的设备 ID，以及账号服务最近一次报告的在线状态；尚不知道时为 `null`。 |
| `session` | `waiting_login`、`connecting`（启动后或离开 `waiting_login` 后尚未建立会话）、`connected` 或 `reconnecting`（会话中断，包括连接中更换登录）。 |
| `generation` | 启动以来建立的会话数，会话更换时加一。 |
| `route` | 由实际选中的 ICE 候选得出：`p2p`、`relay` 或 `unknown`。在会话建立时确定，更换会话后可能不同。 |
| `target`、`target_state` | 目标，以及主机在本次会话中最近一次应答：`unknown`、`accepted`、`refused`、`timeout`、`busy` 或 `failed`。`accepted` 只表示 TCP 已接通；`busy` 表示流数已满，由主机答复或本机排队到期得出。 |
| `error`、`retry_at` | 没有会话的原因（`code`、`message`），以及等待重试时的下次尝试时间（Unix 毫秒）。 |
| `streams` | 连接计数、双向字节数和最近一次失败的原因。`credited` 是已协商[上传流控](transport-contract.md#twinferry-可选的上传流控)的连接数，`unconfirmed_bytes` 是主控端在目标正常结束时遇到的交叉在途上行字节数，不是请求失败数。 |

错误码是稳定标识，`message` 只供人阅读：

| 错误码 | 含义 |
| --- | --- |
| `login_required` | 没有登录，或授权已经失效。 |
| `device_offline`、`device_missing` | 设备离线；设备不在这个账号的列表里。 |
| `device_unavailable` | 设备在线但没有接受会话，常见原因是正在服务另一个主控端、刚刚重启，或上一次会话还没有结束。 |
| `service_unreachable`、`service_rejected` | 无法连接账号或信令服务；服务拒绝了请求。 |
| `negotiation_failed`、`session_lost` | 未能建立数据通道；已建立的会话中断。 |
| `login_busy`、`login_timeout`、`cancelled` | 登录命令的结果：另一次登录正在进行、无人确认、调用方取消。 |
| `already_running`、`invalid_config`、`application`、`storage`、`io` | 命令无法执行或进程必须退出：实例重复、参数错误、内置应用不可用、状态文件异常、本机 I/O 失败。 |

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

正式包不需要配置文件。`--config PATH` 只接受 `[identity.direct]` 和 `[session]` 中的下列字段，含义与[主机的可选设置](#可选设置)相同：`api_ca`、`state_file`、`device_name`、`sign_key`、`signaling_ca`、`turn_ca`，以及仅供回环测试的 `api_base` 和 `loopback_only`。设备和目标属于每次运行的参数，写进配置会报错。`--loopback` 构建在没有 `--config` 时读取状态目录中的 `client.toml`，因此内置它的测试应用也能连接合成服务。
