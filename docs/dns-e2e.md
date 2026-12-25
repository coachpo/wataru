# DNS 隔离验收 · 2026-12-24

在 OrbStack 独立 Linux arm64 容器、`--network none`、Node.js v26.15.1 和仓库公开测试证书下验证。两个域名使用相同地址不表示服务相同；用解析器实际收到的请求和返回字节判定路径，不以日志里的规则名称代替流量验证。

[独立克隆](history-e2e.md#独立开发副本)另验了两版出口的双栈 DNS 与常规 DNS 套件。下述吞吐和资源样本为原工作树运行记录。

## 结果

- [bin/test-dns](../bin/test-dns) 29/29 通过，无跳过。含旧出口 DNS 队列和撤销测试 8 项；其余覆盖大陆、境外、局域网、未分类、应用规则、A/AAAA、单栈空应答、双栈拨号、PTR、共享地址、末点与 IDNA、TTL 和负缓存、EDNS、截断、错误事务、超时及切网。系统解析尚未返回时耗尽直连预算，错误为 `ETIMEDOUT`、阶段 `DNS`，未启动代理重拨。
- [控制桥](../tests/dns/bridge.test.js)使用真实监管、客户端与当前服务端。模拟扩展仅在明确收到直连决定后向 `127.0.0.2:53` 发送 UDP。代理分支通过认证后的 v6 TCP 隧道向 `127.0.0.1:53` 查询。核对错误令牌、按应用覆盖、切网重查、已缓存域名随 GeoSite 重载从代理转直连再转回代理、等待时断开释放目标连接、关闭出口后不放行直连。
- [双栈互通](../tests/dns/compatibility.js)分别对原始出口 `a55fe83182269b6cacee4f7c778f04aef53c67a3` 和当前出口运行，各 2/2 通过。每个出口的 IPv4 和 IPv6 合成解析器各收到 128 个不同事务，A/AAAA 各半。总计 512 个查询，逐字节比对响应，直连解析器未收到请求，未出现重复提交和正常完成后的隧道截断。

回归中捕获过旧端的 `隧道被截断：双向应用 END 完成前 TLS 已结束`；收齐应答后结束请求方向并排空，回归要求成功查询不得留下此错误。控制桥的挂起查询在扩展连接普通关闭时曾等到超时，处理 FIN 后普通关闭与 TCP 复位均能撤销。

## 受控短样本

入口调用当前 `createNetwork().dns.answer`，不含 Swift 和控制桥耗时。每轮 4 批、每批 8 个并发查询，共 4 轮；使用不同域名避开缓存。吞吐和延迟包含 TLS、认证、OPEN、TCP DNS 和合成应答。QPS、p95、CPU 显示各轮的最小值至最大值。前者进程含入口和合成解析器，后者为出口；RSS 为第一轮至第四轮排空后的 KiB，CPU 为每轮两进程分别消耗的毫秒。

| 出口和 DNS 地址 | QPS | p95 毫秒 | CPU 入口 / 出口 | RSS 入口 / 出口 | FD 入口 / 出口 |
|---|---:|---:|---:|---:|---:|
| 原始 · 127.0.0.1 | 337–540 | 16.386–32.788 | 40–70 / 40–70 | 76524→82588 / 64500→71288 | 23 / 20 |
| 原始 · ::1 | 451–644 | 15.573–26.634 | 40–70 / 40–70 | 84000→89056 / 64132→71384 | 23 / 20 |
| 当前 · 127.0.0.1 | 445–678 | 13.511–22.625 | 40–80 / 30–60 | 77372→83276 / 63980→71084 | 23 / 20 |
| 当前 · ::1 | 440–667 | 14.78–27.353 | 40–60 / 30–70 | 84600→89736 / 64024→71036 | 23 / 20 |

FD 在四轮排空样点保持一致；RSS 随轮次增加。测试期间还有其他容器在运行，样本短、包含冷启动和运行时内存分配，不据此判断长期内存上界、性能差异或实网速率。未启用真实 Apple DNS 或透明代理扩展，未验证系统实际提供的应用元数据、其他 DNS 配置恢复、真实接入网络、睡眠唤醒及 UU/Cloudflare 路径。

## 复现

从 TwinFerry 仓库根目录执行。两份源码在容器内分别解包到 `legacy/` 和 `core/`，不访问旧仓库目录。只有 `compatibility.js legacy` 需要历史对象；`bin/test-dns` 只依赖当前代码。

```bash
set -eo pipefail
{
  git archive --prefix=legacy/ a55fe83182269b6cacee4f7c778f04aef53c67a3 -- server.js src
  COPYFILE_DISABLE=1 tar --format=ustar -cf - bin/test-dns core/*.js core/package.json \
    core/src/*/*.js core/test/dns.test.js core/test/fixtures/{bridge.js,tls.js,tls-*.pem} \
    networking/*/*.js rules/database.json tests/network/performance-stats.js tests/dns
} | docker --context orbstack run --rm --init -i --network none -w /tmp/project \
  -e HOME=/tmp/user -e TUNNEL_ENV=/tmp/not-used -e TUNNEL_STATE_DIR=/tmp/state \
  -e XDG_STATE_HOME=/tmp/xdg node:26.15.1-bookworm bash -ec '
    tar --ignore-zeros -xf -
    node -v
    bin/test-dns
    node tests/dns/compatibility.js legacy
    node tests/dns/compatibility.js core
  '
```
