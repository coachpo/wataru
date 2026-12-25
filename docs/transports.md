# 出口与传输线路

> **读取时机**：改动 UU 或 Cloudflare 组件监管、Access 或外层端点发现之前
> **适用路径**：`core/crates/transports/**`、`apps/macos/Sources/TwinFerry/Model/AccessLogin.swift`、`packaging/linux/manager/src/cloudflared.rs`、`packaging/linux/manager/src/service.rs`、`packaging/linux/manager/src/uu.rs`、`packaging/linux/manager/src/worker.rs`

出口代表一套 TLS 服务器身份、可信 CA 和独立客户端凭据。线路决定**如何到达这个出口**。只有确实指向同一出口、使用相同身份的线路才作为彼此的备用。若不同本地代理端口必须各自固定线路，请按[多入口管理](../apps/macos/docs/operations.md#管理多个入口)分别设置。

| 线路 | Mac 端填写 | 远端准备 |
|---|---|---|
| UU 远程 · 内置 | 扫码登录、选择被控设备，填写从该设备可达的出口地址 | 保持兼容的端口映射服务在线；自建 Linux 主机用 `twinferry setup --uu`，再用 `twinferry uu login` 扫码 |
| UU 远程 · 外部 | 官方 UU Remote 等已有映射在 Mac 上的地址和端口 | 确认该映射指向出口服务 |
| Cloudflare · 内置 | Tunnel 应用的完整主机名，例如 `exit.example.com` | 将该主机名指向 **TCP** 服务 `tcp://127.0.0.1:57723`，为专属连接器配置 `twinferry setup --cloudflare-token /absolute/path/connector.token` |
| Cloudflare · 外部 | 独立 cloudflared 建立的本地映射地址和端口 | 保留已有 Tunnel 与连接器，核对源站端口 |
| 通用 TCP | Mac 实际可连接的主机与端口，可以是已有映射的本机端点 | 确保出口监听地址从这条线路可达；外部映射由原管理程序维护 |

外部客户端和通用 TCP 都只提供拨号点。双渡不会替它们登录、启动、停止或修改映射；不能从通用 TCP 地址推断提供方、设备或 Tunnel 主机名。这里的「就绪」只表示已有可用的拨号参数，须用业务连接证明映射有效。

只替换一种方式可「编辑线路」。要保留两套参数，用「添加线路」并分别命名。启用锁定后只运行所选线路；自动策略可能同时拉起同一出口的多个组件。外部映射没有可供双渡核实的设备身份，同一设备的内外部 UU 请按[单独切换步骤](../apps/macos/docs/migration.md#同一入口保留两条-uu-线路)操作。

本地代理端口供 Mac 上的应用连接，外部映射端口供双渡拨号，设备端出口端口由 `twinferry-server` 监听。固定映射中的 `127.0.0.1:8080` 则是 Linux 上的**业务目标**。Linux 初始化、独立启停与升级见[出口管理](linux.md)。

## UU 远程

若被控设备是运行官方 UU Remote 的 Mac，填写该设备上原端口映射的**目标**，不要把本地映射端口、应用代理端口或 Linux 示例端口当作目标。设备在线不代表已协商好数据通道；请分别核对会话、TCP 映射、TLS、认证和业务响应。协商失败可能是对端应答格式、ICE 或连接条件导致，不能仅凭错误码判断 UDP 被阻断。需要恢复原映射时先停止内置会话，再在官方客户端打开映射。见[官方 macOS 被控端验收](../transports/uu/docs/official-macos.md)。

Mac 内置 `uu-client`。若被控端为自建 Linux 主机，运行 `uu-host`，两端使用同一 UU 账号。内置授权在[所属入口目录](control.md#配置)下的 `uu/` 中，与出口身份分开。同一授权目录一次只连接一台设备，优先使用当前选中的 UU 线路。即使是不同入口或官方客户端，同一个 `uu-host` 仍只接受一个主控端：已有会话时请继续使用现有映射，或在原客户端主动断开后再用内置客户端连接。P2P 或 TURN 以实际会话报告为准，不表示最终业务是 TCP 还是 UDP。

设备离线、设备被占用、登录过期、会话中断和设备侧拒绝 TCP 连接是不同的故障。先查看主控的登录、设备、会话及映射诊断，自建 Linux 主机还可用 `twinferry uu status`，再检查设备侧出口端口是否可达。已授权的 UU 主控端还能独立映射被控设备可达的其他 TCP 目标；出口的 `--allow-target` 仅限制经过内层隧道的 TCP 请求。详见[UU 主控端](../transports/uu/docs/configuration.md#uu-client)和[传输契约](../transports/uu/docs/transport-contract.md)。

## Cloudflare 与 Access

1. 在已有 Tunnel 上配置 [Published application](https://developers.cloudflare.com/tunnel/concepts/routing/) 的 TCP 服务。填写实际发布的主机名，它与出口证书名相互独立。不要填隧道 ID、带端口的地址或 URL。国际化域名使用 Punycode。
2. 如果应用启用了 [Access](https://developers.cloudflare.com/cloudflare-one/access-controls/applications/non-http/cloudflared-authentication/arbitrary-tcp/)，在 Mac 线路表单点击「在浏览器中登录 Access…」，在默认浏览器中完成验证。授权过期时用同一操作重新登录，然后检查链路。连接时组件也可能提示登录。不要将一次性链接粘贴到日志或故障报告。
3. 内置组件在[所属入口目录](control.md#配置)下使用独立的 `cloudflare/`，不借用外部 cloudflared 的会话。Access 会话、Linux 的[连接器令牌](https://developers.cloudflare.com/tunnel/reference/run-parameters/)和内层客户端凭据不能互换。两个进程都识别的 `TUNNEL_TOKEN`、`TUNNEL_TOKEN_FILE` 不会透传给内置 cloudflared。
4. 已有共享连接器保持原管理方式。不要再用同一令牌启动专属实例。已有本机转发端口请选「Cloudflare → 外部客户端」，Access 到期时使用原客户端重新认证。

在主入口使用系统代理、透明代理或远端 IP 隧道时，浏览器访问 Access 登录页可能依赖尚未认证的线路。主入口提示「暂停接管并登录」时，先暂停敏感操作并核对主机名。**暂停期间其他应用可能直接访问目标，现有连接可能中断。** 不希望暂停时可取消确认；双渡不会添加同域直连规则。附加入口不控制系统接管，若其登录受阻，先在主入口核对网络设置。工作区级本地 TUN 不使用此暂停流程，须先停止接管再登录。

接受暂停后，无论验证完成、失败或取消，双渡都会重新核对后台归属和监听，再尝试恢复接管。请保持控制台运行并允许必要的系统授权；不要在此期间切换 VPN、DNS 或其他代理。后台或系统设置已改变、恢复失败时，请检查主入口「设置 → 入口」并按提示重试，确认接管状态后重新检查链路。登录成功不代表出口可用。

内置模式使用固定版本的[官方 cloudflared](runtime.md) 建立 `access tcp` 监听。端口由系统分配，应用只认自有子进程实际持有的回环监听，不根据日志猜测，也不会为确认监听而提前发起 Access 登录。该 TCP 服务由 WebSocket 承载；[Cloudflare 的路由说明](https://developers.cloudflare.com/tunnel/concepts/routing/)对长连接另有建议。内层心跳不能保证平台一直保留连接。

## 状态和恢复

- **本地**：`starting` 启动中，`ready` 表示已有拨号地址，`backoff` 表示组件退出后等待重启，`failed` 表示配置或资源冲突，`stopped` 表示未运行。通用 TCP 不启动任何外部程序，地址配置就绪不代表端口可用。
- **传输**：UU 报告登录与会话状态。组件启动代次与 UU 会话代次分开；单纯重连不代表组件重启。Cloudflare 只显示能确认的浏览器提示、拒绝或连接错误；没有提示不等于已通过 Access。若无法打开浏览器，请检查默认浏览器设置。若持续无法连接，核对主机名、Access 策略、Linux 连接器状态和源站端口。
- **出口**：在本地地址可用后，还要区分 TLS 身份、隧道认证、目标拨号与应用响应。证书错误应核对预期服务器名和 CA，不能绕过验证。旧 TCP 出口未提供 UDP 或 IP 能力时要先升级出口并开启相应能力；详见[Linux IP 出口](linux-tun.md)。
- **切换**：自动选路只在允许的出口和线路内影响新连接。手动锁定后不会找其他线路代替。会话断开由 UU 组件自身恢复，辅助进程退出由监管者单独退避重启。自动重启不更换本地代理入口，也不会恢复已断开的业务连接或重放数据。手工变更运行配置可能重启服务并中断既有连接。
- **异常退出**：Cloudflare 的守卫被强制结束时，监管者只回收本代专属进程组，确认回收后才安排重启。停止外部共享连接器不在它的职责范围内。
- **防止回环**：准备远端 IP 隧道路由时核对通用 TCP 地址、UU 会话报告以及 Cloudflare 主机名和可观测的活动 WebSocket 对端。Mac 仅按受管进程 PID 查询 TCP 套接字。切网重采期间保留当前排除项，按网络代次统一替换；单个组件采样失败时保留其上次有效结果。地址集只用于内部路由控制；动态端点和共享 IP 不能据此推断为某个网站或应用。
- **本地 TUN**：只选择已受管的普通代理监听，不选择辅助程序的映射端口。按[租约与外层排除](local-tun.md#运行和释放)核验来源与监听归属，动态上游不得用静态地址猜测。

## 离线验证

在[隔离测试环境](../CONTRIBUTING.md#验证命令)中执行 `bin/test-core -p twinferry-transports -p twinferry-supervisor`，覆盖模拟 Access 登录和重新认证提示、子进程归属、取消、异常退出与独立恢复。监管测试经实际控制通道核对检查进度、错误码、故障阶段和事件记录，不访问真实账号。

[网络工作流](../.github/workflows/networking.yml)的 Cloudflare 步骤使用专属 `--network none` 容器和仅容器内信任的临时证书。容器的 hosts 须把 `edge.twinferry.test` 和 `only-at-exit.test` 指向 `127.0.0.1`。按该步骤准备依赖、内核构建产物、证书和网络空间后，在容器里运行：

```bash
python3 -IB tests/integration/cloudflare.py --core /bin-test/twinferry-core \
  --cloudflared /helpers/cloudflared --tun-helper /tmp/twinferry-tun \
  --edge-certificate /etc/ssl/certs/twinferry-edge.pem --edge-key /tmp/edge.key
```

该[检查](../tests/integration/cloudflare.py)运行真实 cloudflared 客户端，**只用本地 WSS 转发点代替云端边缘和连接器**。它核验错误凭据、切网期间的 TCP 半关闭和双栈 UDP，再让 QUIC 双端分别经过 UDP 会话和 Linux TUN 上的 IP 会话。五个参数都是必需的，容器须具备 `/dev/net/tun`、`NET_ADMIN` 和双栈转发。不能据此推断公网 Tunnel、真实 Access 登录、跨网络稳定性或 Apple 系统扩展已经可用。
