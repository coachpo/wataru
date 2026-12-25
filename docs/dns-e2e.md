# DNS 隔离验收

变更报文处理、缓存、解析位置或出口查询时重跑。两个域名使用相同地址不表示服务相同；用解析器实际收到的请求和返回字节判定路径，不以日志里的规则名称代替流量验证。

- **最近通过提交**：`af58a9ad05adc5241d2f2c5fe67d0d81a79b5e5a`。2026-12-25 UTC，原生 Linux arm64 容器，`--network none`，公开测试证书。

## 结果

- [bin/test-dns](../bin/test-dns) 24 项通过，无跳过：A/AAAA、单栈空应答、PTR、IDNA、共享地址、TTL 与负缓存、EDNS、截断、错误事务、超时、失效竞争和淘汰次序。
- 按策略选择解析位置属于[选路](../networking/routing/tests/routing/dns.rs)，由 `bin/test-core` 执行：大陆、境外、局域网、未分类和应用规则各自的解析器只收到应收的查询；规则重载和切网后重新判定；系统解析尚未返回时耗尽直连预算，错误为 `ETIMEDOUT`、阶段 `DNS`，不启动代理重拨。
- [本机桥](../tests/integration/bridge.py)使用真实监管者、入口与出口。扩展仅在明确收到直连决定后才能自己查询；代理分支通过认证后的 v6 隧道向出口一侧的解析器查询。
- 旧出口互通：由现行选路分别经原版 5.0.0、1.0.0 旧内核和现行内核的出口查询，A、AAAA 各 32 个不同事务。第一个解析器拒绝连接后改用下一个；应答逐字节相同，合成解析器恰好收到 64 次，没有重复提交，本机没有解析过这些名称。结果 三种出口都通过。

收齐应答后要结束请求方向并排空，成功的查询不得留下 `隧道被截断：双向应用 END 完成前 TLS 已结束`。

未启用真实 Apple DNS 或透明代理扩展，未验证系统实际提供的应用元数据、其他 DNS 配置恢复、真实接入网络、睡眠唤醒及 UU/Cloudflare 路径。

## 复现

`bin/test-dns` 和 `bin/test-core -p twinferry-routing` 按[验证命令](../CONTRIBUTING.md#验证命令)运行。对照独立运行的出口时，出口使用公开夹具证书和全 9 的 32 字节凭据，并能连接 `127.0.0.53:53` 上的 TCP 解析器，步骤见[用例说明](../networking/routing/tests/routing/compatibility.rs)：

```bash
EXIT_PORT=端口 cargo test --locked --manifest-path core/Cargo.toml -p twinferry-routing --test routing -- --ignored
```
