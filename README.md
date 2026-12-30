<img src="apps/macos/Sources/Wataru/Resources/AppIcon.png" width="104" height="104" align="right" alt="Wataru">

# Wataru · 渡

Wataru 是一套自托管代理。应用只连接一个固定的本地地址，在 macOS 控制台或菜单栏随时更换背后的出口：本机直连，或你自己运行在 Linux 和 Mac 上的出口。两端都内置内核和连接组件，不需要另装代理内核或语言运行时。

[macOS 控制台](apps/macos/docs/operations.md) · [Linux 出口](docs/linux.md) · [线路配置](docs/transports.md) · [Rust 内核](core/README.md) · [开发指南](CONTRIBUTING.md)

## 下载安装包

从 [最新正式版](https://github.com/coachpo/wataru/releases/latest) 的 **Assets** 下载下表中的文件和同名 `.sha256`。不需要下载源码或安装 Rust。尚无正式版时，可登录 GitHub，在 [Wataru CI](https://github.com/coachpo/wataru/actions/workflows/release.yml?query=branch%3Amain+is%3Asuccess) 选择最新成功的主分支构建，下载 **Artifacts** 并解压外层 ZIP。

| 设备 | 选择 | 校验与安装 |
|---|---|---|
| Apple 芯片 Mac，macOS 14 起 | `Wataru-local-v<版本>-macos-arm64.dmg` | [核对 SHA256，拖入应用程序](apps/macos/docs/operations.md#安装和首次配置) |
| GNU Linux，`uname -m` 为 `x86_64` | `wataru-v<版本>-linux-amd64.tar.gz` | [普通用户安装](docs/linux.md#解压与安装) |
| GNU Linux，`uname -m` 为 `aarch64` | `wataru-v<版本>-linux-arm64.tar.gz` | [普通用户安装](docs/linux.md#解压与安装) |

Release 中的 `Wataru-local` 仅有临时签名，未经 Developer ID 签名或 Apple 公证，可能被 macOS 阻止，不能部署系统扩展。`Wataru-Loopback` 仅供 CI 回环测试。见[下载与手动构建](docs/ci.md#下载和手动构建)。

## 快速开始

还没有出口时，可以打开 **Wataru.app** 点「先使用本机直连」，代理地址从此固定，之后再添加出口。

### 1. 设置出口

按[安装说明](docs/linux.md#解压与安装)校验并安装对应架构的软件包。以 UU 远程为例，用同一普通用户执行：

```bash
wataru setup --uu
wataru uu login
wataru start
wataru doctor
```

记录服务器证书名称，将 `ca.pem` 和 `client.token` 安全交给 Mac。服务器私钥只留在出口；不要把出口的私有 CA 设为系统根证书。已有 Wataru 出口时可以直接配置 Mac。另一台 Mac 也能作为出口，见[提供网络出口](apps/macos/docs/exit.md)。

### 2. 选择线路

在搭载 Apple 芯片的 Mac（arm64，macOS 14 或更高版本）上打开 **Wataru.app**，填写出口证书名称，选择 CA 和客户端凭据。要由应用保管副本，点「导入到“渡”」并保存。

| 线路 | 在 Mac 上填写 |
|---|---|
| UU 远程 | 扫码登录，选择设备，填写**该设备**能访问的出口地址和端口。 |
| Cloudflare | 填写已配置 TCP 服务的 Tunnel 主机名，按需在浏览器中登录 Access。 |
| 通用 TCP | 填写 Mac 能直连的出口地址，或已有端口映射的拨号地址。外部映射由原工具维护。 |

### 3. 验证连接

先选「手动代理」，启动并检查链路。把应用的 SOCKS5h、HTTP 或 CONNECT 代理指向 `127.0.0.1:57724`，发起一次请求，到「连接」核对目标、规则、出口和线路。

### 4. 更换出口

在「出口与线路」添加更多出口和线路，之后在概览或菜单栏直接选用：本机直连、某个出口的「自动」，或其中一条线路。代理地址不变，新连接使用新的出口，已有连接留在原来的路径上，见[切换出口](apps/macos/docs/operations.md#切换出口)。需要多个应用同时使用不同出口时，再到「设置 → 高级」新增入口。

## 接管与分流

接管决定哪些流量进入 Wataru，分流决定它们直连、代理还是拒绝，默认出口决定代理的流量从哪里出去。三者可以分别调整。

- **指定应用**：使用手动代理。希望遵循系统设置的应用都接入时，选[系统代理](apps/macos/docs/capture.md)。
- **已有 SOCKS 入口**：在[本地 TUN](apps/macos/docs/local-tun.md)选择「推荐方案」，核对分域范围后再启用。它只处理选定范围的 TCP，不替换默认路由，不接管普通 UDP、QUIC 或 ICMP。
- **透明代理和远端 IP 隧道**：需要具备相应签名和系统授权的网络扩展。按需在出口启用 [UDP 或完整 IP 转发](docs/linux-tun.md)。

[智能分流](docs/policy.md)使用内置离线规则库。[规则订阅](docs/rule-sources.md)可导入 Clash / Mihomo 路由规则，不导入节点。更换出口或线路时不会重放已经发出的请求。

## 维护与开发

- [配置备份和换机](apps/macos/docs/backup.md) · [升级与回退](apps/macos/docs/migration.md) · [运维](docs/operations.md)
- [架构](ARCHITECTURE.md) · [贡献指南](CONTRIBUTING.md) · [更新记录](CHANGELOG.md) · [项目规则](AGENTS.md)
- [验收范围](docs/product-e2e.md) · [实机检查](docs/live-e2e.md) · [源码版本](VERSION)
