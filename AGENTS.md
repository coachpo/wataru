# TwinFerry 仓库开发指引

适用于整个项目。项目文档用中文。入口见[文档导航](docs/README.md)，开发和验证命令见[贡献指南](CONTRIBUTING.md)。

## 修改位置（内核文件相对 `core/`）

| 需求 | 首先检查 |
| --- | --- |
| 启动入口与 npm 命令 | `client.js`、`server.js`、`package.json` |
| 本地协议分流与 SOCKS5 | `src/client/main.js`、`src/client/socks5.js` |
| 普通 HTTP、CONNECT、排队和无进展期限 | `src/client/http-proxy.js` |
| 客户端建链期限、失败映射和交接 | `src/client/open-tunnel.js` |
| 出口接入、取消与聚合诊断 | `src/server/main.js` |
| 目标拨号与 DNS 调度 | `src/shared/dial.js`、`src/shared/dns.js` |
| TLS 拨号、服务器工厂、证书与 ALPN | `src/tunnel/tls-transport.js` |
| 认证与存活期限交换 | `src/tunnel/handshake.js`、`src/tunnel/protocol.js` |
| DATA、END、心跳、精确读取和流背压 | `src/tunnel/framed-socket.js` |
| 参数、凭据、信任和运行时范围 | `src/shared/cli.js`、`src/shared/config.js`、`package.json` |
| 地址处理、握手读取与 TCP 排空 | `src/shared/address.js`、`src/shared/socket-reader.js`、`src/shared/relay.js` |
| 监听管理与日志 | `src/shared/service.js`、`src/shared/log.js` |
| 监管与脚本启动 | `daemon.js`、`bin/tunnel`、`tunnel.env.example` |
| 桌面控制、实例归属与预检 | `desktop.js`、`src/control/supervisor.js`、`src/control/session.js`、`src/control/preflight.js` |
| 内置 UU 组件的启动、状态与失败归因 | `src/control/uu.js`、`src/control/transports.js`，Rust 源码在仓库 `transports/uu/` |
| Mac 控制台与应用打包 | `apps/macos/`、`bin/build-macos`、`bin/test-macos` |
| 行为验证与受控转发模型 | `test/*.test.js`、`test/fixtures/`、`test/soak.js`、`test/netem.js` |

外部入口与业务分流分开。策略和地址路由在 `networking/policy/`，DNS 在 `networking/dns/`，线路健康与临时路径在 `networking/routing/`；不要在 Swift 重写规则引擎。原生扩展在 `apps/macos/Extensions/`，Linux 数据面在 `networking/packet/linux/`。两平台共用 `packaging/runtime/` 的固定运行时。仓库根 `VERSION` 是产品版本，不能据此推导内核或历史主机线上协议。

## 实现约束

- CommonJS，Node.js 内置模块，无第三方运行依赖。内核只支持 Node.js 26 LTS，范围以 manifest 和 CLI 校验为准，打包和 CI 版本以 `packaging/runtime/lock.json` 为准。只做原生架构构建、验证；Apple 芯片本机只用 arm64，x64 与 amd64 交给各自的原生 CI。
- [TCP 协议](core/docs/architecture.md#线上协议)固定 TLS 1.3、`TLS_CHACHA20_POLY1305_SHA256`、`simple-tunnel/6` 和 AUTH `0x06`。UDP/IP 用独立 `twinferry/7` 协商，不能无提示回退。变更套件时核对记录用量和 KeyUpdate 支持。协议字段变化必须保证端点准确识别协商结果。
- 校验证书链、预期服务器身份和 ALPN 后才能发送独立客户端凭据。服务器仅在认证成功且完整解析 OPEN 后访问目标。服务端不用 mTLS，不以 TLS 的 `authorized` 判断应用认证。本机桥使用独立 `twinferry/local-2`；核对本代证书后再提交令牌，收到单字节确认前不发目标信息。变更本机桥要验证独立 Swift 进程，不能只依赖 SwiftPM 测试宿主。
- 内置 UU 只提供本机回环上的 TCP 字节流。组件不得获得隧道凭据或私钥，断线由组件自己恢复，进程退出由监管者恢复，不另建重连循环。UU 会话、路径和本地端口的变化不改变配置版本。
- 每条 SOCKS5 / CONNECT 连接和每个普通 HTTP 请求独立建链。代理目标域名交出口解析；固定 TCP 是出口侧目标，不做业务策略分流。拨号地址与证书身份独立，转发器不参与认证。不要自动重放业务数据。
- 服务端 TLS 握手前的 FIN 要及时回收；校验完成后保留双向半关闭。解析和接管之间保留早到数据与失败状态。精确读取与流式读取互斥。双向 END 前发生的底层关闭按失败处理。END 后只允许空心跳。双向 END 后等待实际 TLS 关闭，等待期仍传播错误。
- 心跳发送与接收计时独立。主动停读由 TCP 排空或 HTTP 进展期限约束。等待对端时，不能把本端写成功当作对端进展。心跳不能刷新业务期限。
- 背压解除后继续发送剩余字节。取消时移除等待监听，当前与排队的写入、结束及 `finished()` 恰好一次收尾。正常源关闭保留对端排空机会。TCP 最后写入排空前不得提前 shutdown，禁止对 TLSWrap 或已请求 shutdown 的 socket 使用 TCP reset。
- 从创建起为 socket 和分帧流保留异步错误监听。拨号完成和实际交接时检查取消与两端状态。未交接的迟到连接要回收，取消后返回的 DNS 结果不能污染缓存。未排空的上游仍占出口名额。
- 普通 HTTP 按请求路由。安全方法组有限并行，其他方法独占。前序正文及响应决定后序请求和 CONNECT 能否开始。提前响应后排空剩余上传或关闭连接。错误行不能混入未完成的报文。
- TUN 在接管之前配置系统路由，接管后的包只送往真实出口；不能用 Packet Tunnel 做本地代理、内容过滤或 DNS 拦截器。透明代理和 DNS 是独立 Provider。禁止在未授权的主机上启用扩展或改动系统网络。
- 自动换线限同一身份、新建连接且无业务数据交接，证书、认证、目标和 HTTP 错误不得视为传输故障。锁定和强制规则不能被故障处理或临时学习绕过。

## 工作边界

- 使用仓库根目录执行命令。内核跨模块改动运行 `npm --prefix core test`，其他场景按[验证命令](CONTRIBUTING.md#验证命令)选择对应行为检查。按实际覆盖范围描述结果。
- 在一次性容器中使用源码副本和公开测试材料。隔离 `HOME`、`TUNNEL_ENV`、`TUNNEL_STATE_DIR` 和 `XDG_STATE_HOME`。装有 OrbStack 时显式使用 `docker --context orbstack`。只允许在独立网络空间模拟故障。不得用真实代理、远控连接、私钥或用户状态作测试材料。
- 新旧 UU 互通使用本仓库的 `legacy/uu-transport/v0.1.0`。默认回环构建、正式服务构建以及临时测试身份不能混用。网络扩展的编译、设置对象和替身不能代替系统实测。签名、公证、远程部署和发布须分别授权。
- 不读取或覆写真实 `tunnel.env`、客户端凭据和私钥。仓库中的 TLS 测试材料不可用于实际部署。
- 按职责组织文件。配置、帮助、行为测试和相关文档同步维护。普通文档、示例和注释只解释当前实现、约束和使用方法。保留诊断所需的运行日志。
