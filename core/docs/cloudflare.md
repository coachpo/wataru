# 手动管理外部 Cloudflare 转发器

[文档导航](../ARCHITECTURE.md) · [身份与凭据](identity.md) · [运行手册](operations.md)

使用 [TwinFerry 内置 Cloudflare](../../docs/transports.md#cloudflare-与-access) 时，Mac 填写 Tunnel 主机名，Linux 按[出口管理](../../docs/linux.md#cloudflare)配置专属连接器，**不需要**手动启动下列转发器。若已有由其他程序维护的本机转发端口，请在 Mac 选择「Cloudflare → 外部客户端」，不要重复启动它。

下文仅用于运行源码及自行维护 `cloudflared` 的场景。出口连接器主动向 Cloudflare 建立连接，入口电脑上的 `cloudflared access tcp` 提供本地 TCP 端口。TwinFerry 的 TLS 从入口客户端一直延伸至出口服务端。

```text
入口应用 → 127.0.0.1:57724 客户端
             ↓
           127.0.0.1:57725 cloudflared access tcp
             ↓
           tunnel.example.com 对应的 Cloudflare Tunnel
             ↓
出口       cloudflared → 127.0.0.1:57723 服务端 → 目标
```

## 准备两台电脑

- 两端都按[源码入口](../README.md#从源码运行-tcp-代理)构建内核，并安装 [cloudflared](https://developers.cloudflare.com/tunnel/downloads/)。运行内核的终端先从仓库根执行 `cd core`。用 `target/release/twinferry-core version` 和 `cloudflared --version` 检查环境。
- 按[身份与凭据](identity.md)准备 `$HOME/.simple-tunnel/identity`。示例用私有 CA 和证书身份 `exit.tunnel.test`。使用自己的证书时替换该值，使用公共 CA 签发的证书时省略 `--ca-file`。
- 准备由 Cloudflare 管理的可用域名和远程管理的 Tunnel。将下文的 `tunnel.example.com` 替换为自己的路由主机名。确认两端能访问对应服务，出口能解析并连接目标。

## 启动出口服务

在出口电脑的第一个终端运行，等待日志出现 `隧道服务器已监听 127.0.0.1:57723`。

```bash
D="$HOME/.simple-tunnel/identity"
target/release/twinferry-core server --host 127.0.0.1 --port 57723 \
  --cert-file "$D/server-chain.pem" --key-file "$D/server-key.pem" \
  --token-file "$D/client.token"
```

## 配置路由并启动出口连接器

1. 在 Cloudflare 控制台选择目标 Tunnel，或按[设置指南](https://developers.cloudflare.com/tunnel/get-started/)创建远程管理的 Tunnel。连接器须能访问出口服务。本例两个程序运行在同一主机、同一网络空间。
2. 按所需的访问范围配置该主机名的 [Access 策略](https://developers.cloudflare.com/cloudflare-one/access-controls/applications/non-http/cloudflared-authentication/arbitrary-tcp/)。发布路由会提供公网主机名，访问策略与 TwinFerry 的客户端认证各自独立。
3. 配置 **Published application** 路由。主机名填 `tunnel.example.com`，服务类型选 **TCP**，地址填 `127.0.0.1:57723`，完整服务 URL 为 `tcp://127.0.0.1:57723`。不要选择 HTTP 或 HTTPS 源站。
4. 将 Cloudflare 提供的连接器令牌单独存入出口电脑上受保护的 `$HOME/.cloudflared/connector.token`。已由系统服务运行的连接器只需核实状态。需要前台启动时，在出口第二个终端执行以下命令。

```bash
env -u TUNNEL_TOKEN -u TUNNEL_TOKEN_FILE \
  cloudflared tunnel run --token-file "$HOME/.cloudflared/connector.token"
```

`--token-file` 需要 cloudflared 2025.4.0 或更高版本。两个程序都识别名为 `TUNNEL_TOKEN` 和 `TUNNEL_TOKEN_FILE` 的环境变量。请隔离两个进程的环境，连接器只使用 Cloudflare 的令牌，TwinFerry 内层隧道只使用 `client.token`。参数见[连接器运行选项](https://developers.cloudflare.com/tunnel/reference/run-parameters/#token-file)。

在控制台确认连接器已连接且路由指向正确的 TCP 端口。这个状态只说明连接器与平台之间的连接情况。

## 启动入口转发器和代理

在入口电脑的第一个终端运行转发器并保持运行。使用 Access 时，按提示在浏览器完成授权。若身份会话到期，按策略重新认证。

```bash
env -u TUNNEL_TOKEN -u TUNNEL_TOKEN_FILE \
  cloudflared access tcp --hostname tunnel.example.com --url 127.0.0.1:57725
```

在入口电脑第二个终端运行客户端。这里特意给跨网建链留出 45 秒，服务端目标拨号仍用默认的 15 秒。

```bash
D="$HOME/.simple-tunnel/identity"
target/release/twinferry-core client --host 127.0.0.1 --port 57724 --server 127.0.0.1:57725 \
  --server-name exit.tunnel.test --ca-file "$D/ca.pem" \
  --token-file "$D/client.token" --connect-timeout 45000
```

`--server` 是入口转发器的监听地址，`--server-name` 必须匹配出口的服务器证书。应用使用 `57724`，不能把转发器端口 `57725` 配成 SOCKS 或 HTTP 代理。

## 检查和运行

在入口第三个终端依次验证 SOCKS5、普通 HTTP 和 CONNECT。可将示例地址换成出口确实能访问的测试站点。检查退出码和预期正文，同时核对出口日志里的目标。需要查看响应头时追加 `--include`。

```bash
curl -fsS --noproxy "" --max-time 75 --socks5-hostname 127.0.0.1:57724 https://example.com/
curl -fsS --noproxy "" --max-time 75 --proxy http://127.0.0.1:57724 http://example.com/
curl -fsS --noproxy "" --max-time 75 --proxy http://127.0.0.1:57724 https://example.com/
```

- 前台进程在对应终端用 Ctrl+C 停止，重新执行启动命令即可重启。完全停用专属链路时，先停客户端和入口转发器，再停专属出口连接器和服务端。共享连接器可能承载其他路由。
- 长期运行时，两个角色与两端转发器应分别由各自的进程管理工具维持。TwinFerry 不接管手动启动的 cloudflared。转发器或网络恢复后发起新的检查请求即可，无需为刷新链路重启代理。
- 检查失败时，从本地监听、Access 登录、连接器状态、路由类型和地址、隧道身份与认证、目标 DNS 和拨号依次定位。参见[运行手册](operations.md)。
- 此 TCP 路由通过 WebSocket 承载。[Cloudflare 的路由说明](https://developers.cloudflare.com/tunnel/concepts/routing/)对长连接另有建议。心跳不能保证平台持续保留某条连接；外层有序传输也会影响[内层数据报](../../docs/packet.md#业务报文)的延迟。
