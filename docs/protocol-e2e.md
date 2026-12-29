# Wataru 隧道协议验收

## 复现

在[断网容器](../CONTRIBUTING.md#验证命令)的仓库副本运行，只使用公开 TLS 夹具。多进程检查要监听 53 端口，另加 `--add-host only-at-exit.test:127.0.0.1`；`$binaries` 是[网络实验](network-e2e.md#复现)构建的目录。

```bash
bin/test-core
WATARU_CORE="$binaries/wataru-core" "$binaries/wataru-lab" transport
```

## 协商与交接

| 通道 | 独立检查 |
|---|---|
| [TCP](../core/docs/tcp.md#线上协议) · `wataru/tcp-1` | [多进程检查](../tests/lab/src/transport.rs)并发发送 SOCKS5、CONNECT、HTTP POST 和固定 TCP 流量，逐字节比对响应与目标接收次数。让出口拒绝固定目标，确认不会改为本机拨号。[独立 Python 实现](../tests/integration/wire.py)逐字节核对两端的线上内容，包括任意分段、心跳和半关闭。 |
| [数据报和 IP](packet.md) · `wataru/packet-1` | 同一份独立实现核对认证、能力、报文边界和取消；对端没有协商出数据报协议时，客户端不发送凭据。[出口用例](../core/crates/server/tests/)另查 MTU 和截断。关闭相应能力时应明确失败，不解析业务目标、不启动设备、不改用 TCP。 |
| [本机桥](control.md#系统扩展) · `wataru/local-1` | [独立的扩展实现](../tests/integration/bridge.py)检查本代叶证书、独立令牌和确认顺序，由 `bin/test-network bridge` 运行。错误、截断或提前到达的请求不得访问目标；入口换代沿用监管者的身份，监管者重启后全部更换。 |

两种出口协议均须先校验证书身份与对应 ALPN，再发送 AUTH（版本字节 `01`）。服务端在认证成功且完整解析 OPEN 前对目标零访问。单独验证本机桥不能替代[独立 Swift 进程与包内内核的握手](macos-e2e.md)。

## 取消与回收

[隧道](../core/crates/tunnel/tests/)和[出口](../core/crates/server/tests/)的用例让中间的转发不传播 FIN。分别在等待认证、目标解析和业务传输期间撤销：握手取消不得发出 OPEN，迟到解析不能触发拨号，已建立的数据报或 IP 会话须释放资源。用管道替身检查报文边界和异常退出；真实接口回收见 [Linux TUN 验收](linux-tun-e2e.md)。
