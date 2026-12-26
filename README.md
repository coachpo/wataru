<img src="apps/macos/Sources/Wataru/Resources/AppIcon.png" width="104" height="104" align="right" alt="Wataru">

# Wataru · 渡

Wataru 是一套自托管代理。用原生 macOS 应用管理入口和分流规则，在 Linux 上运行自己的出口。两端都内置运行时和连接组件，不需要另装 Node.js 或代理内核。

[macOS 控制台](apps/macos/docs/operations.md) · [Linux 出口](docs/linux.md) · [线路配置](docs/transports.md) · [开发指南](CONTRIBUTING.md)

## 快速开始

### 1. 设置出口

按[安装说明](docs/linux.md#解压与安装)校验并解压对应架构的软件包。以 UU 远程为例，在解压后的 `wataru/` 目录用同一普通用户执行：

```bash
bin/wataru setup --uu
bin/wataru uu login
bin/wataru start
bin/wataru doctor
```

记录服务器证书名称，将 `ca.pem` 和 `client.token` 安全交给 Mac。服务器私钥只留在出口；不要把出口的私有 CA 设为系统根证书。已有 Wataru 出口时可以直接配置 Mac。

### 2. 选择线路

在搭载 Apple 芯片的 Mac（arm64，macOS 14 或更高版本）上打开 **Wataru.app**，填写出口证书名称，选择 CA 和客户端凭据。要由应用保管副本，点「导入到“渡”」并保存。

| 线路 | 在 Mac 上填写 |
|---|---|
| UU 远程 | 扫码登录，选择设备，填写**该设备**能访问的出口地址和端口。 |
| Cloudflare | 填写已配置 TCP 服务的 Tunnel 主机名，按需在浏览器中登录 Access。 |
| 通用 TCP | 填写 Mac 能直连的出口地址，或已有端口映射的拨号地址。外部映射由原工具维护。 |

### 3. 验证连接

先选「手动代理」，启动并检查链路。把应用的 SOCKS5h、HTTP 或 CONNECT 代理指向 `127.0.0.1:57724`，发起一次请求，到「连接」核对目标、规则、出口和线路。

需要同时运行多个端口时点「新增入口…」。同一端口需要备用线路时，在同一出口下添加线路，再选[自动选路或锁定线路](docs/routing.md)。已有映射与内置 UU 使用同一设备时，请先[释放原主控](apps/macos/docs/migration.md#同一入口保留两条-uu-线路)。

## 接管与分流

接管决定哪些流量进入 Wataru，分流决定它们直连、代理还是拒绝。

- **指定应用**：使用手动代理。希望遵循系统设置的应用都接入时，选[系统代理](apps/macos/docs/capture.md)。
- **已有 SOCKS 入口**：在[本地 TUN](apps/macos/docs/local-tun.md)选择「推荐方案」，核对分域范围后再启用。它只处理选定范围的 TCP，不替换默认路由，不接管普通 UDP、QUIC 或 ICMP。
- **透明代理和远端 IP 隧道**：需要具备相应签名和系统授权的网络扩展。按需在出口启用 [UDP 或完整 IP 转发](docs/linux-tun.md)。

[智能分流](docs/policy.md)使用内置离线规则库。[规则订阅](docs/rule-sources.md)可导入 Clash / Mihomo 路由规则，不导入节点。运行中的连接不会因换线而被重放。

## 维护与开发

- [配置备份和换机](apps/macos/docs/backup.md) · [线路切换与回退](apps/macos/docs/migration.md) · [运维](docs/operations.md)
- [架构](ARCHITECTURE.md) · [贡献指南](CONTRIBUTING.md) · [更新记录](CHANGELOG.md) · [项目规则](AGENTS.md)
- [v1 验收范围](docs/product-e2e.md) · [实机检查](docs/live-e2e.md)。当前为未发布的[本地候选](VERSION)，临时签名不能用于部署系统扩展。
