# TwinFerry 架构

双渡把系统接管、目标识别、业务分流、线路选择、传输和出口拆开。一次请求可以被系统接管但仍走直连；也可以只在一个应用里配置手动代理，所有请求却都从出口发出。术语见[名词表](docs/glossary.md)。

## 部署单元与职责

| 入口 | 负责 | 不负责 |
|---|---|---|
| [macOS 应用和系统扩展](apps/macos/ARCHITECTURE.md) | 多入口配置、受限系统服务、进程归属、监听归属、接管和恢复；接收系统提供的流与 IP 包 | 不自行实现第二份分流引擎，不从共享 IP 还原应用或网址 |
| [代理内核](core/README.md) | 本地代理、固定 TCP、桌面监管、本机桥、端到端 TLS 和出口会话 | 不持有用户的系统代理恢复事务，不把传输进程存活当作目标可达 |
| [UU 工作区](transports/uu/README.md) | 可独立使用的主控端与被控端，通过 P2P 或中继承载有序的 TCP 字节 | 不处理内层身份，不把外层 WebRTC 的 UDP 当作业务数据报能力 |
| [GNU Linux 出口](docs/linux.md) | 组装和管理出口、UU、连接器及有界权限的 IP helper | 不接管已有外部组件或自动改变整机转发与防火墙 |
| [出口身份工具](packaging/linux/identity/Cargo.toml) | 为新身份目录签发 CA 和服务端证书，供出口管理器调用 | 不维护在线 CA，不负责客户端令牌和传输账号 |
| [本地 TUN](networking/local-tun/Cargo.toml) | 在普通用户会话中处理虚拟网卡 TCP 流，逐条选路后转交 SOCKS 或绑定物理接口直连 | 不管理系统路由，不读取隧道身份，不替代远端 IP 协议 |
| [规则解析器](networking/rule-import/Cargo.toml) | 把经确认的输入解析为规则及待映射名称 | 不访问 URL、加载外部路径、注册节点或决定本机入口 |
| [规则来源](networking/rule-sources/Cargo.toml) | 下载用户确认过的订阅，管理随包和更新后的推荐规则 | 不解析订阅内容、改变接管范围，也不在代理失败后改为直连 |

内核、[分流](networking/policy/)、[解析](networking/dns/)、[选路](networking/routing/)、本地 TUN、规则的解析与来源，以及 [Linux 管理命令](packaging/linux/manager/)编译为同一个可执行文件，按启动名称或第一个参数区分角色：应用内名为 `twinferry-core`，Linux 包内是 `twinferry` 和指向它的 `twinferry-server`。UU 组件与 cloudflared 始终是独立进程。

## 数据路径

[本地 TUN](docs/local-tun.md)在下图的手动代理入口之前工作：特权服务交付一张有界范围的网卡，用户态协议栈逐条询问[选路引擎](networking/local-tun/src/engine/mod.rs)，选择原代理入口、直连或拒绝。策略和应用归属处理不进入特权服务。[订阅与推荐](docs/rule-sources.md)更新规则而非网络权限。下图中 Packet Tunnel 仍只表示远端 IP 隧道。

```text
应用 ─┬─ SOCKS5、HTTP、CONNECT / 系统代理 ─┐
      ├─ 透明 TCP、UDP ─ 本机受管桥 ─────┤
      │                                ↓
      │               可得的应用、域名、IP → 策略 → 本机拨号
      │                                    └→ 出口身份 → 选线
      ├─ 固定 TCP ──────────────────────────────────────┤
      └─ 预先包含的 IP 路由 → Packet Tunnel → IP 会话 ─┤
                                                       ↓
                              UU / Cloudflare / 通用 TCP
                                                       ↓
                     出口 TLS 与认证 → 目标拨号、UDP 或 Linux TUN
```

- **接管与识别。** 系统代理只引导遵守代理设置的应用。透明代理按流处理，独立 DNS 代理按问题处理。[本机控制契约](docs/control.md)规定了身份、归属、取消和三个 Provider 的交接条件。可靠域名优先于单纯 IP 地理位置；解析器位置、引导解析、缓存隔离见 [DNS](docs/dns.md)。
- **策略与选路。** [networking/policy](networking/policy/) 和[离线库](rules/)给出业务动作及依据；[分流规则](docs/policy.md)约束显式覆盖、更新和路由投影。[networking/routing](networking/routing/)只在允许的身份与线路集合中选择路径。[健康、学习与切换](docs/routing.md)描述故障分层和只重试未交接建链的条件。
- **传输与出口。** [UU、Cloudflare 与通用 TCP](docs/transports.md)都只提供到出口的字节通路。内核在通路内独立验证 TLS 身份和客户端凭据。固定 TCP 目标始终在出口解析、拨号。透明 UDP 经 [v7](docs/packet.md) 传递单目标报文；Packet Tunnel 只把已进入接口的双栈 IP 包交给[真实 Linux TUN](docs/linux-tun.md)，不在 Mac 重新拨号。QUIC 是载荷，不是外层传输协议。

## 状态与演进

应用和 Linux 包自带内核、UU 组件与[锁定版本的 cloudflared](docs/runtime.md)，用户配置、授权、恢复记录和身份文件不跟随程序目录替换。设备授权、Cloudflare Access、出口证书、内层凭据与本机桥身份相互独立；[安全边界](docs/security.md)说明各方能看到什么及每种限制实际约束的对象。

- [接管和分流为什么必须分开](docs/adr/0001-capture-boundary.md)
- [保留 v6，独立协商 v7](docs/adr/0002-packet-transport.md)
- [本机桥为何使用逐代证书与独立令牌](docs/adr/0003-local-bridge.md)
- [独立本地 TUN 与特权租约](docs/adr/0005-local-tun.md)
- [内核为何是一个 Rust 程序](docs/adr/0006-rust-core.md)
- [本地 TUN 与规则来源为何是内核的角色](docs/adr/0007-local-tun-roles.md)

## 开发、部署与验收

- [工程计划与需求矩阵](docs/plan.md) · [持续集成](docs/ci.md) · [整体运维与恢复](docs/operations.md) · [旧项目保留与退役](docs/retirement.md)
- [产品验收矩阵](docs/product-acceptance.md) · [候选证据](docs/product-e2e.md) · [多入口和换机](docs/entries-e2e.md) · [身份托管和切换](docs/entry-switch-e2e.md) · [历史与独立克隆](docs/history-e2e.md) · [现场验收](docs/live-e2e.md)
- [本地 TUN、规则、连接中心与成品检查](docs/local-tun-e2e.md)
- [TCP、协议与取消](docs/protocol-e2e.md) · [分流及选路](docs/routing-e2e.md) · [解析路径](docs/dns-e2e.md) · [UU 四进程与双线路](docs/uu-e2e.md)
- [受控网络与性能](docs/network-e2e.md) · [Linux IP 数据面](docs/linux-tun-e2e.md) · [Linux 成品](docs/linux-e2e.md)
- [Mac 成品](docs/macos-e2e.md) · [扩展与本机桥](docs/extensions-e2e.md) · [Mac 与 Linux 成品互通](docs/native-pair-e2e.md)
