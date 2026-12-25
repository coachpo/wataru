# 代理内核的边界

[源码入口](README.md) · [运行手册](docs/operations.md) · [安全边界](../docs/security.md)

## 连接关系

[接管](../apps/macos/docs/capture.md)决定哪些流量进入内核，[业务策略](../docs/policy.md)决定目标是直连还是代理，[线路选择](../docs/routing.md)决定如何抵达指定出口。命令行未指定策略文件时，代理统一交给出口。**固定 TCP 绕过业务策略，直接进入出口与线路选择**。显式诊断独立检查所选线路，不反映某个普通请求必然使用的路径。

透明代理和独立 DNS 接管使用不同的 Provider。按目的地址工作的远端 IP 隧道在接管前把地址规则转成系统路由；已接管的包只能发往远端，不再转成本机 TCP 代理。具体边界见[扩展数据路径](../apps/macos/docs/extensions.md)和 [DNS 分流](../docs/dns.md)。[本地 TUN](../docs/local-tun.md)是独立的工作区数据面，由单独的内核进程承担，经现有回环 SOCKS 入口交给各代理入口，不在此处启用第二个远端协议。

隧道 TLS 在客户端与出口终止。每条 v6 隧道只承载一个 TCP 目标；外层映射即使共用设备会话，也要为每条隧道提供独立、有序、双向的字节流。内层帧表达方向结束、尾部排空和错误，不能假定外层能传递 TCP 半关闭。TwinFerry 不池化业务 TCP 隧道，不恢复旧流，不重放请求。v7 的 IP 会话承载多个 IP 流，报文边界和队头阻塞见[数据报协议](../docs/packet.md)。

## 模块职责

内核是独立的 [Cargo 工作区](Cargo.toml)，成员除 [crates](crates/) 外，还有上层的 [networking](../networking/)、[Linux 管理器](../packaging/linux/manager/)和只供测试的 [tests/lab](../tests/lab/)。它与 [UU 工作区](../transports/uu/Cargo.toml)、[身份工具](../packaging/linux/identity/Cargo.toml)分开锁定依赖：升级内核依赖不连带重新验收 UU，GPL 的 UU 代码也不链接进内核。下表的 crate 名均为 `twinferry-` 加模块名，「建立在」省略间接依赖。

| 模块 | 职责 | 建立在 |
|---|---|---|
| [base](crates/base/src/lib.rs) | 错误、取消、时钟、日志、配置、解析、拨号、监听与名额、父子通道 | — |
| [tls](crates/tls/src/lib.rs) | 证书判断、应用协议协商、TLS 拨号与接入、本机桥身份 | base |
| [http1](crates/http1/src/lib.rs) | HTTP/1 报文的解析与重新生成，不做 I/O | base |
| [tunnel](crates/tunnel/src/lib.rs) | 认证、分帧、双向转发、数据报协议和单次建链 | tls |
| [policy](../networking/policy/src/lib.rs) | 分流规则、规则库和路由投影，不拨号也不解析域名 | base |
| [dns](../networking/dns/src/lib.rs) | DNS 报文、应答缓存和直连目标的解析 | base |
| [routing](../networking/routing/src/lib.rs) | 按规则、线路健康和近期结果选择直连或线路 | tunnel、policy、dns |
| [client](crates/client/src/lib.rs) | 入口：HTTP、SOCKS5、固定 TCP 和本机桥，以及计量与链路检查 | routing、http1 |
| [server](crates/server/src/lib.rs) | 出口：认证后转发 TCP、UDP 与 IP 包 | tunnel |
| [transports](crates/transports/src/lib.rs) | 内置 UU 与 cloudflared 组件的监管、线路状态和外层归因 | base |
| [supervisor](crates/supervisor/src/lib.rs) | 后台监管、控制通道、事件记录和启动交接 | transports |
| [fetch](crates/fetch/src/lib.rs) | 规则更新使用的 HTTPS 下载 | policy、http1、tls |
| [rule-import](../networking/rule-import/src/lib.rs) | 解析 Clash 与 Mihomo 的规则文件，不访问网络和其他文件 | — |
| [rule-sources](../networking/rule-sources/src/lib.rs) | 订阅下载，推荐规则的快照与更新 | fetch |
| [local-tun](../networking/local-tun/src/lib.rs) | 本地 TUN 的用户态协议栈与选路引擎 | rule-sources、dns |
| [control](crates/control/src/lib.rs) | 控制台适配器和启动预检 | client、supervisor、fetch |
| [manager](../packaging/linux/manager/src/lib.rs) | GNU Linux 出口的安装、配置和服务管理 | server |
| [app](crates/app/src/main.rs) | 唯一的可执行文件 `twinferry-core`，按角色分派 | control、server、manager、local-tun、rule-import |

依赖只能沿表中的方向。入口和出口互不引用，只共用 tunnel 及其以下各层；client 的测试可以用 server 作对端。base 不依赖隧道层或任一端。transports 和 supervisor 不读取隧道凭据，也不经手业务字节。

`client`、`server` 和 `daemon` 等角色由第一个参数选择；Linux 软件包中的同一个文件按程序名充当管理命令和出口。`daemon` 角色和 [bin/tunnel](bin/tunnel) 负责内核进程监管、就绪控制和启动配置，不处理业务字节。`local-tun`、`subscription` 和 `recommended` 由 Mac 应用启动，[理由](../docs/adr/0007-local-tun-roles.md)另述。[Linux 管理命令](../docs/linux.md)另行管理出口、UU 和 Cloudflare 组件。

[macOS 控制台](../apps/macos/Package.swift) 通过 `desktop` 角色的[控制台适配器](crates/control/src/adapter.rs)连接入口端的本地监管。控制请求、探测标识和指标不写入线上协议，普通客户端不启动桌面采样。[本地接口与数据口径](../docs/control.md)单独说明。

[传输池](crates/transports/src/pool.rs)按配置监管 [uu-client](../transports/uu/crates/uu-client/) 和 [cloudflared](crates/transports/src/cloudflare.rs)。两者分别提供到 Linux 出口的回环 TCP 端点，使用独立的外层授权，不持有内层客户端凭据和服务器私钥。通用 TCP 不产生受管组件。传输状态经 IPC 提供给入口进程；单个辅助进程退出时只重建该组件，不必更换本地代理监听。

[数据报与包边界](crates/tunnel/src/packet/)在认证后的流上处理，IP 会话只向远端 helper 交付完整 IP 包。身份认证不交给转发器。变更业务入口或传输时，应对照[跨单元数据路径](../ARCHITECTURE.md#数据路径)判断哪些流量应进入策略。

处理命令行差异时先区分[选项解析](crates/base/src/cli.rs)与[配置及凭据](crates/base/src/config.rs)。排查监听状态或日志丢失时先看[角色服务](crates/base/src/service.rs)与[日志出口](crates/base/src/log.rs)，不要从展示文本反推握手完成。

## 协议与操作入口

| 要做的事 | 文档 |
|---|---|
| 手动配置 TLS 证书、CA 和独立客户端凭据 | [身份与凭据](docs/identity.md) · [安全边界](../docs/security.md) |
| 查参数、启动单个角色或同机双端、排查故障 | [运行手册](docs/operations.md) · [快捷脚本配置模板](tunnel.env.example) |
| 接入外部转发工具或固定 TCP 服务 | [通用 TCP 与端口映射](docs/port-mapping.md) · [固定目标示例](docs/port-mapping.md#固定-tcp-映射) · [手动 Cloudflare](docs/cloudflare.md) |
| 核对 TCP、UDP 或 IP 隧道的线上字节 | [v6 TCP](docs/tcp.md#线上协议) · [v7 UDP 与 IP](../docs/packet.md) |
| 了解桌面进程、请求、探测和计量 | [控制与扩展接口](../docs/control.md) |
| 验证源代码和交付边界 | [内核贡献与回归](CONTRIBUTING.md) · [全仓贡献](../CONTRIBUTING.md) · [开发约束](../AGENTS.md) · [TwinFerry 验收](../docs/product-e2e.md) |

使用完整产品时，参见 [macOS 控制台](../apps/macos/docs/operations.md)、[Linux 出口](../docs/linux.md)、[内置线路](../docs/transports.md)和[接管与恢复](../apps/macos/docs/capture.md)。[Simple Tunnel 原生验收记录](docs/legacy-macos-e2e.md)仅用于历史追溯。
