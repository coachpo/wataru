# 分流与线路选择验收

在[断网容器](../CONTRIBUTING.md#验证命令)内使用公开夹具和受控解析结果。目标域名只作分流输入，不访问公网。先核对规则决定，再对照两侧的解析记录、实际接收请求的进程和流量计数。

```bash
bin/test-policy
bin/test-dns
bin/test-core -p wataru-config -p wataru-routing -p wataru-client -p wataru-transports -p wataru-supervisor -p wataru-app
```

真实入口与出口进程的检查另在[网络实验容器](network-e2e.md#复现)中运行 `bin/test-network bridge`。脚本给仅有回环接口的网络空间临时添加普通目标地址，以免回环直连规则掩盖分流结果。

## 可观察的路径

- [业务选路](../core/crates/routing/tests/routing/)：用同一端口上的不同目标区分直连和两个出口，核对实际查询和请求。强制线路不可用时，本机和其他出口均不得新增目标访问或解析。固定 TCP 目标始终由出口拨号。
- [运行中切换](../core/crates/client/tests/engine.rs)：两个出口各有身份、凭据和解析器，同一个监听先后使用本机直连和两个出口。每次更换后核对目标、解析器和另一个出口的计数：新请求只到达新出口，旧长连接仍能收发，已提交的 POST 只到达一次，候选失败、取消和连续切换都不影响原来的路径。
- [同机出口](../hosts/app/tests/exits.rs)：用完整可执行文件签发身份、启动出口和入口。分别停止一方，另一方不受影响；凭据或 CA 属于另一个出口时，目标收不到任何连接。
- [双线路 HTTP](../tests/integration/bridge.py)：两条线路都通过认证探测后，目标收到完整 POST 再返回 503 或在应答前断开。入口应分别返回 503 和 502。按唯一正文、目标连接和两侧出口日志核对每次只交付一次，备用线路没有访问该目标。
- [模拟扩展](../tests/integration/bridge.py)：同一地址和端口的 TCP、UDP 按应用分别直连和走指定线路。停掉指定出口但保留目标监听，两个协议都应各有一次对应的失败事件，不能新增目标连接或报文。另按 [DNS 验收](dns-e2e.md)重载规则，让同一域名依次走出口 TCP、原解析器 UDP、出口 TCP，逐次核对查询进程、次数和报文字节。
- [选择器](../core/crates/routing/src/)：控制认证时延、抖动、故障和恢复。切网取消失效候选，迟到结果不能越过新的锁定范围；备用线路波动不能取消无关直连 DNS。
- [线路池](../hosts/transports/tests/components/)：只重启崩溃组件，不改变入口实例和监听；没有变化的线路沿用组件，不再使用的等连接结束后停止，正在使用的 UU 登录不被抢占。[监管者](../hosts/supervisor/tests/processes/switching.rs)另查切换回执、进程退出和迟到请求。分别验证 UU、Cloudflare 及通用 TCP 的进程归属；[双组件互通](uu-e2e.md#真实双组件离线双线路)另用真实程序复验。

[系统接管](live-e2e.md)另行验证。合成应用标识、受控认证时延和模拟线路故障不能代替系统元数据、实网 RTT 或实际切网。
