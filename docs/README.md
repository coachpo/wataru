# 文档导航

从[项目入口](../README.md)选择部署方式。入口指运行应用和客户端的电脑，出口指运行服务端、解析域名并连接目标的电脑。两个角色都使用项目根目录中的程序。

| 要完成的工作 | 维护该项说明的文档 |
| --- | --- |
| 准备文件，确定证书身份并分发凭据 | [身份与凭据](identity.md) |
| 配置 TCP 类型的 Cloudflare Tunnel | [Cloudflare Tunnel 部署](cloudflare.md) |
| 在 Mac 控制台中直接连接 UU 远程的 Linux 设备 | [内置 UU 远程](macos.md#内置-uu-远程) |
| 通过 UU 官方客户端或其他 TCP 映射接入 | [TCP 端口映射部署](port-mapping.md) |
| 不配置应用代理，把本地 18080 固定转发到出口 8080 | [固定 TCP 映射](port-mapping.md#固定-tcp-映射) |
| 在 Mac 上配置入口、操作菜单栏、诊断和恢复 | [macOS 控制台](macos.md) |
| 核对原生界面与后台的接口、测试及验收 | [本地控制接口](desktop-control.md) · [验收记录](macos-acceptance.md) |
| 查参数和默认值，管理进程、日志和故障，切换转发方式 | [运行手册](operations.md) |
| 理解数据流、协议字段、并发和连接生命周期 | [架构与协议](architecture.md) |
| 核对信任关系、机密数据和完整性边界 | [安全边界](security.md) |
| 准备开发环境、选择测试和执行网络实验 | [开发与验证](../CONTRIBUTING.md) |
| 定位代码职责和改动约束 | [仓库开发指引](../AGENTS.md) |

快捷脚本的配置模板见 [tunnel.env.example](../tunnel.env.example)。控制台独立保存配置。部署指南中的端口是独立示例，完整默认值以运行手册为准。
