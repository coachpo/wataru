# 代理内核的边界

[使用方式](README.md) · [宿主](../hosts/README.md) · [安全边界](../docs/security.md)

## 对象与连接关系

| 对象 | 含义 |
|---|---|
| 入口 | 应用连接的本机监听，由 [`Inbound`](crates/config/src/lib.rs) 描述。启动之后监听不随出口变化 |
| 出口 | 一套服务器身份、CA 和客户端凭据，标识稳定。本机直连不是出口，不需要身份 |
| 线路 | 到达某个出口的一条通路，只属于一个出口 |
| 选择 | 默认出口（本机直连，或某个出口）和在它的线路之间怎样选路 |
| 分流规则 | 对每个目标决定直连、拒绝、交给默认出口，或指定某个出口、某条线路 |
| 接管方式 | 流量怎样进入内核。与分流、出口和线路的选择互不影响 |

[`Plan`](crates/config/src/plan.rs) 由配置得出运行安排：实际生效的规则、可能用到的线路、需要读取身份的出口，以及换成另一份配置要不要重新监听。界面预览、启动检查和运行使用同一份安排，用不到的线路不启动组件，也不读取身份。配置有错时一律报错，不会被解释成直连。

[`Router`](crates/routing/src/router.rs) 每次发布一份不可变的快照，包含安排、身份、线路状态、解析缓存和学习结果。业务开始时取得当时的快照：尚未到达目标的请求在更换后按新快照重新决定，已经到达目标的留在原来的线路，直到自己结束。不再有连接使用的线路经 [`Host::released`](crates/client/src/host.rs) 通知宿主。细节见[选路与切换](../docs/routing.md)。

固定 TCP 映射绕过业务规则，目标总由出口解析和连接，因此不能与本机直连同时使用。显式诊断只检查所选线路，不反映某个普通请求必然使用的路径。

透明代理和独立 DNS 接管使用不同的 Provider。按目的地址工作的远端 IP 隧道在接管前把地址规则转成系统路由；已接管的包只能发往远端，不再转成本机 TCP 代理。具体边界见[扩展数据路径](../apps/macos/docs/extensions.md)和 [DNS 分流](../docs/dns.md)。

隧道 TLS 在客户端与出口终止。每条 TCP 隧道只承载一个目标；外层映射即使共用设备会话，也要为每条隧道提供独立、有序、双向的字节流。内层帧表达方向结束、尾部排空和错误，不能假定外层能传递 TCP 半关闭。Wataru 不池化业务 TCP 隧道，不恢复旧流，不重放请求。单个 IP 会话可承载多个流，报文边界和队头阻塞见[数据报协议](../docs/packet.md)。

## 模块职责

内核是独立的 [Cargo 工作区](Cargo.toml)，只引用本目录。[宿主](../hosts/README.md)依赖它，反过来不成立。下表的 crate 名均为 `wataru-` 加模块名，「建立在」省略间接依赖。

| 模块 | 职责 | 建立在 |
|---|---|---|
| [base](crates/base/src/lib.rs) | 错误、取消、时钟、事件、任务回收、解析、拨号、监听与名额 | — |
| [tls](crates/tls/src/lib.rs) | 证书判断、应用协议协商、TLS 拨号与接入、出口身份的签发、本机桥身份 | base |
| [http1](crates/http1/src/lib.rs) | HTTP/1 报文的解析与重新生成，不做 I/O | base |
| [tunnel](crates/tunnel/src/lib.rs) | 认证、分帧、双向转发、数据报协议和单次建链 | tls |
| [policy](crates/policy/src/lib.rs) | 分流规则、[规则库](resources/rules/)和路由投影，不拨号也不解析域名 | base |
| [dns](crates/dns/src/lib.rs) | DNS 报文、应答缓存和直连目标的解析 | base |
| [config](crates/config/src/lib.rs) | 业务配置的格式与检查，由它得出运行安排，比较两份配置的差别 | policy |
| [routing](crates/routing/src/lib.rs) | 按安排、线路健康和近期结果选择去向，发布和更换快照 | config、tunnel、dns |
| [client](crates/client/src/lib.rs) | 入口引擎：HTTP、SOCKS5、固定 TCP 和本机桥，以及计量与链路检查 | routing、http1 |
| [server](crates/server/src/lib.rs) | 出口引擎：认证后转发 TCP、UDP 与 IP 包 | tunnel |
| [sdk](crates/sdk/src/lib.rs) | 对外接口，按特性导出入口或出口 | client、server |

依赖只能沿表中的方向。入口和出口互不引用，只共用 tunnel 及其以下各层；client 的测试可以用 server 作对端。base 不依赖隧道层或任一端。

入口、出口和它们派生的任务都登记在引擎自己的[任务组](crates/base/src/tasks.rs)里，停止时先取消再等待全部结束。进程信号、后台监管、环境变量、命令行参数和状态目录属于宿主，内核不读取。

[数据报与包边界](crates/tunnel/src/packet/)在认证后的流上处理，IP 会话只向远端 helper 交付完整 IP 包。身份认证不交给转发器。变更业务入口或传输时，应对照[跨单元数据路径](../ARCHITECTURE.md#数据路径)判断哪些流量应进入策略。

## 相关文档

| 要做的事 | 文档 |
|---|---|
| 核对隧道线上字节 | [TCP](docs/tcp.md#线上协议) · [UDP 与 IP](../docs/packet.md) |
| 用命令行运行入口或出口、准备证书和凭据 | [宿主](../hosts/README.md) · [身份与凭据](../hosts/docs/identity.md) |
| 了解桌面进程、请求、探测和计量 | [控制与扩展接口](../docs/control.md) |
| 验证源代码 | [内核贡献与回归](CONTRIBUTING.md) · [全仓贡献](../CONTRIBUTING.md) |
