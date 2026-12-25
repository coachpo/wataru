# macOS 网络扩展的数据路径

> **读取时机**：改动 Provider 启停、流交付、路由订阅和扩展身份之前
> **适用路径**：`apps/macos/Extensions/**`、`apps/macos/Sources/TwinFerry/Capture/CaptureExtensions.swift`

使用和恢复见[接管方式](capture.md)，签名与嵌入见[构建 macOS 应用](../CONTRIBUTING.md)。系统代理使用单独的系统配置接口，不需要运行下列 Provider。启用任一扩展都不能证明另一种接管方式已在工作。

## 部署和进程

面向 macOS 14 及以上版本，直接分发使用 [System Extension](https://developer.apple.com/documentation/technotes/tn3134-network-extension-provider-deployment)，不是嵌入 App Store 专用的网络 App Extension。SwiftPM 独立编译 `TwinFerryNetwork`；[扩展入口](../Extensions/Entry.swift)启动 [Network Extension 系统扩展模式](https://developer.apple.com/documentation/networkextension/neprovider/startsystemextensionmode%28%29)，[Info.plist](../Extensions/Info.plist) 将三个系统入口映射到不同类。macOS 15+ 使用 Network.framework 的流端点；14 的兼容接口遵照 SDK 的 `NetworkExtension/NWHostEndpoint.h`，仅在[流适配器](../Extensions/FlowIO.swift)中处理。

应用通过 [OSSystemExtensionManager](https://developer.apple.com/documentation/systemextensions/installing-system-extensions-and-drivers) 请求激活，再通过各自的管理器保存配置。扩展运行在系统上下文，不能假定会继承登录用户的目录、环境或界面进程。身份、客户端凭据和传输生命周期留在后台。扩展获得这一代服务的本地桥端口、叶证书和会话令牌，主动连接 IPv4 回环端点；不在扩展内监听，不把线路凭据写进流头。桥的令牌不替代远端 TLS 身份和独立客户端认证。

| 系统入口 | 应用控制 | 确认就绪的条件 |
|---|---|---|
| `TransparentProxyProvider` | `NETransparentProxyManager` | 本地桥接受 `probe`，系统接受出站规则 |
| `DNSProxyProvider` | `NEDNSProxyManager` | 本地桥接受 `probe`；DNS 是否实际可解析还要单独检查 |
| `PacketTunnelProvider` | `NETunnelProviderManager` | 出口 IP 会话就绪、路由订阅已建立、系统成功应用双栈设置 |

本地桥使用 [Network.framework 的 TLS](https://developer.apple.com/documentation/network/nwprotocoltls/options)，只接受 TLS 1.3、`TLS_CHACHA20_POLY1305_SHA256`、ALPN `twinferry/local-2`。扩展先核对完整的本代叶证书及对端身份，再发送独立的 32 字节令牌；入口确认后才发送应用、目标或查询信息。证书只用于这次回环信任评估，不安装系统根证书。后台更换时必须换用新会话，不能靠端口号认领已有服务。协议选择依据见 [Apple TN3213](https://developer.apple.com/documentation/technotes/tn3213-moving-from-multipeer-connectivity-to-network-framework) 和[独立进程验证](../../../docs/native-pair-e2e.md)。

字段和帧格式见[控制接口](../../../docs/control.md#系统扩展)。停止时取消在途启动并等待回调收尾，避免迟到的网络设置覆盖停止操作。路由更新和恢复失败记入系统日志的 `local.twinferry.network` 子系统。

## 透明代理与独立 DNS

[透明代理](https://developer.apple.com/documentation/networkextension/netransparentproxyprovider)接收系统投递的出站 TCP 和 UDP 流。通配出站规则不包含回环。识别到双渡应用、扩展及内核、UU、Cloudflare 组件的[签名标识](../Extensions/FlowTransfer.swift)时明确放行，避免其出站流再次进入代理。其余流交给后台的同一套策略引擎。不能把“桥接失败”处理为返回 `false`：在透明代理中这会让系统直接连接原目标。

- 放行名单须与[组装脚本](../../../bin/build-macos)使用的签名标识一致。升级应用不会停止仍在运行的旧后台，名单因此保留旧版内核的 `.node` 标识。
- 只传递同一条流中可取得的应用签名标识、目的端点及 `remoteHostname`。系统进程的标识可能为空，固定 IP 或自行解析的应用可能没有域名。没有这些信息就不能依靠缓存中的共享 IP 还原来源。
- TCP 等待目标通路确定后再向应用开放流。两个方向各自按下游写入完成情况读取，保留先到字节。本机桥用 DATA 和 END 表达独立的业务半关闭，双向 END 之前的 TLS 结束是截断。UDP 按实际目标区分关联，回包标注各自来源；某个关联关闭后，只有下一份新数据报才能建立新关联。
- 透明代理的配置不能替代[独立 DNS 代理](../../../docs/dns.md)。DNS Provider 处理系统交付的 TCP 或 UDP 查询。直连时由 Provider 向原解析器发出原始问题，不让后台再次向本机 53 端口发出同一问题；代理时返回出口应答。关闭、超时、无效应答或认证失败都不代表允许直连。启用 DNS 代理会停用其他应用的 DNS 代理，必须单独选择。
- 对于未获应答的普通单问题查询，扩展仅向该事务回复 [SERVFAIL](https://www.rfc-editor.org/rfc/rfc1035.html#section-4.1.1)。只带一条 EDNS(0) OPT 时保留[最小 OPT](https://www.rfc-editor.org/rfc/rfc6891.html#section-7)，不复制签名或未知附加记录。同批 UDP 查询可以独立取得结果；主动停止时取消在途请求。

## Packet Tunnel

按 [TN3120](https://developer.apple.com/documentation/technotes/tn3120-expected-use-cases-for-network-extension-packet-tunnel-providers)，分流必须在系统接管**之前**决定。后台把可投影的地址规则、线路排除项和隧道 DNS 地址编译为 IPv4/IPv6 的目标路由和排除路由。扩展使用 [NEPacketTunnelNetworkSettings](https://developer.apple.com/documentation/networkextension/nepackettunnelprovider) 应用完整设置，不直接操作系统路由表。

- Mac 地址为 `10.77.0.2/30`、`fd77:7477:696e::2/126`。[Linux 对端](../../../docs/linux-tun.md)使用对应的 `.1`、`::1`。协商 MTU 为 1280–9000 字节。使用指定的隧道 DNS 解析器时设置默认匹配域，DNS 报文按系统路由传送，不在虚拟接口中另做 DNS 拦截。
- 也可以为 TUN 显式选择独立 DNS 代理。线路建立过程依赖域名解析时需要这一选择，以免重连依赖已中断的隧道。后台返回空的 `dnsServers`，扩展不安装隧道默认解析器。DNS Provider 从系统流取得原始解析器端点，仅向数值地址直发，不再为解析器本身请求 DNS。组件查询与可确认的引导查询从原网络解析；有明确业务应用来源时，查询同名域名仍由业务策略判断。没有可靠应用身份时无法区分指向同一引导域名的业务查询。
- 交给 `packetFlow` 的包通过 `ip` 会话送往 Linux 虚拟网卡，保留 IPv4/IPv6 分片与传输层载荷。只把来自远端的合法 IP 包写回系统。UDP 和 QUIC 作为 IP 载荷经过此路径；不把应用 TCP 流拆出后重拨，也不把某个包改交本机代理。外层 TCP 的重传可能使同一会话中的其他流量一起等待。
- `routes` 为独立的回环控制连接。成功回执之后逐行传送完整的 MTU、路由和 DNS 快照；相同快照不重复安装，变更通过一次系统设置调用替换。单行最多 4 MiB，超限或无效的快照整份拒绝。该限制是本地桥的消息边界，不代表系统可安装的路由条数。系统拒绝设置时不能把该配置视为成功。
- IP 或路由订阅中断、更新失败或设备唤醒时，关闭原连接并按退避重新建立会话。重建期间保留已有系统路由，状态为恢复中；没有迁移或重放已发送的应用请求。停止时关闭订阅和数据连接，等待在途设置调用完成，清除虚拟接口配置。

普通目的地址模式不提供逐包应用身份。应用、域名及为不同目标指定出口或线路的用户规则不能直接等价转换成系统 CIDR，不能忽略此类规则后仍报告成功。需要这些语义时选透明代理。自动模式下 IP 包也没有可安全“重拨”的连接阶段。双渡使用 [enforceRoutes](https://developer.apple.com/documentation/networkextension/routing-your-vpn-network-traffic) 使这些路由优先于本地路由及应用指定接口，而不是使用互斥的 `includeAllNetworks`。外层信令、P2P、TURN 及连接器地址可能变化，尤其在切网时需核对真实目的地址。

## 验证边界

经授权后，`bin/test-macos --filter TwinFerryNetworkTests` 运行[扩展测试](../Tests/TwinFerryNetworkTests)。它检查类映射、桥的真实回环字节流、Swift 与内核互通、DNS 分支、分帧、路由设置对象及取消，不安装或启用扩展。

在具备正式能力且明确获准的环境中，还要验证扩展激活与替换、不同应用的实际来源元数据、DNS 解析位置、两族真实路由、大表安装、外层防环、Linux 端真实收发、QUIC、断线与唤醒、停止和异常后恢复。只看设置对象、连接状态或本地监听均不足以证明这些属性。
