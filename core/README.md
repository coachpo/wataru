# simple-tunnel

在入口电脑运行客户端，给本机应用提供 SOCKS5、HTTP 和 HTTPS CONNECT 代理，或把本地端口固定转发到一个 TCP 服务。出口电脑上的服务端负责解析域名并连接目标。两端通过 TLS 1.3 传输，一个可用的 TCP 转发端口就能把它们连起来。

```text
入口电脑                                                   出口电脑
应用 → 本地入口 client.js ═══ TLS 1.3 经 TCP 转发 ═══ server.js → 目标
       127.0.0.1:57724                                  127.0.0.1:57723
```

几种转发方式可以独立使用，都无需在出口开放公网入站端口。转发工具无需隧道服务器私钥、客户端凭据或应用明文。

| 选择 | 客户端连接的位置 | 操作说明 |
| --- | --- | --- |
| Mac 控制台内置的 UU 远程 | 由控制台自动建立，不需要官方客户端或端口映射 | [在 Mac 上登录并选择 Linux 设备](docs/macos.md#内置-uu-远程) |
| Cloudflare Tunnel | 入口电脑的 `cloudflared access tcp` 监听端口 | [配置两端 cloudflared、隧道与应用](docs/cloudflare.md) |
| UU 官方客户端或其他 TCP 端口映射 | 映射工具提供的本地地址和端口 | [设置映射关系、启动并验证](docs/port-mapping.md) |

## 开始使用

1. 两台电脑均准备完整项目（包括 `src/` 目录）和 Node.js `^24.22.1 || ^26.12.1`。命令行无需构建或 `npm install`。以下命令从项目根目录执行。
2. 按[身份与凭据](docs/identity.md)准备证书、可信 CA 和一份随机客户端凭据。
3. 选择上表的一条链路，依次启动出口服务、转发工具和入口客户端。应用只连接客户端的本地监听端口。

**选择入口模式**：默认由应用通过代理协商目标。若应用不支持代理，或只需访问一项服务，在客户端用 `--target` 指定出口要连接的地址，应用像访问本机服务一样直接连接。要从出口强制限制目标，另在服务端设置 `--allow-target`。参见[固定 TCP 映射：本地 18080 到出口 8080](docs/port-mapping.md#固定-tcp-映射)。

### Mac 入口

使用 macOS 14 或更高版本时，可用原生控制台代替手动启动 `client.js`。构建需要 Swift 6 工具链、Rust，以及同级目录中的 [uu-transport](https://github.com/coachpo/uu-transport) 源码。不要另外启动占用同一端口的客户端。

```bash
bin/build-macos
open "apps/macos/.build/Simple Tunnel.app"
```

按[首次配置](docs/macos.md#首次配置)选择本地 Node、项目、出口身份、线路和入口模式。菜单栏可启停本地入口、切换线路、检查链路和复制应用配置。控制台管理内置的 UU 连接，不接管 cloudflared 等外部转发工具或系统代理。出口仍运行 `server.js`；使用 UU 线路时，Linux 上另外运行 `uu-host`。

### 命令行入口

如果两个角色在同一台电脑，可直接运行下面的例子。使用身份指南中的文件和证书名，分别在两个终端启动。

```bash
D="$HOME/.simple-tunnel/identity"
node server.js --cert-file "$D/server-chain.pem" --key-file "$D/server-key.pem" --token-file "$D/client.token"
```

```bash
D="$HOME/.simple-tunnel/identity"
node client.js --server 127.0.0.1:57723 --server-name exit.tunnel.test --ca-file "$D/ca.pem" --token-file "$D/client.token"
```

在另一终端验证应用访问。使用 `--socks5-hostname` 可以把目标域名交给出口。

```bash
curl --noproxy "" --socks5-hostname 127.0.0.1:57724 https://example.com/
curl --noproxy "" --proxy http://127.0.0.1:57724 http://example.com/
curl --noproxy "" --proxy http://127.0.0.1:57724 https://example.com/
```

## 使用边界

- 两种本地入口都无认证，默认只绑定回环。应用自行解析成 IP 的目标，代理只能转交 IP。应用到目标之间需要机密性时请使用 HTTPS 等应用协议。
- 支持 TCP CONNECT、IPv4、IPv6 和域名。没有 UDP、QUIC、SOCKS BIND、传输多路复用或多用户授权。
- 固定 TCP、SOCKS5 和 CONNECT 每条连接独立建隧道；普通 HTTP 代理每个请求独立建隧道。已中断的请求不会自动重放。转发链路可用后，应用可直接发起新请求。

[文档导航](docs/README.md) · [参数、启停和排障](docs/operations.md) · [架构与协议](docs/architecture.md) · [安全边界](docs/security.md) · [开发与验证](CONTRIBUTING.md)
