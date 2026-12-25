# 代理内核的边界

[源码入口](README.md) · [运行手册](docs/operations.md) · [安全边界](../docs/security.md)

## 连接关系

[接管](../apps/macos/docs/capture.md)决定哪些流量进入内核，[业务策略](../docs/policy.md)决定目标是直连还是代理，[线路选择](../docs/routing.md)决定如何抵达指定出口。命令行未指定策略文件时，代理统一交给出口。**固定 TCP 绕过业务策略，直接进入出口与线路选择**。显式诊断独立检查所选线路，不反映某个普通请求必然使用的路径。

透明代理和独立 DNS 接管使用不同的 Provider。按目的地址工作的远端 IP 隧道在接管前把地址规则转成系统路由；已接管的包只能发往远端，不再转成本机 TCP 代理。具体边界见[扩展数据路径](../apps/macos/docs/extensions.md)和 [DNS 分流](../docs/dns.md)。[本地 TUN](../docs/local-tun.md)是独立的工作区数据面，经现有回环 SOCKS 入口复用内核，不在此处启用第二个远端协议。

隧道 TLS 在客户端与出口终止。每条 v6 隧道只承载一个 TCP 目标；外层映射即使共用设备会话，也要为每条隧道提供独立、有序、双向的字节流。内层帧表达方向结束、尾部排空和错误，不能假定外层能传递 TCP 半关闭。TwinFerry 不池化业务 TCP 隧道，不恢复旧流，不重放请求。v7 的 IP 会话承载多个 IP 流，报文边界和队头阻塞见[数据报协议](../docs/packet.md)。

## 模块职责

`core/` 下的 [client.js](client.js) 和 [server.js](server.js) 分别启动对应的 `main.js`。[daemon.js](daemon.js) 和 [bin/tunnel](bin/tunnel) 负责内核进程监管、就绪控制和启动配置，不处理业务字节。[Linux 管理命令](../docs/linux.md)另行管理出口、UU 和 Cloudflare 组件。

[macOS 控制台](../apps/macos/Package.swift) 通过 [desktop.js](desktop.js) 和 [src/control/](src/control/) 连接入口端的本地监管。控制请求、探测标识和指标不写入线上协议，普通客户端不启动桌面采样。[本地接口与数据口径](../docs/control.md)单独说明。

[传输池](src/control/transports.js)按配置监管 [uu-client](../transports/uu/crates/uu-client/) 和 [cloudflared](src/control/cloudflare.js)。两者分别提供到 Linux 出口的回环 TCP 端点，使用独立的外层授权，不持有内层客户端凭据和服务器私钥。通用 TCP 不产生受管组件。传输状态经 IPC 提供给入口进程；单个辅助进程退出时只重建该组件，不必更换本地代理监听。

[客户端](src/client/) 和 [出口处理](src/server/) 互不引用，共用[隧道协议](src/tunnel/)和[基础模块](src/shared/)。隧道层可以依赖基础模块，基础模块不依赖隧道层或任一端。

[数据报与包边界](src/packet/)在认证后的流上处理，IP 会话只向远端 helper 交付完整 IP 包。身份认证不交给转发器。变更业务入口或传输时，应对照[跨单元数据路径](../ARCHITECTURE.md#数据路径)判断哪些流量应进入策略。

处理命令行差异时先区分[选项解析](src/shared/cli.js)与[配置及凭据](src/shared/config.js)。排查监听状态或日志丢失时先看[角色服务](src/shared/service.js)与[日志出口](src/shared/log.js)，不要从展示文本反推握手完成。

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
