# 配置与运行

## 本地文件

配置文件使用 TOML，相对路径以配置文件所在目录为基准。两端通过 Unix socket 访问本地身份提供者（Provider）。参考[客户端示例](../examples/client.toml)和[主机示例](../examples/host.toml)填写各自的授权配置。提供者路径和状态路径应放在当前用户管理的可信目录，不复用其他应用的数据目录、账号文件、终端环境或其他用户状态。

| 字段 | 契约 |
| --- | --- |
| `identity.profile` | 非空本地身份配置名，不是认证凭据。 |
| `identity.provider` | 可信本地授权提供者的 Unix socket。其职责见[接口](../crates/uu-identity/README.md)。 |
| `session.device` | 仅客户端，必填。当前配置一次选择一台主机。 |
| `session.signaling_ca` | 可选 WSS 信任根 PEM；未指定使用 WebPKI 根。 |
| `session.turn_ca` | 可选 TURN/TLS 信任根 PEM，与 WSS 和项目内层 TLS 分离。 |
| `session.loopback_only` | 默认 false。隔离测试设为 true，仅允许回环 WSS 地址、ICE 服务和候选；测试还要使用独立网络空间。 |
| `[[mapping]]` | 仅客户端，可重复。每项含 `listen`（回环 IP:端口）和 `service`。端口 0 由系统分配，重新配对后可能变化；用 `status` 查询。 |
| `[services.<名称>]` | 仅主机，至少一项。每项含一个 `target`，必须是带非零端口的回环 IP。名称只用 ASCII 字母、数字、点、下划线和短横线，1–128 字节。 |

客户端与主机不接受对方角色的配置。IPv6 地址加方括号，如 `[::1]:39821`。同一台机器上的多条规则不能使用相同的非零监听地址。业务目标只写在主机配置或 simple-tunnel 的 OPEN 内；外层只允许已配置的服务名。

### 连接参数

以下是默认值。所有字段均为可选项，数值必须为正：

```toml
[limits]
max_streams = 128
window_bytes = 262144
connect_timeout_ms = 12000
stall_timeout_ms = 300000
```

分别是每会话流数、每流每方向接收额度、OPEN/拨号等待期限、写入/确认/半关闭无进展期限。信令意外断开时，最后一项还限定旧会话总排空时间。它不限制健康双向空闲流的存活时间。不能将其等同于业务服务的请求超时。

## 命令

以下以 `uu-client` 为例，主机换成 `uu-host` 和对应配置文件。除本地校验、版本与帮助外，使用前需有获准的提供者；本仓库不提供真实网易账号登录。

```sh
uu-client --help
uu-client version
uu-client check-config --config client.toml
uu-client login --config client.toml
uu-client devices --config client.toml
uu-client run --config client.toml
# 在另一终端执行：
uu-client status --config client.toml
```

`login` 显式请求提供者完成首次或重新授权。长期进程不会自行打开登录窗口。先在主机启动 `uu-host run`，再由客户端选择已获准的设备。每个实例前台运行，SIGINT 或 SIGTERM 停止；不会自动修改系统服务、登录项或网络设置。

每个配置旁有只读状态接口 `<配置文件>.status.sock` 和实例锁 `<配置文件>.status.lock`。需要可写目录和足够短的 Unix 路径。命令不会抢占活动实例，也不删除不识别的 socket。正常退出后清理这两个文件。若配置路径发生变化，应先停旧进程，不按新路径接管。

## 状态判读

`status` 对运行实例返回一条 JSON；未运行时尝试读取提供者的身份状态。若提供者也不可用，命令会报告错误而不是伪造在线结果。

| 字段 | 说明 |
| --- | --- |
| `role`, `generation` | 角色与本进程中的会话代次。进程重启后重新计数。 |
| `identity` | 尚未确认、已取得本次授权或需要重新授权。 |
| `signaling` | `offline`、`pairing`、`online`。等待期间不等同于已配对。 |
| `session` | `starting`、`authorizing`、`waiting_login`、`waiting_peer`、`negotiating`、`connected`、`draining`、`closing`、`reconnecting` 或 `stopped`。 |
| `listeners` | 客户端按规则次序列出的实际监听地址；主机不监听业务端口。 |
| `route` | `unknown`、`p2p`、`relay`，依据 ICE 选中候选，不推断节点归属。 |
| `streams` | connecting、active、draining 为瞬时计数；opened、failed、bytes_sent、bytes_received 为本进程累计；last_failure 为最近流错误类别。 |
| `error` | 最近一次会话错误；新会话接通后清空。没有原始票据、SDP 和业务正文。 |

`connected` 仅证明两端映射会话建立，不证明业务服务成功。固定服务不存在或拒绝时检查主机服务名、目标监听、内层证书及认证。看到 `waiting_login` 时通过提供者恢复授权；看到 `reconnecting` 时等待新一代就绪后重新发起业务请求。旧 TCP 不迁移，不自动重放。
