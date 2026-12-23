# 配置与运行

## 本地文件

配置文件使用 TOML，相对路径以配置文件所在目录为基准。请使用当前用户独占、可写且持久化的目录，不复用其他应用的账号文件。

| 身份模式 | 配置项 | 示例 |
| --- | --- | --- |
| Direct（内置账号登录） | `[identity.direct]` | [回环客户端](../examples/direct-client.toml)、[回环主机](../examples/direct-host.toml) |
| Provider（本地身份提供者） | `identity.provider` | [客户端](../examples/client.toml)、[主机](../examples/host.toml) |

每个端点必须选择一种身份模式。两种模式使用不同的配对流程，失败时不会互相回退。

正式发行包内置[正式应用描述](../crates/uu-identity/src/netease.json)，无需设置 `UU_SIGN_KEY` 或 `identity.direct.sign_key`，也不接受 `identity.direct.api_base`。源码默认构建内置回环测试应用，不能登录网易。固定源构建支持[无配置登录](#固定源登录)，但启动映射需要[双端配置](#双端映射示例)。

| 字段 | 契约 |
| --- | --- |
| `identity.profile` | 非空本地身份配置名，不是认证凭据。 |
| `identity.direct.device_name` | 可选，首次登记时上报的设备名。缺省时用程序角色或产品名加安装标识前八位生成，不读取主机名。 |
| `identity.direct.state_file` | 默认角色可省略，其他 profile 必填。保存设备标识和账号授权。每个设备独占，不能提交、公开或跨设备复制。显式指定的路径不会自动合并默认账号。 |
| `identity.direct.api_base` | 仅回环测试包必填，使用回环 IP 的 HTTPS 源，不含路径、凭据、查询或片段；固定源构建必须省略。 |
| `identity.direct.api_ca` | 可选，HTTPS 根证书 PEM；指定时替代 WebPKI 根，独立于 WSS、TURN 和内层 TLS。若发行包已内置专用 HTTPS 根，不能再指定。正式发行包使用 WebPKI/系统信任根。 |
| `identity.direct.sign_key` | 仅有意覆盖应用默认签名值时设置；非空 `UU_SIGN_KEY` 优先于该字段，再回落到包内默认值。正常使用省略，也不需要设置环境变量。 |
| `identity.provider` | 仅 Provider 模式，指定可信本地授权服务的 Unix socket。 |
| `session.device` | 客户端 `run` / `check-config` 必填；登录及查询设备时可省略。一次选择一台主机。 |
| `session.signaling_ca` | 可选 WSS 信任根 PEM；未指定使用 WebPKI/系统信任根。 |
| `session.turn_ca` | 可选 TURN/TLS 信任根 PEM，与 WSS 和项目内层 TLS 分离。 |
| `session.loopback_only` | 默认 false。回环测试包的 Direct 模式必须为 true；限制 HTTPS、WSS、ICE 服务与候选为回环地址。隔离测试还需独立网络空间。 |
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

## 固定源登录

正式发行包允许直接使用当前用户的默认身份。首次登录时分别执行两端的 `login` 命令，用手机扫码并确认。源码默认回环包不能访问真实服务；离线复验请按[测试指南](testing.md#账号与信令联调)使用独立测试源。真实联调须由用户确认并参与。

```sh
# Linux：在 SSH 登录后的 UTF-8 终端运行；远程单命令可用 ssh -t 分配 PTY。
uu-host login
uu-host status

# macOS：在本机终端运行。
uu-client login
uu-client devices
```

`login`、`status` 和 `devices` 不带 `--config` 时只使用当前用户和角色的默认身份，不搜索当前目录的 TOML 或其他应用数据。首次登记前先持久化随机安装标识；获得设备 ID 后立即落盘。登记失败后手动重试沿用这些标识，二维码被取消不必重新登记。若服务端已登记但客户端未收到响应，不能保证服务端幂等。

首次登记提交名称、客户端/系统/机器标识和硬件摘要。Linux 尝试读取系统版本、CPU、主板、显卡 PCI 标识、可用物理接口的 MAC 和内存；macOS 用 `sysctl` 读取系统版本、CPU、机型和内存，显卡字段为 `["Apple"]`，MAC 为空。两端都使用标称尺寸 `1920x1080`，不探测屏幕或初始化显示服务。硬件摘要不写入授权文件。

扫码后，终端会提示在手机上确认。二维码过期、状态长轮询超时或暂时不可用时刷新二维码，不把“未确认”当成授权；只有确认后的兑换响应才会替换本地账号。已保存账号不会包含应用签名值。服务端返回 1120 或显式失效事件时进入需要重新登录状态，设备登记保留。

状态目录为绝对路径 `XDG_STATE_HOME` 下的 `uu-transport/`，未提供有效绝对路径时用 `~/.local/state/uu-transport/`。两者都不可用时拒绝操作，不回退到工作目录。目录由当前用户独占；程序创建时设为 0700，账号及锁文件为 0600。主机使用 `host.account.json`，客户端使用 `client.account.json`。重启服务和重新登录要使用相同系统用户及状态目录。授权过期后再次执行对应的 `login`。

## 设备卡片

Direct 模式下，`uu-host login` 保存授权后会尝试上传[固定提示图](../crates/uu-identity/assets/port-mapping.png)，将设备列表的卡片背景替换为「该设备仅支持端口映射」。这不会读取或修改系统壁纸，不采集桌面，也不需要配置图片路径。`uu-client`、Provider 模式和查询命令都不上传图片。

已有授权的主机在 `run` 建房后会检查同步记录。保留账号文件旁的 `<账号文件名>.card.sha256`（默认 `host.account.json.card.sha256`）后，同一安装、设备、账号和图片在重扫、重启和重新配对时无需重复上传。仅复制授权文件时会补传一次。

出现 `device card update failed` 时，下次登录或建房会再次尝试。单纯的上传失败不阻塞配对和转发；若账号服务明确返回 1120，则仍需重新登录。卡片的显示与刷新取决于官方客户端，不代表可以连接远程桌面。

## 双端映射示例

以下示例适用于固定源构建。使用默认角色名和空的 `[identity.direct]` 表，让 `run` 复用不带配置执行 `login` 时保存的授权。示例直接映射 TCP，不包含 simple-tunnel 的内层认证。

**Linux 主机：`host.toml`**。服务 `web` 只指向主机本地的 TCP 端口。

```toml
[identity]
profile = "host"

[identity.direct]

[services.web]
target = "127.0.0.1:8080"
```

**macOS 客户端：`client.toml`**。将 `HOST_DEVICE_ID` 替换为 `uu-client devices` 返回的在线主机 ID。客户端和主机的服务名必须一致。

```toml
[identity]
profile = "client"

[identity.direct]

[session]
device = "HOST_DEVICE_ID"

[[mapping]]
listen = "127.0.0.1:18080"
service = "web"
```

结合 [simple-tunnel](architecture.md#与-simple-tunnel-的关系) 使用时，主机改为 `[services.simple-tunnel]`、`target = "127.0.0.1:39821"`；客户端改为 `service = "simple-tunnel"`、`listen = "127.0.0.1:40512"`。不要照搬回环测试配置的 API 地址、独立状态文件或回环策略。

登录不会创建监听或选择目标。`run` 和 `check-config` 必须指定配置文件，并检查路由和所填的 WSS、TURN 信任文件。`login`、`devices` 和 `status` 不要求这些信任文件预先到位。

## 显式配置的命令

以下以 Direct 模式为例。使用正式包时，`login`、`devices` 和 `run` 会访问网易 UU 服务；真实联调前请按[测试指南](testing.md#真实-uu)确认操作范围。登录只需身份配置，不要求先知道目标设备或端口。已使用默认身份登录时，可跳过使用相同身份的 `login` 步骤。

```sh
# 在有 UTF-8 伪终端的 SSH 会话中执行；从另一台机器调用时用 ssh -t 分配 PTY。
uu-host login --config host.toml
uu-host check-config --config host.toml
uu-host run --config host.toml
```

`login` 将带静区的 Unicode 二维码及固定状态提示写到控制终端，不将二维码、链接或票据写到重定向的标准输出和标准错误。用等宽字体、浅色前景深色背景，增大终端宽度以避免自动折行。使用手机上的网易 UU 远程 App 扫码并确认；只有返回 `{"state":"authorized"}` 才算授权成功。无控制终端时在发出网络请求前失败。Ctrl-C 可取消登录。授权过期时用同一命令重新扫码，不需要先删除设备文件。

`run` 是前台进程，既不读终端，也不自动发起登录。需在 SSH 退出后持续运行时由已有的进程管理器启动，输入可接空设备；本程序不安装服务或设置开机自启。重启后保持相同状态文件、授权域和可用权限；授权仍有效时会直接申请新房间。另开终端执行 `uu-host status --config host.toml`。当 `signaling=online` 且 `session=waiting_peer` 时，已收到成功的房间上线确认，尚未建立数据通道。

在 macOS 客户端上：

```sh
uu-client --help
uu-client version
uu-client login --config client.toml
uu-client devices --config client.toml
# 把在线、已授权的主机 ID 写入 session.device，再检查完整规则。
uu-client check-config --config client.toml
uu-client run --config client.toml
# 在另一终端执行：
uu-client status --config client.toml
```

Direct 模式下，`devices` 列出本账号绑定和其他账号共享的设备。Provider 模式下，`login`、`devices` 和 `status` 都要显式传入 `--config`。授权交互和设备列表由[本地提供者](../crates/uu-identity/README.md#provider-模式)管理，不使用内置扫码流程。两种模式下都可以用 SIGINT 或 SIGTERM 停止 `run`。

每个配置旁有只读状态接口 `<配置文件>.status.sock` 和实例锁 `<配置文件>.status.lock`。需要可写目录和足够短的 Unix 路径。命令不会抢占活动实例，也不删除不识别的 socket。正常退出后清理这两个文件。若配置路径发生变化，应先停旧进程，不按新路径接管。

## 状态判读

不带配置的 `status` 只报告 `role` 与 `identity`，不推断常驻进程是否在线。指定 `--config` 才查询对应运行实例；未运行时读取本地授权快照或查询提供者。停机时的 `authorized` 只表示本地已有未过期的授权，不保证服务端仍接受，也不表示在线。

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

`connected` 仅证明两端映射会话建立，不证明业务服务成功。固定服务不存在或拒绝时检查主机服务名、目标监听、内层证书及认证。看到 `waiting_login` 时另开终端用相同配置执行 `login`；常驻进程会检查新授权并自动申请新房间。看到 `reconnecting` 时等待新一代就绪后重新发起业务请求。旧 TCP 不迁移，不自动重放。
