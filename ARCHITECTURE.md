# Wataru 架构

Wataru 把系统接管、目标识别、业务分流、出口选择、线路选择、传输和出口拆开。一次请求可以被系统接管但仍走直连；也可以只在一个应用里配置手动代理，所有请求却都从出口发出。应用只认识一个固定的代理地址，背后使用哪个出口、哪条线路可以随时更换。术语见[名词表](docs/glossary.md)。

## 部署单元与职责

| 入口 | 负责 | 不负责 |
|---|---|---|
| [macOS 应用和系统扩展](apps/macos/ARCHITECTURE.md) | 出口、线路与分流的配置，切换和状态展示，受限系统服务、进程与监听归属、接管和恢复，本机网络出口的管理；接收系统提供的流与 IP 包 | 不自行实现第二份分流引擎或运行计划，不从共享 IP 还原应用或网址 |
| [代理内核](core/README.md) | 可以单独使用的 Rust 库：入口与出口引擎、业务配置与运行安排、分流、选路、本机桥和端到端 TLS | 不派生进程，不读取环境变量，不改系统设置，不把传输进程存活当作目标可达 |
| [内核宿主](hosts/README.md) | 可执行文件 `wataru-core`：命令行角色、后台监管、UU 与 Cloudflare 组件、控制台适配器和规则下载 | 不解释业务规则，不经手业务字节，不持有用户的系统代理恢复事务 |
| [UU 工作区](transports/uu/README.md) | 可独立使用的主控端与被控端，通过 P2P 或中继承载有序的 TCP 字节 | 不处理内层身份，不把外层 WebRTC 的 UDP 当作业务数据报能力 |
| [GNU Linux 出口](docs/linux.md) | 组装和管理出口、UU、连接器及有界权限的 IP helper | 不接管已有外部组件或自动改变整机转发与防火墙 |
| [本地 TUN](networking/local-tun/Cargo.toml) | 在普通用户会话中处理虚拟网卡 TCP 流，逐条选路后转交 SOCKS 或绑定物理接口直连 | 不管理系统路由，不读取隧道身份，不替代远端 IP 协议 |
| [规则解析器](networking/rule-import/Cargo.toml) | 把经确认的输入解析为规则及待映射名称 | 不访问 URL、加载外部路径、注册节点或决定本机入口 |
| [规则来源](networking/rule-sources/Cargo.toml) | 下载用户确认过的订阅，管理随包和更新后的推荐规则 | 不解析订阅内容、改变接管范围，也不在代理失败后改为直连 |

依赖方向是单向的：宿主引用内核，内核只引用自己目录内的源码和资源，可以复制出去[单独构建和使用](core/README.md#作为依赖使用)。宿主把内核、本地 TUN、规则的解析与来源，以及 [Linux 管理命令](packaging/linux/manager/)编译为同一个可执行文件，按启动名称或第一个参数区分角色：应用内名为 `wataru-core`，Linux 包内是 `wataru` 和指向它的 `wataru-server`。UU 组件与 cloudflared 始终是独立进程。

## 数据路径

[本地 TUN](docs/local-tun.md)在下图的手动代理入口之前工作：特权服务交付一张有界范围的网卡，用户态协议栈逐条询问[选路引擎](networking/local-tun/src/engine/mod.rs)，选择原代理入口、直连或拒绝。策略和应用归属处理不进入特权服务。[订阅与推荐](docs/rule-sources.md)更新规则而非网络权限。下图中 Packet Tunnel 仍只表示远端 IP 隧道。

```text
应用 ─┬─ SOCKS5、HTTP、CONNECT / 系统代理 ─┐
      ├─ 透明 TCP、UDP ─ 本机受管桥 ─────┤
      │                                ↓
      │               可得的应用、域名、IP → 策略 ─→ 拒绝
      │                                    ├─→ 本机拨号
      │                                    └─→ 默认出口或指定出口 → 选线
      ├─ 固定 TCP ──────────────────────────────────────────────┤
      └─ 预先包含的 IP 路由 → Packet Tunnel → IP 会话 ─────────┤
                                                               ↓
                              UU / Cloudflare / 通用 TCP
                                                       ↓
                     出口 TLS 与认证 → 目标拨号、UDP 或 Linux TUN
```

- **接管与识别。** 系统代理只引导遵守代理设置的应用。透明代理按流处理，独立 DNS 代理按问题处理。[本机控制契约](docs/control.md)规定了身份、归属、取消和三个 Provider 的交接条件。可靠域名优先于单纯 IP 地理位置；解析器位置、引导解析、缓存隔离见 [DNS](docs/dns.md)。
- **策略与选路。** [policy](core/crates/policy/) 和[离线库](core/resources/rules/)给出业务动作及依据；[分流规则](docs/policy.md)约束显式覆盖、更新和路由投影。默认出口可以是某个远端出口，也可以是本机直连；[routing](core/crates/routing/) 只在允许的身份与线路集合中选择路径。更换默认出口不重新监听，新业务使用新的快照，已经到达目标的连接留在原来的线路。[健康、学习与切换](docs/routing.md)描述故障分层和只重试未交接建链的条件。
- **传输与出口。** [UU、Cloudflare 与通用 TCP](docs/transports.md)都只提供到出口的字节通路。内核在通路内独立验证 TLS 身份和客户端凭据。固定 TCP 目标始终在出口解析、拨号。出口可以是 Linux 软件包，也可以是另一台 Mac 上的 Wataru；后者由那台 Mac 自己解析和连接目标，不提供 IP 隧道。透明 UDP 经[数据报隧道](docs/packet.md)传递单目标报文；Packet Tunnel 只把已进入接口的双栈 IP 包交给[真实 Linux TUN](docs/linux-tun.md)，不在 Mac 重新拨号。QUIC 是载荷，不是外层传输协议。

## 状态与演进

应用和 Linux 包自带内核、UU 组件与[锁定版本的 cloudflared](docs/runtime.md)，用户配置、授权、恢复记录和身份文件不跟随程序目录替换。设备授权、Cloudflare Access、出口证书、内层凭据与本机桥身份相互独立；[安全边界](docs/security.md)说明各方能看到什么及每种限制实际约束的对象。

- [接管和分流为什么必须分开](docs/adr/0001-capture-boundary.md)
- [TCP 与数据报按用途分别协商](docs/adr/0002-packet-transport.md)
- [本机桥为何使用逐代证书与独立令牌](docs/adr/0003-local-bridge.md)
- [独立本地 TUN 与特权租约](docs/adr/0005-local-tun.md)
- [为什么直连出口和已有映射共用通用 TCP](docs/adr/0006-transport-ownership.md)
- [内核为何是一个 Rust 程序](docs/adr/0007-rust-core.md)
- [本地 TUN 与规则来源为何是内核的角色](docs/adr/0008-local-tun-roles.md)
- [内核为何先是一个库](docs/adr/0009-core-library.md)
- [固定入口与版本化的选路快照](docs/adr/0010-routing-snapshots.md)
- [传输组件归属于线路而不是配置](docs/adr/0011-component-lifecycle.md)
- [Mac 网络出口与本地代理互相独立](docs/adr/0012-mac-exit.md)

## 开发、部署与验收

- [贡献指南](CONTRIBUTING.md) · [持续集成](docs/ci.md) · [运维与恢复](docs/operations.md)
- [工程需求](docs/plan.md) · [产品验收标准](docs/product-acceptance.md) · [验证索引](docs/product-e2e.md) · [现场验收](docs/live-e2e.md)
