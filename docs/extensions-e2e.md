# macOS 网络扩展验收

变更 Provider 启停、桥协议或路由投影时，先验证原生对象和回环通道，再由独立进程核对协议；系统安装属于[现场范围](live-e2e.md)。

**状态：扩展与 Rust 内核的互通待验，没有通过提交；系统扩展从未安装或激活。** 下面的原生检查需要在获准的 Mac 上运行。扩展一侧的协议另由[独立的 Python 实现](../tests/integration/bridge.py)在 Linux 上与现行内核逐项核对，见[协议验收](protocol-e2e.md#本机通道与出口隔离)。[旧内核的记录](product-e2e.md#旧内核的记录)中的互通和负载数据不适用于现在的内核。

## 原生检查

`bin/test-macos` 使用临时目录、源码副本、独立用户环境和公开夹具；只复核下表时运行 `bin/test-macos --filter TwinFerryNetworkTests`。

| 层次 | 需要观察到的结果 |
|---|---|
| 类映射和设置对象 | [Provider 契约](../apps/macos/Tests/TwinFerryNetworkTests/ProviderContractTests.swift)检查 Info.plist 名称、出站规则的协议和方向、签名标识判断、启动时取消；[路由设置](../apps/macos/Tests/TwinFerryNetworkTests/PacketSettingsTests.swift)检查双栈地址、包含和排除路由、MTU、分片长度和 DNS。有隧道解析器时设置默认匹配域，空列表不安装默认解析器。不把设置交给系统。 |
| 本机身份与认证顺序 | [Swift 通道](../apps/macos/Tests/TwinFerryNetworkTests/CoreBridgeTests.swift)连接真实内核的[本机桥](../core/crates/client/src/bridge.rs)。仅在本代叶证书完整 DER、TLS 1.3、套件及 ALPN `twinferry/local-2` 匹配后发送 32 字节原始令牌，收到单字节 `00` 后才交付请求。替代证书、缺 ALPN 的对端收不到令牌或请求；非零应答、应答前 EOF、成功字节与 JSON 粘连的对端收不到目标信息。错误令牌被真实桥拒绝。 |
| 业务与路径 | 透明模式拒绝 IP 会话。TCP 上传后半关闭，核对先到的内容和全部回显；UDP 分别往返空报文、1 字节和 1280 字节。停止后活跃数归零。TUN 与独立 DNS 代理并用时，引导域名返回直连，明确的业务应用查询同名域名仍走代理线路，线路拨不通时返回 `ECONNREFUSED`，不改走直连。应用身份是夹具输入，不是 macOS 实际识别结果。 |
| 可控 TLS 对端 | [脚本测试](../apps/macos/Tests/TwinFerryNetworkTests/ChannelTests.swift)独立写入帧，检查两种半闭顺序、双 END 前 TLS 截断、UDP 截断、取消、IP 和首行粘连、动态路由整表替换、重复快照、断订阅和 MTU 冲突。普通 DNS 单问题在出口不可用时返回 SERVFAIL，不改走原解析器；EDNS(0) 保留最小 OPT。 |

## 本机通道的设计依据

以下试验在 2026-12-24 用 Node.js 对端完成，结论来自 Apple 框架一侧，决定了[本机桥协议](control.md#系统扩展)的形式。

- TLS 1.3 PSK 在 SwiftPM 测试宿主中可以握手，独立编译的程序却报 `-9858: handshake failed` 和 `NO_SUPPORTED_VERSIONS_ENABLED`。[Apple TN3213](https://developer.apple.com/documentation/technotes/tn3213-moving-from-multipeer-connectivity-to-network-framework) 说明 Network.framework 的 TLS-PSK 不支持 TLS 1.3。测试宿主的结果不能证明独立程序可用，因此协议变更必须由独立进程验证。
- 现在采用[自定义叶证书验证](https://developer.apple.com/documentation/network/creating-an-identity-for-local-network-tls)，不安装证书、不信任其他系统根，且[禁止为本次验证联网获取证书](https://developer.apple.com/documentation/security/sectrustsetnetworkfetchallowed%28_%3A_%3A%29)。
- `NWConnection` 使用 `.finalMessage` 或 `.defaultStream` 关闭写方向时，对端在 4 秒内收不到可用于半关闭的 FIN，取消后才收到。本机桥因此用 DATA/END 表达业务的半关闭。
- 用 `NWListener` 充当 PSK 服务端出现 `-9810: Internal error`。服务端始终由内核承担。

## 大量路由的设置构造

随包规则库 `202612232203` 投影出的路由，由原生 Release 临时程序以 32 KiB 分块解码并构造 `PacketSettings`，每组 4 次。测量只含 Swift 解码和构造，不含内核投影；输入由旧内核生成，[现行内核的投影条数](network-e2e.md#规则索引)与它相同。

| 未知目标 | 包含 / 排除 | JSON 字节（不含 LF） | 墙钟耗时 | CPU 时间 | 进程峰值 RSS | FD |
|---|---:|---:|---:|---:|---:|---:|
| auto | 2 / 5440 | 98,335 | 7.19–11.11 ms | 7.18–10.94 ms | 11,714,560 B | 4 |
| direct | 146786 / 0 | 2,838,380 | 182.67–187.83 ms | 182.51–187.62 ms | 45,563,904 B | 4 |

两组都小于本地桥单行 4 MiB 边界。这是生成设置对象的开销，不含系统安装、网络扩展进程限制和路由收敛，不能据此推断系统可安装 146786 条路由。

## 待授权的验证

按[构建要求](../apps/macos/CONTRIBUTING.md)提供具备相应能力的签名与描述文件，在获准的测试机上安装并激活系统扩展。对照 [Apple 平台约束](../apps/macos/docs/extensions.md)分别实测来源应用与域名、按应用实际目的路径、系统 DNS 流和原有解析器、TUN 与独立 DNS 并用、两种地址族的真实路由安装及容量、动态外层端点防环、网络切换和休眠唤醒。再与[真实 Linux TUN](linux-tun-e2e.md)联调，确认 IP、UDP、QUIC、断线回收和停止后系统恢复。真实 UU、Cloudflare 账号和跨网络操作仍须另行授权。
