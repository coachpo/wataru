# 内核贡献与回归

从仓库根执行 `npm --prefix core test`，或在 [全仓隔离环境](../CONTRIBUTING.md#验证命令)使用 `bin/test-core`。跨模块改动必须运行此套件。单文件命令先在隔离源码副本中执行 `cd core`，不要只复制内核而漏掉上层 `networking/` 和 `rules/`。手工双端脚本和成品管理器有不同的环境文件与归属规则。

## 内核不变量

- 每条 SOCKS5 / CONNECT 连接和每个普通 HTTP 请求独立建链。代理目标域名交出口解析；固定 TCP 是出口侧目标，不做业务策略分流。拨号地址与证书身份独立，转发器不参与认证。不要自动重放业务数据。
- 服务端 TLS 握手前的 FIN 要及时回收；校验完成后保留双向半关闭。解析和接管之间保留早到数据与失败状态。精确读取与流式读取互斥。双向 END 前发生的底层关闭按失败处理。END 后只允许空心跳。双向 END 后等待实际 TLS 关闭，等待期仍传播错误。
- 心跳发送与接收计时独立。主动停读由 TCP 排空或 HTTP 进展期限约束。等待对端时，不能把本端写成功当作对端进展。心跳不能刷新业务期限。
- 背压解除后继续发送剩余字节。取消时移除等待监听，当前与排队的写入、结束及 `finished()` 恰好一次收尾。正常源关闭保留对端排空机会。TCP 最后写入排空前不得提前 shutdown，禁止对 TLSWrap 或已请求 shutdown 的 socket 使用 TCP reset。
- 从创建起为 socket 和分帧流保留异步错误监听。拨号完成和实际交接时检查取消与两端状态。未交接的迟到连接要回收，取消后返回的 DNS 结果不能污染缓存。未排空的上游仍占出口名额。
- 普通 HTTP 按请求路由。安全方法组有限并行，其他方法独占。前序正文及响应决定后序请求和 CONNECT 能否开始。提前响应后排空剩余上传或关闭连接。错误行不能混入未完成的报文。

## 按改动选择检查

| 验证范围 | 命令 |
| --- | --- |
| TLS 入口、拨号、证书、ALPN 与授权前副作用 | `node --test test/tls-transport.test.js test/tls-security.test.js` |
| AUTH、控制帧、截断、背压与双向关闭 | `node --test test/tunnel.test.js` |
| 建链、取消、目标交接与 DNS | `node --test test/client-tunnel.test.js test/server-cancel.test.js test/dns.test.js` |
| 固定 TCP 入口、出口目标限制、自指、半关闭与映射恢复 | `node --test test/fixed-forward.test.js` |
| HTTP 逐请求路由、并发顺序、停顿、提前响应和 CONNECT | `node --test test/http-proxy.test.js test/http-failure.test.js` |
| 真实角色进程、代理协议和大流量 | `node --test test/e2e.test.js` |
| 两种 TCP 通路的身份、故障、恢复、资源和慢读行为 | `node --test test/recovery.test.js` |
| 后台启动、状态、退出、退避与重启 | `node --test test/supervision.test.js` |
| 本地控制桥与实例交接 | `node --test test/desktop-control.test.js test/desktop-supervision.test.js` |
| 内置 UU 组件的预检、启动顺序、崩溃与断线恢复、失败归因、登录和停止 | `node --test test/desktop-uu.test.js` |
| 代理及固定建链检查、事件、流量与排空 | `node --test test/desktop-probe.test.js test/desktop-metrics.test.js` |
| 单文件语法 | `node --check client.js`、`bash -n bin/tunnel`、`bash -n tunnel.env.example` |
| 多线路入口、学习、切网与按应用真实落点 | `node --test test/routing.test.js test/route-selection.test.js test/bridge*.test.js` |
| 组件退出、会话恢复和诊断归因 | `node --test test/transports*.test.js` |
| UDP、IP、能力协商与主动取消 | `node --test test/packet*.test.js` |

本机桥变更另按[独立进程验证](../apps/macos/CONTRIBUTING.md#验证边界)核对 Swift 对端。变更出口协议时，用[独立 Python 对端](../tests/packaging/linux.py)核对协商、认证与报文边界。
