# DNS 解析位置与双栈

> **读取时机**：改动本地或出口解析、DNS 代理、本地 TUN 分域解析与 Fake-IP、地址匹配的解析许可、缓存或切网失效之前
> **适用路径**：`core/crates/dns/**`、`core/crates/base/src/resolve.rs`、`hosts/roles/src/client/resolvers.rs`、`apps/macos/Extensions/DNSExchange.swift`、`networking/local-tun/src/engine/names.rs`、`networking/local-tun/src/engine/leases.rs`、`networking/local-tun/src/engine/resolver.rs`、`networking/local-tun/src/engine/decider.rs`、`networking/local-tun/src/engine/rules.rs`、`networking/local-tun/src/engine/matcher.rs`、`networking/local-tun/src/engine/subscriptions.rs`、`networking/local-tun/src/stack/flows.rs`、`networking/local-tun/src/stack/packet.rs`、`apps/macos/Sources/Wataru/LocalTun/DNS*.swift`、`apps/macos/Sources/Wataru/LocalTun/LocalTunSettings.swift`、`apps/macos/Sources/Wataru/LocalTun/Runtime*.swift`、`apps/macos/Sources/LocalTunService/NetworkPlan.swift`、`apps/macos/Sources/LocalTunService/NetworkLease.swift`、`apps/macos/Sources/LocalTunService/NetworkSystem.swift`、`networking/local-tun/src/engine/tests/dns.rs`、`apps/macos/Tests/WataruTests/LocalTunDNSTests.swift`

分流规则先判断应用和目标，再决定在哪里解析名称。解析服务器的地址不是业务目标，不能用解析服务器的地理位置代替域名规则。A 和 AAAA 使用同一套规则；返回的地址不反向绑定到业务域名，同一个 CDN 地址可以对应不同策略。

| 接管方式 | 解析位置 |
|---|---|
| 手动、系统代理 | 对传入域名的 SOCKS5、HTTP 或 CONNECT，直连时由本机系统解析，代理时把域名放在 OPEN 中，由承担这次业务的出口解析；拒绝的目标不解析。要交给代理判断域名，请使用 SOCKS5h 或 `curl --socks5-hostname`。系统代理本身不接管全机 DNS。 |
| 固定 TCP | 业务目标无条件交给出口，包括 `localhost`。线路拨号地址仍由建立该段传输的组件处理。 |
| 透明代理 | 仅开启透明代理不会改变系统 DNS。需要接管常规 53 端口查询时，在「设置 → 系统接管」选择透明代理并明确勾选「同时启用独立的 DNS 代理」。此操作会停用其他应用的 DNS 代理；停止后如有需要，重新启用原应用。 |
| 远端 IP 隧道 | 线路为 UU、Cloudflare 或含域名的通用 TCP 时，须显式选择独立 DNS 代理，按策略分流查询并保留线路所需的引导解析。所有外层通路均为[已确认直连出口](../apps/macos/docs/capture.md#透明代理dns-与-tun)的纯 IP 通用 TCP 时可以不勾选；此时设置隧道默认解析器，DNS 包随其他已接管的 IP 包一起发往 Linux，不能在本机截包或对包内名称分流。 |
| 本地 TUN | 仅指定域名后缀的解析使用虚拟 DNS，保留原名用于 SOCKS5h 和规则匹配。详见[分域解析](#本地-tun-分域解析)。 |

「设置 → DNS」的出口 DNS 接受逗号分隔的 IPv4 或 IPv6 地址，留空时使用 `1.1.1.1` 和 `2606:4700:4700::1111`。此设置用于独立 DNS 代理的代理分支及远端 IP 隧道，不改写出口电脑的系统解析器。请选择出口可达的解析器。不使用独立 DNS 代理时，远端 IP 隧道将这些地址纳入隧道路由；不能与回环等系统保留地址或显式排除地址重叠。

## 本地 TUN 分域解析

在[本地 TUN 面板](../apps/macos/docs/local-tun.md#dns-与排障)独立管理。默认不接管系统的所有 DNS 请求。仅新增本次租约的补充解析器和接口路由，不更改各网络服务原先的 DNS 列表。引导地址、回环、系统保留地址和冲突路由不能成为代理回路。

- **分配与还原**：对接管后缀的普通 A、AAAA 查询使用 `198.18.0.0/15` 和 `fd7a:7761:7461:7275::/64` 内的虚拟地址。支持虚拟解析器的 UDP 和 TCP 查询，不因此支持普通 UDP 转发。每族映射上限 256–65532，TTL 可设 5–3600 秒。只从本次有效映射还原原名；不存在或过期则拒绝。同一代不把旧地址改发其他名称，分配空间耗尽须重新启动。查看、清理或过期不改变已经建立的 TCP 目标。
- **解析位置**：按配置的后缀顺序选当前网络解析器、用户指定的数字地址或仅代理侧解析。代理默认传原始域名。显式直连需真实地址，使用相应上游，不把被接管域名交回系统解析器。仅代理侧模式禁止这类本机查询。查询错误不转直连。并发同名同族查询共享一次结果，不据共享 IP 反推应用或域名。
- **地址条件**：本地 IP、CIDR、GeoIP 默认只匹配已有地址。用户可在 DNS 设置单独同意为这些条件查询域名；到达条件之前不发查询，选中代理后仍传域名。订阅的 IP 条件另需核对解析许可与 `no-resolve`。预览不产生该查询。
- **排除与失效**：特殊本地名称不能纳入接管；更具体的排除后缀须先能证明首条匹配是明确域名直连，不能以提前返回真实地址绕过强制规则。睡眠、物理上联或 DNS 变化后核对并重新启用，不复用旧网络映射。应用自行使用 DoH、DoT 或既有 IP 时不保证经过该解析器。实现见[名称处理](../networking/local-tun/src/engine/names.rs)、[租约](../networking/local-tun/src/engine/leases.rs)与[直连解析](../networking/local-tun/src/engine/resolver.rs)。

## 独立 DNS 代理

[透明代理](https://developer.apple.com/documentation/networkextension/netransparentproxyprovider)与 [DNS Proxy](https://developer.apple.com/documentation/networkextension/nednsproxyprovider)是不同的 Provider。后者接收系统交付的 UDP/TCP 53 流量，按单条 DNS 查询与本机受管服务通信。见[控制接口](control.md#系统扩展)。

- 先取查询名称和可得的应用身份。标准 IPv4/IPv6 PTR 还可从完整的反向域名提取地址，不使用历史响应猜测目标。大陆、境外、内网和未分类域名使用与业务连接相同的策略引擎。
- 直连分支由 DNS Provider 向原解析器发送请求，保留内网解析环境。来自 Wataru 组件自身的查询和无可靠来源的线路引导名称使用原解析器，避免循环依赖；有可靠应用身份时查询相同名称仍按业务规则处理。TUN 配合独立 DNS 代理时，不额外写入隧道默认解析器，应将物理网络的解析端点排除在隧道外。
- 自动选择时默认先用原解析器。同一应用在当前网络已有该域名的有效代理学习记录时，查询也随之走代理。显式规则优先，解析超时本身不是 TCP 建链失败，不触发自动重拨。
- 代理分支通过已完成身份验证的 TCP 隧道向出口侧解析器查询，即使入口是 UDP 也不要求出口启用业务 UDP。解析器必须支持 TCP 53。已判定代理的域名不再额外请求本地解析。代理失败、超时和本机桥错误不能解释为允许直连。
- 普通 DNS 在隧道内受传输保护；从出口向 DNS 服务器的普通 53 端口查询不等于加密 DNS。应用自行使用 DoH、DoT、固定 IP 或本地缓存时，不保证能取得域名或原始应用标识；不能根据 IP 唯一还原域名。

## 缓存与错误

内核在选择策略之后查缓存。缓存属于当前的选路快照，更换出口、线路或规则后从空开始，不会把一个出口得到的应答用于另一个。缓存键还区分应用、原解析器和协议、规则、规则指定的出口或线路，以及除事务 ID 外的查询内容。命中时使用本次 ID，并按已过秒数递减记录 TTL；整包中任一记录到期即重新查询。每个实例至多保留 1024 项。

- NXDOMAIN 和无所查类型的应答仅在带有权威区 SOA 时负缓存，有效期不超过 SOA TTL 和 MINIMUM 中较短的一项，见 [RFC 2308](https://www.rfc-editor.org/rfc/rfc2308.html#section-5)。SERVFAIL 和 REFUSED 短缓存 1 秒，避免连续重查，见 [RFC 9520](https://www.rfc-editor.org/rfc/rfc9520.html#section-3.2)。
- 不复用截断、带附加记录、零 TTL、过期或无效的应答。上游 TCP 应答超过本次 UDP 容量时返回 TC，让发起者经 TCP 重查。普通 UDP 的基准是 512 字节；带 OPT 时考虑本次 [EDNS 声明](https://www.rfc-editor.org/rfc/rfc6891.html#section-6.2.3)，不把 OPT 当普通 TTL 缓存。
- 只接受常规单问题查询，名称使用 ASCII 主机名、IDNA 的 ASCII 形式、服务标签或根域。代理响应必须匹配事务 ID、问题名、类型和类。报文不匹配为 `ERR_DNS_PACKET`，解析超时为 `ETIMEDOUT`。网络变更、规则重载或更换出口时作废缓存及在途请求，迟到回复不能写回。
- 本地直连拨号通过系统的 [`getaddrinfo`](../core/crates/base/src/resolve.rs)，保留本机名称服务、搜索域和 hosts；应用不为缺少 TTL 的系统结果额外续期。切网清理仅针对 Wataru 管理的缓存，不修改操作系统或其他应用的缓存。[出口的缓存](../hosts/docs/operations.md)由出口独立管理。
