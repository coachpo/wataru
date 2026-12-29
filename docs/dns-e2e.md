# DNS 路径验收

## 复现

在[隔离的原生 Linux 容器](../CONTRIBUTING.md#验证命令)内运行 `bin/test-dns` 和 `bin/test-core -p wataru-routing`。双栈查询和扩展的检查按[协议复现](protocol-e2e.md#复现)与[网络复现](network-e2e.md#复现)运行，只保留回环接口，允许测试进程在容器内监听 DNS 端口。用公开 TLS 夹具、合成域名和独立解析器，不访问外部 DNS。

## 判定路径

- [真实进程与模拟扩展](../tests/integration/bridge.py)：只有明确直连才允许扩展自己查询。代理分支须通过认证的 TCP 隧道向出口解析器查询。对同一域名改变应用、网络和规则，分别核对两端查询次数与返回字节。
- [双栈查询](../tests/lab/src/transport.rs)：用 IPv4、IPv6 回环地址分别启动出口解析器，交替发送 A、AAAA。逐个比对事务与应答，确认没有重复请求、直连泄漏或成功应答后的隧道截断。
- [缓存与撤销](../core/crates/dns/tests/)：过期、截断、错误事务或切网前的迟到应答不能复用。出口不可达或取消时不改走本机；断开等待中的扩展连接后，远端查询应释放。
- [目标识别](../core/crates/routing/tests/routing/dns.rs)：共享地址不改变域名规则；解析阶段耗尽预算不能误判为 TCP 拨号失败并转代理。

系统实际提供的应用元数据、DNS 接管和恢复另按[现场清单](live-e2e.md)核验。
