# 内核文档

从[源码入口](../README.md)开始。除另有说明，以下内核命令在仓库的 `core/` 中执行；应用包和 Linux 软件包的命令不依赖源码目录。

| 要做的事 | 文档 |
|---|---|
| 手动配置 TLS 证书、CA 和独立客户端凭据 | [身份与凭据](identity.md) · [安全边界](security.md) |
| 查参数、启动单个角色或同机双端、排查故障 | [运行手册](operations.md) · [快捷脚本配置模板](../tunnel.env.example) |
| 接入外部转发工具或固定 TCP 服务 | [通用 TCP 与端口映射](port-mapping.md) · [固定目标示例](port-mapping.md#固定-tcp-映射) · [手动 Cloudflare](cloudflare.md) |
| 核对 TCP、UDP 或 IP 隧道的线上字节 | [v6 TCP](architecture.md#线上协议) · [v7 UDP 与 IP](../../docs/packet.md) |
| 了解桌面进程、请求、探测和计量 | [本地监管](desktop-control.md) · [控制与扩展接口](../../docs/control.md) |
| 验证源代码和交付边界 | [贡献指南](../../CONTRIBUTING.md) · [开发约束](../../AGENTS.md) · [TwinFerry 验收](../../docs/acceptance/README.md) |

使用完整产品时，参见 [macOS 控制台](../../docs/macos.md)、[Linux 出口](../../docs/linux.md)、[内置线路](../../docs/transports.md)和[接管与恢复](../../docs/capture.md)。[Simple Tunnel 原生验收记录](macos-acceptance.md)仅用于历史追溯。
