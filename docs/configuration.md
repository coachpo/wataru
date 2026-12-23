# Linux 命令和状态

正式包不要求 TOML；启动时不搜索工作目录，也不导入其他应用的账号。端口映射规则在 Mac 官方客户端中设置。

| 命令 | 行为 |
| --- | --- |
| `uu-host` | 前台运行。若本地没有有效授权，先在控制终端显示登录二维码，确认后自动上线。 |
| `uu-host login` | 单独登记、登录或重新授权，返回 `{"state":"authorized"}` 后退出。支持带 PTY 的 SSH。 |
| `uu-host run` | 无需终端，未授权时等待另一个终端执行 `login`，不会自动扫码。 |
| `uu-host status` | 读取本地授权和运行状态，不向服务端请求。 |
| `uu-host devices` | 联网查询本账号绑定和共享的设备 ID 及在线状态。 |
| `uu-host check-config` | 检查应用和本地配置，不登记、不建房、不监听。 |
| `uu-host version` | 查看版本。 |

命令可显式指定 `--config PATH`。进程以前台方式运行，SIGTERM 或 Ctrl-C 停止，不自动安装系统服务。SSH 断开后如需继续运行，请使用已有的进程管理器。

## 身份和状态

使用绝对路径 `$XDG_STATE_HOME/uu-transport/`，否则使用 `$HOME/.local/state/uu-transport/`。两者都不可用时拒绝操作。默认目录为用户独占，程序创建时设为 0700。授权文件 `host.account.json` 和登录、写入锁文件为 0600。授权中有明文账号令牌、设备标识及 CSRF，不能上传、复制到另一设备或随程序打包。

状态接口位于账号文件旁，文件名附加 `.status.sock`。同一状态文件只能运行一个实例。不要在运行时手动删除锁或套接字。重新登录和重启均须使用相同系统用户、环境和状态目录。

- `stopped`：未发现运行实例；`identity` 表示已保存的授权状态。
- `waiting_login`：没有有效授权。在另一终端执行 `uu-host login`。
- `waiting_peer` 且 `signaling=online`：已上线，等待从官方客户端打开端口映射。仅看到设备在线不代表已经建立映射。
- `negotiating`：正在建立数据通道。`connected`：可接收映射请求；`route` 为 `p2p` 或 `relay`。单条规则仍可能因目标拒连而失败。
- `draining`：信令中断，拒绝新连接并限时排空；`reconnecting`：等待新房间。检查 `error` 及 `streams.last_failure`。

设备首次登记上报安装标识、设备名和系统摘要，详见[身份层](../crates/uu-identity/README.md)。授权有效时重启无需扫码。账号失效时保留登记，执行 `login` 恢复。

## 设备卡片

登录成功后，主机尝试上传[固定提示图](../crates/uu-identity/assets/port-mapping.png)。已有授权的主机无需重扫：每次成功建房后，会在等待连接的同时检查是否需要补传。图片同步失败不阻塞配对和 TCP 转发。

账号文件旁的 `.card.sha256` 保存安装、设备、账号和图片的联合摘要，兼作同步锁。同一账号重扫或重启不重复上传。不要在运行时删除该文件。详见[同步协议](../crates/uu-identity/README.md#主机设备卡片)。

## 可选设置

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
