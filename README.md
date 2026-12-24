# TwinFerry · 双渡

TwinFerry 是自托管的原生 macOS 代理客户端和 Linux 出口。可以用 UU 远程、Cloudflare Tunnel，或已有的 TCP 通道连接同一出口。App 内置 [Node.js 26 LTS](packaging/runtime/README.md)、代理内核、uu-client、cloudflared 和离线规则库。Linux 只需一份对应架构的软件包。

**先选接管方式，再选分流策略。** 希望浏览器按域名分流，可以先用手动或系统代理；希望按来源应用处理 TCP / UDP，选透明代理；需要传送原始 IPv4 / IPv6 包，在 Linux 上准备 IP 出口后选 TUN。全机接管与全局代理是两个不同的选项。

当前版本号见 [VERSION](VERSION)。本地候选只有 arm64，Intel 构建和验证由原生 CI 完成，尚未运行。本地临时签名应用不具备系统扩展部署条件。透明代理、DNS Proxy 与 Packet Tunnel 必须使用匹配签名、能力和系统批准的构建。请先查看[当前验收范围](docs/acceptance/README.md)，本地包不是已公证的正式发行版。

## 快速开始

1. **设置出口。** 在 GNU Linux 上按[安装说明](docs/linux.md)校验并解压软件包，在解压后的 `twinferry/` 目录运行以下命令。此例使用 UU，扫码后由同一用户启动服务：

   ```bash
   bin/twinferry setup --uu
   bin/twinferry uu login
   bin/twinferry start
   bin/twinferry doctor
   ```

   只用 Cloudflare 或已有转发器时不需要 UU 登录。两条线路也可并用，见[线路配置](docs/transports.md)。只将 `ca.pem` 和 `client.token` 安全交给 Mac，服务器私钥留在出口。不要将出口私有 CA 设为系统根证书。

2. **在 Mac 配置身份和线路。** 使用 macOS 14 或更高版本。打开 [TwinFerry.app](docs/macos.md)，按向导填写 Linux 输出的服务器名称、证书与凭据。在「出口与线路」中添加 UU 远程，选择设备和设备上的出口端点（默认 `127.0.0.1:57723`）。添加 Cloudflare 时填写已发布的 Tunnel 主机名，不是证书名或本机端口。

3. **启用并核对路径。** 从手动代理开始，启动服务并检查链路。默认地址为 `127.0.0.1:57724`，可使用 SOCKS5h、HTTP 或 CONNECT。到「连接」核对实际目标、命中规则、直连或代理、出口和线路。确认后再选[接管和 DNS](docs/capture.md)。停止服务前先恢复本次接管；仅关闭控制台可保留后台和菜单栏。

### 选择流量路径

| 接管方式 | 作用范围 | 边界 |
|---|---|---|
| 手动 | 应用主动使用 SOCKS5 / HTTP / CONNECT | 固定 TCP 入口另选，目标始终在 Linux 侧拨号 |
| 系统代理 | 所选网络服务上遵守系统代理的应用 | 保留例外，不能接管所有应用或 UDP |
| 透明代理 | 系统交付的 TCP、UDP 流 | 来源应用、域名按实际可取得的信息匹配；独立 DNS 代理需明确启用 |
| TUN | 目的路由进入 Packet Tunnel 的双栈 IP 包 | 在接管前排除直连和外层地址；已接管的包全部发往真实 Linux 接口，不在本机折返 |

[智能分流](docs/policy.md)默认让内网和已识别的中国大陆目标直连，已识别的境外目标使用代理。未知目标可以先直连、仅在符合条件的 TCP 建链失败时再尝试代理。用户规则优先于自动学习；故障不会使强制代理的目标改走直连。可切换全局代理、自动代理、自定义规则或全局直连。TUN 按 IP 路由工作，不能把共享 IP 当成一个确定的域名，应用规则应使用透明代理。

[自动选路](docs/routing.md)只在同一身份下选择合适的线路。旧连接可能中断，不重放已发送的应用请求。旧 TCP 出口继续使用 `simple-tunnel/6`；透明 UDP、完整 IP 隧道需要升级到支持 [twinferry/7](docs/packet.md) 的出口并开启相应能力。QUIC 作为 UDP 或 IP 载荷传输，外层 TCP 丢包会影响后续数据报。

## 迁移与维护

- [从 Simple Tunnel 导入](docs/migration.md)：先停旧服务，导入只处理已保存的业务配置。原手动 Cloudflare 和外部 UU 映射按通用 TCP 处理，内置 UU 保留设备并重新扫码。不要复制 PID 或控制套接字。
- [Linux IP 出口](docs/linux-tun.md)：权限、双栈转发、NAT、MTU 和恢复。获授权的 UU 主控端能独立映射 Linux 可达的其他 TCP 目标；`--allow-target` 仅限制经过内层 TCP 出口的请求。
- [文档导航](docs/README.md) · [源码客户端和服务端](core/README.md) · [独立 UU](transports/uu/README.md) · [开发与验证](CONTRIBUTING.md) · [旧项目退役准备](docs/retirement.md)
