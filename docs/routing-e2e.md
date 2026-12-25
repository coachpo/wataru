# 策略与线路隔离验收 · 2026-12-24

调整分流、健康判定、锁定和学习时，根据目标和实际解析端点选取以下场景；仅比对规则函数的返回值不足以证明路径。 这是工作树或构件记录，未标记为整库提交通过。

在 OrbStack 一次性 Linux arm64 容器中使用 Node.js v26.15.1、`--network none`、独立状态目录和公开 TLS 材料。下列进程检查通过真实桌面控制适配器、监管者、worker 或直接的客户端模块运行。没有改动本机网络。目标域名是受控的解析输入，不连接同名公网服务。

## 可观察的路径

- [业务入口](../core/test/routing.test.js)：三个 HTTP 站点监听同一端口、分别绑定 `127.0.0.1`、`127.0.0.2`、`127.0.0.3`。通过[独立进程的解析夹具](../core/test/fixtures/route-lookup.js)记录查询。随包库识别的 `www.baidu.com` 与 `known.local` 仅在本地查询并抵达第一个站点，`github.com` 仅由指定出口解析并抵达第二个，强制另一身份的目标只抵达第三个。比较站点和两侧的解析记录、活动与关闭事件、直连和代理流量。这里的 system 参数验证受管入口的配置，不说明 macOS 已把应用引向它。
- 提交一个收到 HTTP 503 的 POST 和一个收到源站中断的 POST，分别只到达一次，无事后切线。未分类目标在隔离网络直连不可达时先尝试代理，后续使用临时记录；切网、清除后重新尝试直连。强制直连失败时不访问出口。额外用受控错误分别验证 `ETIMEDOUT`、`ECONNRESET`、`ECONNREFUSED`；不把 DNS 超时算作拨号超时。
- 固定入口下全局直连和回环地址不能改变出口语义。让出口明确拒绝与本地同名目标，检查真实 OPEN 拒绝及本地目标零访问，并检查固定模式不能误开系统代理、透明代理或 TUN。
- [透明代理本机桥](../core/test/bridge.test.js)：通过经证书和独立令牌认证的本机 `twinferry/local-2` 通道传入相同域名和端口、两个不同的应用标识。实际 TCP 与 UDP 字节分别只到达本地和指定非默认出口，上传与回包都比对；观察 `action`、`app`、`ruleID`、`routeID` 及不含帧头的计量。停用指定出口时，两个协议均得到 `ECONNREFUSED`，另一条可用线路和本机都没有新增目标访问或解析。应用标识来自夹具，不代表 Apple 在真实流上一定提供它。
- [DNS](dns-e2e.md)独立测试 A/AAAA、出口 DNS、共享 IP、负缓存、过期、授权失败、切网与运行中重载。IPv4-mapped 和带 zone 的外层拨号与 v6 固定目标编码分开校验。

## 故障与资源

- [传输池](../core/test/transports.test.js)、[诊断](../core/test/transports-probe.test.js)：组件替身与真实 TCP/TLS 出口核对登录、错误、状态、监管、取消和回收。UU 优先、Cloudflare 优先分别验证故障后新业务到另一目标，恢复后回切；两条都失败时不降级，runID 与本地端口不变。锁定、首选证书过期、错误凭据和目标拒绝时，健康备用端点不收到业务。实际厂商组件另见 [UU](uu-e2e.md)、[Cloudflare](transports.md#离线验证)。
- [选择器](../core/test/route-selection.test.js)注入明确的认证时延、抖动与恢复样本验证排序。这不是实测线路 RTT。对等待助手、正在拨号和迟到返回三种时序切网，必须取消旧候选，不能通过新锁定之外的线路。备用端点抖动不能取消无关的本地 DNS；传输分配的时间片不能截短目标拨号剩余期限。单连接上限的实际出口允许首个业务连接，不由并发健康检查抢占。
- [真实虚拟接口](../tests/network/managed-tun.js)在激活 IP 会话后订阅路由；切网若锁定另一条不可用的线路，原备用会话关闭，新会话返回错误而不继续沿用备用。对允许的同一线路，保留会话并更新排除表。见[Linux TUN 验收](linux-tun-e2e.md)。
- 等待本机桥 READY 时取消，真实 v6 TLS 对端不再收到目标，v7 的 UDP / IP 对端收到 `ERR_PACKET_CANCELLED`。应用 TCP 已经交接后的半关闭仍允许接收反向数据。对原版和现版的额外方向性检查见[协议验收](protocol-e2e.md)。

## 复验

按[容器指南](../CONTRIBUTING.md#验证命令)放入当前源码副本，包含 `core/test/fixtures`、`networking` 和完整 `rules`。在容器内运行：

```bash
bin/test-policy
bin/test-dns
cd core
node --test test/routing.test.js test/route-selection.test.js test/bridge.test.js \
  test/transports*.test.js test/desktop-control.test.js
```

以上未执行远程账号登录、真实 Apple 透明流接管、网络服务偏好写入或跨网切换，不用这些结果代替[真机检查](live-e2e.md)。
