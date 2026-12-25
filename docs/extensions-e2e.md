# P5–P7 macOS 网络扩展验收 · 2026-12-24

变更 Provider 启停、桥协议或路由投影时，先验证原生对象和回环通道，再由独立进程核对协议；系统安装属于[现场范围](live-e2e.md)。 这是工作树或构件记录，未标记为整库提交通过。

**结论：原生编译、本机桥互通和设置对象检查通过。未安装或激活系统扩展。** 当前复测环境为原生 arm64、Apple silicon、Darwin 25.6、Command Line Tools macOS 26.5 SDK、Swift 6、最低目标 macOS 14、Node.js 26.15.1 LTS。未读取真实账号、出口凭据和用户网络配置，未修改系统代理、路由、DNS、登录项或扩展状态。

## 可重复检查

原生测试仅在获准的 Mac 上执行。`bin/test-macos` 使用临时目录、源码副本、独立用户环境和公开夹具。仅复核下表范围时可运行 `bin/test-macos --filter TwinFerryNetworkTests`。本次针对 `twinferry/local-2` 单独复制扩展和测试目标，运行 `swift build --arch arm64 -c release --product TwinFerryNetwork -Xswiftc -warnings-as-errors` 及 `swift test --arch arm64 -c release -Xswiftc -warnings-as-errors --no-parallel --filter TwinFerryNetworkTests`。编译成功，`Test run with 25 tests in 1 suite passed after 0.787 seconds.` 这是原生测试套件的子集，不与全套计数相加。

| 层次 | 实际观察 |
|---|---|
| 类映射和设置对象 | [Provider 契约](../apps/macos/Tests/TwinFerryNetworkTests/ProviderContractTests.swift)检查 Info.plist 名称、出站规则的协议和方向、签名标识判断、启动时取消；[路由设置](../apps/macos/Tests/TwinFerryNetworkTests/PacketSettingsTests.swift)检查双栈地址、包含和排除路由、MTU、分片长度和 DNS。有隧道解析器时设置默认匹配域，空列表不安装默认解析器。未把设置交给系统。 |
| 本机身份与认证顺序 | [Swift 通道](../apps/macos/Tests/TwinFerryNetworkTests/NodeBridgeTests.swift)连接[真实本地桥](../core/src/client/bridge.js)。仅在本代叶证书完整 DER、TLS 1.3、套件及 ALPN `twinferry/local-2` 匹配后发送 32 字节原始令牌，收到单字节 `00` 后才交付请求。夹具独立计数：替代证书、缺 ALPN 均未收到令牌或请求；非零应答、应答前 EOF、成功字节与 JSON 粘连各收到完整令牌但未收到目标信息。错误令牌被真实桥拒绝。 |
| 真实 Swift ↔ Node 进程 | 透明模式拒绝 IP 会话。TCP 上传 130000 字节，半关闭后验证先到的 banner 和所有回显；实际 UDP 目标分别回传 0、1、1280 字节。停止后核对活跃数和直接转发计数。 |
| DNS 与路径 | 使用实际策略引擎和不可用的测试线路。TUN 加独立 DNS 代理时，未给出应用或标为 `com.apple.mDNSResponder` 的引导域名 AAAA 请求返回直连决定；明确业务应用查询同名域名、未知应用查询普通业务名均返回 `ERR_ROUTE_UNAVAILABLE`。另以受控回环解析器检查实际 TCP、UDP 直发及代理成功或失败时本地无查询。应用身份是夹具输入，不是 macOS 实际识别结果。 |
| 可控 TLS 对端 | [脚本测试](../apps/macos/Tests/TwinFerryNetworkTests/ChannelTests.swift)独立写入帧，检查两种半闭顺序、双 END 前 TLS 截断、UDP 截断、取消、IP 和首行粘连、动态路由整表替换、重复快照、断订阅和 MTU 冲突。普通 DNS 单问题在出口不可用时返回 SERVFAIL，不改走原解析器；EDNS(0) 保留最小 OPT。没有模拟系统接口来声明 TUN 可用。 |

### 历史技术试验与修复依据

旧 `twinferry/local-1` 曾在 Node.js 26.15.1 和 SwiftPM 测试宿主中通过全套检查（281 项，25.314 秒），但独立编译的 [PacketPeer](../tests/packaging/PacketPeer.swift) 报 `-9858: handshake failed` 和 `NO_SUPPORTED_VERSIONS_ENABLED`，Node 尚未进入预共享密钥回调。[Apple TN3213](https://developer.apple.com/documentation/technotes/tn3213-moving-from-multipeer-connectivity-to-network-framework) 明确说明 Network.framework 的 TLS-PSK 不支持 TLS 1.3。旧结果不能证明独立程序可用。当前本机桥采用[自定义叶证书验证](https://developer.apple.com/documentation/network/creating-an-identity-for-local-network-tls)，不安装证书、不信任其他系统根，且[禁止为本次验证联网获取证书](https://developer.apple.com/documentation/security/sectrustsetnetworkfetchallowed%28_%3A_%3A%29)。独立进程的隔离复验与实际激活系统扩展是不同验收层次。

以下为此前 Node.js 24.24.0 环境的记录，不作为当前运行时的通过依据。原 `bin/test-macos --filter TwinFerryNetworkTests` 复测 25 项通过，耗时 1.135 秒。单独复制扩展和测试目标，执行 `swift test -Xswiftc -warnings-as-errors --no-parallel --filter TwinFerryNetworkTests`，25 项也全部通过。临时副本 `swift build --product TwinFerryNetwork -c release` 成功，`otool -ov` 可见三类 Provider 的 Objective-C 注册信息。

- 在临时 TLS 试验中，Apple `NWConnection` 对 Node 的 [TLS 1.3 PSK](https://developer.apple.com/documentation/security/sec_protocol_options_add_pre_shared_key%28_%3A_%3A_%3A%29) 认证、双向传输均成功。使用 `.finalMessage` 或 `.defaultStream` 请求关闭写方向时，Node 收到 6 字节但在 4 秒内没有收到可用于半关的 FIN；取消后才收到 FIN。原始失败为 `Expectation failed: (reply → "") == "reply:6"`。同一服务端选项在 OrbStack 隔离容器的 Node ↔ Node 对照中返回 `reply:6`。本机桥因此用 DATA/END 表达独立的业务半关闭，再由 Node 发起 TLS 收尾；不依赖 TLS 连接本身的单向关闭来表示业务结束。
- 用 `NWListener` 模拟 PSK **服务端**的临时实验出现 `-9810: Internal error`。正式服务端是 Node；测试使用 [Node TLS 夹具](../core/test/fixtures/network-extension.js)独立验证客户端收发，不把这个实验当作 Apple 端服务能力。
- 原生测试曾报告 `Time limit was exceeded: 60.000 seconds`。对本次测试进程的采样定位到 `NodeFixture.close() → NSConcreteTask waitUntilExit`，Node 子进程已经退出。改为启动前注册 `terminationHandler`，异步等待退出状态，保留原期限和回收断言。

## 真实规则表的 Swift 设置构造

复测在 `docker --context orbstack run --rm --init -i --network none --platform=linux/arm64 --entrypoint /bin/bash` 的一次性容器中使用源码副本。只使用基础镜像的 Debian 系统，官方 Node.js 26.15.1 Linux arm64 发行目录以只读方式完整覆盖 `/usr/local`，容器首条检查 `node -p "process.version+process.arch"` 返回 `v26.15.1arm64`。macOS 测量使用单独的同版本原生 arm64 可执行文件，结果相同。

从随包规则库 `202612232203` 调用 `createPolicy({mode:"smart", unknownAction}).routes()`。不附加现场线路地址；将结果放入含 MTU 1280 及测试 DNS 地址的成功应答。原生 Release 临时测量以 32 KiB 分块送入 `WireBuffer`，解码后构造 `PacketSettings`，核对两个地址族的路由条数。每组 4 次。表中仅计 Swift 解码和构造阶段，不含 Linux 侧生成路由的耗时。

| 未知目标 | 包含 / 排除 | JSON 字节（不含 LF） | 墙钟耗时 | CPU 时间 | 进程峰值 RSS | FD |
|---|---:|---:|---:|---:|---:|---:|
| auto | 2 / 5440 | 98,335 | 7.19–11.11 ms | 7.18–10.94 ms | 11,714,560 B | 4 |
| direct | 146786 / 0 | 2,838,380 | 182.67–187.83 ms | 182.51–187.62 ms | 45,563,904 B | 4 |

这是生成设置对象的开销，不含内核安装、网络扩展进程限制和路由收敛。两组都小于本地桥单行 4 MiB 边界，不能据此推断系统可安装 146786 条路由。

## 原生本机桥短时负载：local-2

临时 Release 测量使用与上述互通测试相同的真实桥和回环 TCP 目标。每轮并发 4 条全新连接，每条按 64 KiB 块上传，单向结束后读取目标的完整回显并逐字节比对。开桥耗时从创建 Swift 通道到收到目标接通成功回执；吞吐按累计上传加下载的有效载荷除以墙钟时间，不计 banner 和协议头。两组在独立测试进程中顺序运行。CPU 为 `getrusage` 用户态与内核态之和；Swift 计负载阶段，RSS 取该阶段结束时记录的进程峰值。Node 计整个夹具进程，包含目标服务及负载前的五个认证反例。

| 连接 × 每条单向载荷 | 双向载荷 / 墙钟 | 合计吞吐 | 开桥 p50 / p95 | Swift / Node CPU | Swift / Node 峰值 RSS |
|---|---|---:|---|---|---|
| 2048 × 1 MiB | 4 GiB / 8.273 s | 495.11 MiB/s | 3.22 / 4.27 ms | 9.82 / 10.44 s | 55,689,216 / 198,459,392 B |
| 4096 × 64 KiB | 512 MiB / 4.823 s | 106.16 MiB/s | 3.25 / 4.45 ms | 5.83 / 4.49 s | 20,742,144 / 159,252,480 B |

第一组每 256 条采样，第二组每 512 条采样。两组 Swift 文件描述符均为 7 → 7–10 → 5。第二组负载阶段实时 RSS 从 15,925,248 增至 20,742,144 字节。与下方同一 Node 版本的旧桥样本相比，每次新建连接的耗时更长，尤其影响 64 KiB 短连接的合计吞吐。现场负载和握手不同，不能由两次测量断言单一原因。短样本不能推断内存上界和长期趋势，也不是远端、跨网、QUIC 或真实虚拟接口吞吐。

## 历史对照：Node.js 26.15.1，local-1

以下只记录在 SwiftPM 测试宿主内取得的历史数据，不是当前本机桥的性能，也不表示第三方独立程序支持此旧握手。

| 连接 × 每条单向载荷 | 双向载荷 / 墙钟 | 合计吞吐 | 开桥 p50 / p95 | Swift / Node CPU | Swift / Node 峰值 RSS |
|---|---|---:|---|---|---|
| 2048 × 1 MiB | 4 GiB / 7.668 s | 534.18 MiB/s | 1.99 / 2.98 ms | 9.00 / 9.73 s | 50,708,480 / 191,643,648 B |
| 4096 × 64 KiB | 512 MiB / 2.804 s | 182.59 MiB/s | 1.64 / 2.15 ms | 3.44 / 3.15 s | 18,513,920 / 179,453,952 B |

第一组每 256 条采样，Swift 文件描述符 6 → 7–11 → 5。第二组每 512 条采样，Swift 在负载阶段的实时 RSS 从 14,303,232 增至 18,513,920 字节，文件描述符 6 → 7–9 → 5。短样本不能推断内存上界和长期趋势，也不是远端、跨网、QUIC 或真实虚拟接口吞吐。

## 历史对照：Node.js 24.24.0，local-1

旧样本仅供追溯，不是当前运行时的通过依据。旧版随包规则库相同，两个路由投影的条数与字节数和本次一致。

| 未知目标 | 墙钟耗时 | CPU 时间 | 进程峰值 RSS | FD |
|---|---:|---:|---:|---:|
| auto | 6.05–8.95 ms | 6.05–8.72 ms | 12,566,528 B | 4 |
| direct | 195.34–206.38 ms | 195.04–206.14 ms | 46,481,408 B | 4 |

| 连接 × 每条单向载荷 | 双向载荷 / 墙钟 | 合计吞吐 | 开桥 p50 / p95 | Swift / Node CPU | Swift / Node 峰值 RSS |
|---|---|---:|---|---|---|
| 2048 × 1 MiB | 4 GiB / 7.966 s | 514.19 MiB/s | 2.04 / 3.14 ms | 9.20 / 8.75 s | 60,588,032 / 201,424,896 B |
| 4096 × 64 KiB | 512 MiB / 3.594 s | 142.46 MiB/s | 1.92 / 3.57 ms | 4.09 / 3.87 s | 20,135,936 / 203,030,528 B |

旧版第一组每 256 条采样，Swift 文件描述符 6 → 7–11 → 5。第二组每 512 条采样，Swift 实时 RSS 从 16,793,600 增至 20,135,936 字节，文件描述符 6 → 7–10 → 5。旧版另在隔离副本中以弱引用观察 1024 次会话，夹具终止后 `Channel` 与 `NWConnection` 的存活对象均为 0。新旧两次测量的夹具回收方式和现场负载不同，不据此归因运行时性能差异。

## 待授权的验证

按[构建要求](../apps/macos/CONTRIBUTING.md)提供具备相应能力的签名与描述文件，在获准的测试机上安装并激活系统扩展。对照 [Apple 平台约束](../apps/macos/docs/extensions.md)分别实测来源应用与域名、按应用实际目的路径、系统 DNS 流和原有解析器、TUN 与独立 DNS 并用、两种地址族的真实路由安装及容量、动态外层端点防环、网络切换和休眠唤醒。再与[真实 Linux TUN](linux-tun-e2e.md)联调，确认 IP、UDP、QUIC、断线回收和停止后系统恢复。真实 UU、Cloudflare 账号和跨网络操作仍须另行授权。
