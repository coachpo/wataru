# TwinFerry 代理内核

本目录提供手动代理、固定 TCP 入口、TLS 隧道两端和桌面监管。日常使用建议安装 [TwinFerry.app](../apps/macos/docs/operations.md) 和 [Linux 统一出口包](../docs/linux.md)，不必单独运行以下程序。已有出口可以继续通过 `simple-tunnel/6` 转发 TCP。使用 UDP 或 IP 隧道需要同时支持 [`twinferry/7`](../docs/packet.md) 并开启相应能力。

## 从源码运行 TCP 代理

1. 在完整的 TwinFerry 工作树中，用 [Rust](Cargo.toml) 1.100 或更高版本和 C 编译器从仓库根构建内核：

   ```bash
   cargo build --locked --release --manifest-path core/Cargo.toml -p twinferry-app
   ```

   入口和出口是同一个可执行文件 `core/target/release/twinferry-core` 的不同角色。下文两个终端均先从仓库根执行 `cd core`。

2. 按[身份与凭据](docs/identity.md)准备出口证书、可信 CA 和独立客户端凭据。示例用私有 CA、证书 DNS 名 `exit.tunnel.test` 和同机回环。不要使用仓库中的公开测试材料部署服务。
3. 分机运行时，请先确认[传输线路](../docs/transports.md)能把入口端的 TCP 连接送到出口监听点。已有[端口映射](docs/port-mapping.md)或[外部 Cloudflare 转发器](docs/cloudflare.md)时，将下方 `--server` 改成入口实际拨号地址；`--server-name` 则必须匹配出口证书。

出口终端：

```bash
D="$HOME/.simple-tunnel/identity"
target/release/twinferry-core server --cert-file "$D/server-chain.pem" --key-file "$D/server-key.pem" --token-file "$D/client.token"
```

入口终端：

```bash
D="$HOME/.simple-tunnel/identity"
target/release/twinferry-core client --server 127.0.0.1:57723 --server-name exit.tunnel.test --ca-file "$D/ca.pem" --token-file "$D/client.token"
```

应用连接 `127.0.0.1:57724` 即可使用 SOCKS5、普通 HTTP 或 HTTPS CONNECT。用 `curl --noproxy "" --socks5-hostname 127.0.0.1:57724 https://example.com/` 传递域名，再对照出口目标记录和响应。更多检查、后台启停和超时设置见[运行手册](docs/operations.md)。

## 入口与路径

- **手动代理**：未指定 `--policy-file` 时，`client` 角色将目标交给出口解析和连接。要对普通代理请求按[分流规则](../docs/policy.md)选择直连或代理，追加 `--policy-file /absolute/path/policy.json`。此命令只配置一条 TCP 线路，不管理 UU 或 Cloudflare 进程；[多线路选择](../docs/routing.md)由桌面端配置。
- **固定 TCP**：指定 `--target 127.0.0.1:8080` 后，本地端口不再接受代理协商；目标是**出口机**上的服务，任何分流策略都不会将其改为本机直连。客户端选定目标不能代替服务端的 `--allow-target`。见[完整示例](docs/port-mapping.md#固定-tcp-映射)。
- 两种入口默认只绑定回环，不验证本地使用者。SOCKS5 只接受 TCP CONNECT，不实现 BIND 或 UDP ASSOCIATE。每条 SOCKS5、CONNECT 和固定 TCP 连接、每个普通 HTTP 请求独立建链；不重放已经交接的业务。
- [系统代理、透明代理和 TUN](../apps/macos/docs/capture.md)不是命令行监听开关。透明流使用系统提供的目标与应用信息；Packet Tunnel 按系统目的路由决定接管范围，已接管的 IP 包送往真实 [Linux IP 出口](../docs/linux-tun.md)。各方式的解析位置详见 [DNS](../docs/dns.md)。

[模块与文档入口](ARCHITECTURE.md) · [TCP 协议](docs/tcp.md) · [安全边界](../docs/security.md) · [内核回归](CONTRIBUTING.md) · [全仓贡献](../CONTRIBUTING.md)
