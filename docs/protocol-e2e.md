# Wataru 隧道协议验收

## 复现

在[断网容器](../CONTRIBUTING.md#验证命令)的仓库副本运行。使用公开 TLS 夹具并保留 `core/test/fixtures`、`networking`、`rules` 和 `tests/integration`。

```bash
npm --prefix core test
node --test tests/integration/transport.test.js
```

## 协商与交接

| 通道 | 独立检查 |
|---|---|
| [TCP](../core/docs/tcp.md#线上协议) · `wataru/tcp-1` | [多进程测试](../tests/integration/transport.test.js)并发发送 SOCKS5、CONNECT、HTTP POST 和固定 TCP 流量，逐字节比对响应与目标接收次数。让出口拒绝固定目标，确认不会改为本机拨号。 |
| [数据报和 IP](packet.md) · `wataru/packet-1` | [独立字节向量](../core/test/packet-client.test.js)核对认证、能力、MTU 和截断。关闭相应能力时应明确失败，不解析业务目标、不启动设备、不改用 TCP。 |
| [本机桥](control.md#系统扩展) · `wataru/local-1` | [桥测试](../core/test/bridge.test.js)检查本代叶证书、独立令牌和确认顺序。错误、截断或提前到达的请求不得访问目标。[换代测试](../core/test/bridge-identity.test.js)核对监管者重启后身份已更换。 |

两种出口协议均须先校验证书身份与对应 ALPN，再发送 AUTH（版本字节 `01`）。服务端在认证成功且完整解析 OPEN 前对目标零访问。单独验证本机桥不能替代[独立 Swift 进程与包内 Node 的握手](macos-e2e.md)。

## 取消与回收

[转发实验](../core/test/packet.test.js)只转发字节、不传播 FIN。分别在等待认证、目标解析和业务传输期间撤销：握手取消不得发出 OPEN，迟到解析不能触发拨号，已建立的数据报或 IP 会话须释放资源。用管道替身检查报文边界和异常退出；真实接口回收见 [Linux TUN 验收](linux-tun-e2e.md)。
