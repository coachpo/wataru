# 分流与线路选择验收

在[断网容器](../CONTRIBUTING.md#验证命令)内使用公开夹具和受控解析结果。目标域名只作分流输入，不访问公网。先核对规则决定，再对照两侧的解析记录、实际接收请求的进程和流量计数。

```bash
bin/test-policy
bin/test-dns
bin/test-core -p wataru-routing -p wataru-transports -p wataru-app
```

按应用分流的检查属于 `bin/test-network bridge`，需要[网络实验容器](network-e2e.md#复现)。

## 可观察的路径

- [业务入口](../networking/routing/tests/routing/)：用同一端口上的三个回环目标区分直连和不同出口。HTTP 503 或响应中途断开时，POST 只到达一次。固定 TCP 目标始终由出口拨号。
- [应用分流](../tests/integration/bridge.py)：给同一目标传入不同应用标识，同时检查 TCP 与 UDP。强制线路不可用时，本机和其他出口均不得新增目标访问或解析。
- [选择器](../networking/routing/src/)：控制认证时延、抖动、故障和恢复。切网取消失效候选，迟到结果不能越过新的锁定范围；备用线路波动不能取消无关直连 DNS。
- [传输池](../core/crates/transports/tests/components/)：只重启崩溃组件，不改变入口实例和监听。分别验证 UU、Cloudflare 及通用 TCP 的进程归属；[双组件互通](uu-e2e.md#真实双组件离线双线路)另用真实程序复验。

[系统接管](live-e2e.md)另行验证。合成应用标识、受控认证时延和模拟线路故障不能代替系统元数据、实网 RTT 或实际切网。
