# TwinFerry · 双渡

TwinFerry 是自托管的原生 macOS 代理客户端和 Linux 出口。可以用 UU 远程、Cloudflare Tunnel，或已有的 TCP 通道连接同一出口。App 内置代理内核、uu-client、[cloudflared](docs/runtime.md)、本地 TUN 组件和离线规则库。Linux 只需一份对应架构的软件包。

**先选接管方式，再选分流策略。** 只配置特定应用可用手动代理；遵循系统设置的应用可用系统代理。需要从已有 SOCKS 入口按应用和域名处理指定范围内的 TCP，可用[本地 TUN](apps/macos/docs/local-tun.md)。透明 TCP / UDP 及向 Linux 转发原始 IPv4 / IPv6 的远端 IP 隧道仍走系统扩展。全机接管与全局代理不是同一选项。

## 现状

[当前版本](VERSION)为本地候选，未正式发布。[验收记录](docs/product-e2e.md)覆盖原生 arm64 与隔离网络；Intel 交给原生 CI，尚未实测。临时签名应用不能部署系统扩展。透明代理、DNS Proxy 与 Packet Tunnel 需要匹配的签名、能力和系统批准。真实账号、公共网络和干净系统安装仍见[现场验收](docs/live-e2e.md)。

**本地 TUN 为待实机核验的可选模式。** 本地签名构件包含独立系统服务，不依赖 Network Extension 授权或远端 IP 出口。临时用户态、匿名 XPC 和模拟网卡的[隔离验收](docs/local-tun-e2e.md)不证明已通过管理员安装、真实接管和异常恢复。安装包不会自行安装服务或接管网络。

**旧版自建主机提示**：原版 `uu-host` 可以继续转发 TCP，但无法可靠识别慢目标造成的上传截断。需要逐流上传背压时请一起升级主控和主机。

## 快速开始

**已有运行官方 UU Remote 的远端 Mac 和兼容的隧道出口？** 可从第 2 步开始。选择内置 UU，填写原映射在远端访问的目标，不填本机转发端口。本机不必运行官方应用，但远端的 UU Remote 和出口服务仍需在线。已有映射请先看[逐路切换](apps/macos/docs/migration.md#独立命令行客户端逐路切换)和[官方 macOS 被控端实测](transports/uu/docs/official-macos.md)。

1. **设置出口。** 在 GNU Linux 上按[安装说明](docs/linux.md)校验并解压软件包，在解压后的 `twinferry/` 目录运行以下命令。此例使用 UU，扫码后由同一用户启动服务：

   ```bash
   bin/twinferry setup --uu
   bin/twinferry uu login
   bin/twinferry start
   bin/twinferry doctor
   ```

   只用 Cloudflare 或已有转发器时不需要 UU 登录。两条线路也可并用，见[线路配置](docs/transports.md)。只将 `ca.pem` 和 `client.token` 安全交给 Mac，服务器私钥留在出口。不要将出口私有 CA 设为系统根证书。

2. **在 Mac 配置身份和线路。** 使用 macOS 14 或更高版本。打开 [TwinFerry.app](apps/macos/docs/operations.md)，按向导填写出口证书名称，选择 CA 和客户端凭据。要让应用保管副本，请点「导入到双渡」并保存。使用内置客户端时，UU 远程需扫码、选设备和设备可达的出口端点；Cloudflare 需填写已发布的 Tunnel 主机名。要复用本机官方 UU Remote 或独立 cloudflared 已建立的转发，请选相应的「外部客户端」，填本机映射地址和端口。

3. **启用并核对路径。** 从手动代理开始，启动服务并检查链路。默认地址为 `127.0.0.1:57724`，可使用 SOCKS5h、HTTP 或 CONNECT。到「连接」核对实际目标、命中规则、直连或代理、出口和线路。确认后再选[接管和 DNS](apps/macos/docs/capture.md)。停止服务前先恢复本次接管；仅关闭控制台可保留后台和菜单栏。

4. **需要同时使用两个代理端口？** 在同一控制台点「新增入口…」，使用不同的监听端口，分别配置和启动。只想让一个端口在同一出口的多条线路之间切换，则在该入口「出口与线路」内添加线路。见[多入口管理](apps/macos/docs/operations.md#管理多个入口)。

要在同一端口保留两套 UU 配置，请在同一出口下添加两条线路，而非再建一个入口。官方客户端负责外部映射，双渡负责应用的代理端口。端口不同不代表可以同时控制同一台设备，见[内外部切换](apps/macos/docs/migration.md#同一入口保留两条-uu-线路)。

### 使用现有入口智能分流

在控制台验证已启动的回环手动代理，选择全局代理并锁定各自线路。打开「本地 TUN → 推荐方案」，启用智能分流并检查预填的分域范围，保存后再授权安装和启动。无需另装 Clash 或寻找订阅；[规则订阅](docs/rule-sources.md)只导入路由规则，不导入节点。到[连接中心](apps/macos/docs/connections.md)核对实际路径、查看应用流量或添加覆盖。

本地 TUN 不替换默认路由。使用 UU、Cloudflare 或外部映射时只接管选中后缀的 Fake-IP；范围外或应用自带加密 DNS 的流量可能不经过双渡。普通 UDP、QUIC 和 ICMP 不走该 TCP 代理。

### 如何选择

普通入口的[智能分流](docs/policy.md)默认让内网和已识别的大陆目标直连，已识别的境外目标使用代理。未知目标可先直连，仅在尚未交付业务数据且 TCP 建链失败符合条件时转代理。入口内部的[自动选路](docs/routing.md)只在同一出口身份下切换新连接；不会重放已发送的请求，也不会把强制代理降级为直连。

本地 TUN 的[策略组](docs/local-tun.md#策略组)选择的是已有入口，不改变它们各自的锁线。启用推荐方案后，未匹配流量默认走代理，而非先尝试直连。

系统代理只影响遵守设置的应用；透明代理可以使用系统实际提供的应用与域名信息。远端 IP 隧道按目标 IP 路由，不能据共享 IP 推断域名。旧 TCP 出口可继续使用；[UDP 与 IP](docs/packet.md)需要新版出口开启相应能力。

## 迁移与维护

- [配置备份与换机恢复](apps/macos/docs/backup.md)：配置和身份材料分别保管。新设备需重新关联身份并完成登录。
- [从旧应用或独立客户端迁移](apps/macos/docs/migration.md)：区分已保存的应用配置和命令行启动参数，逐路验证并保留回退途径。不要复制 PID 或控制套接字。
- [Linux IP 出口](docs/linux-tun.md)：权限、双栈转发、NAT、MTU 和恢复。获授权的 UU 主控端能独立映射 Linux 可达的其他 TCP 目标；`--allow-target` 仅限制经过内层 TCP 出口的请求。
- [架构与专题导航](ARCHITECTURE.md) · [上线、升级与恢复](docs/operations.md) · [开发与验证](CONTRIBUTING.md) · [更新记录](CHANGELOG.md) · [项目规则](AGENTS.md)

## 项目单元

- [macOS 控制台与系统扩展](apps/macos/ARCHITECTURE.md)
- [代理内核](core/README.md)
- [UU 传输工作区](transports/uu/README.md)
- [GNU Linux 出口包](docs/linux.md)
- [Linux 身份工具](packaging/linux/identity/Cargo.toml)
- [本地 TUN 的协议栈与选路引擎](networking/local-tun/Cargo.toml)
- [规则解析器](networking/rule-import/Cargo.toml)与[规则来源](networking/rule-sources/Cargo.toml)
