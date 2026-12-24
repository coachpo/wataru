# P0 / P1 基线记录 · 2026-12-24

两个旧工作树均为干净的非浅 main。simple-tunnel 为 a55fe83182269b6cacee4f7c778f04aef53c67a3（19 个提交、158 个跟踪路径、5.0.0），uu-transport 为 ce4c852c20c133833739fbed896f3e08cc698d41（6 个提交、102 个跟踪路径、0.1.0，8 个 crate）。两者没有额外本地分支，源仓无改动。新仓起始为无提交的 main。

- 原 Node 版本范围 ^24.22.1 或 ^26.12.1，无第三方运行依赖。合并前以旧 HEAD 的 git archive 输入 `docker --context orbstack run --rm --init -i --network none`，一次性根下设置 HOME、TUNNEL_ENV、TUNNEL_STATE_DIR 和 XDG_STATE_HOME。node:24-bookworm v24.24.0 执行 `npm test`，340/340 通过，0 跳过，62351.956316 ms。涵盖 TLS / AUTH、SOCKS5、HTTP 每次请求、CONNECT、固定 TCP、取消、背压与半关闭、服务监管、控制/探测与 UU 替身；不是新应用验收。
- 原 Swift 6 / macOS 14+ 依赖外部 Node 和源码目录。原 Rust 1.100.1 四进程检查要求外部源码，CI 比较 v0.1.0 主机。合并前 Rust 全目标 107/107、双主机验证及原内核四进程结果见 [UU 基线](uu.md#基线与协议)。UU 的可靠 FILE 通道只有 TCP 映射，不保证原生半关闭；独立主机有任意可达 TCP 访问能力，内层授权不限制它。旧 Linux 出口只支持 TCP。原 Cloudflare 手动方式是外部 TCP 映射。
- 迁移先以 git fetch 引入本地对象，再用 read-tree 对照两份原树对象，同一合并提交 7c3c6115b328812a8994e56ede928c0fe803b576 整理路径，父提交依次为以上两个原 HEAD，合计 26 个可达提交，260 个路径。旧注释标签对象 1537abcfaa55de95ac5df254a1cd0344a91ed334 保留为 `legacy/uu-transport/v0.1.0`，指向 f0147e55583e8eca0d2e586cca447f2c0a88c9b1。git fsck --full 退出 0，仅报告中间索引生成的一个 dangling tree。

## 关键限制与决策

- [TN3120](https://developer.apple.com/documentation/technotes/tn3120-expected-use-cases-for-network-extension-packet-tunnel-providers) 要求包由真实远端注入网络。采用系统[目的路由](https://developer.apple.com/documentation/networkextension/routing-your-vpn-network-traffic)预先排除直连目标和传输端点，不在 Packet Tunnel 内二次代理；目的 IP 模式无通用应用身份。同 IP 不代表同一域名，不能把按应用/域名策略冒充为任意 IP 路由。
- [透明代理](https://developer.apple.com/documentation/networkextension/netransparentproxyprovider)只在来源可靠时使用签名标识及域名，不接管 DNS；[DNS Proxy](https://developer.apple.com/documentation/networkextension/nednsproxyprovider)单独启用，需考虑同机 DNS 代理互斥。按 [TN3134](https://developer.apple.com/documentation/technotes/tn3134-network-extension-provider-deployment) 使用 System Extension 独立目标，直接分发需匹配的 Developer ID 和能力配置。临时签名不能验证系统激活。
- UU 与 [Cloudflare Access TCP](https://developers.cloudflare.com/cloudflare-one/access-controls/applications/non-http/cloudflared-authentication/arbitrary-tcp/) 只提供有序字节流。后者走 [WebSocket](https://developers.cloudflare.com/tunnel/concepts/routing/)，不能假设长流永续。保持 v6 TCP；单独 ALPN 协商带长度的每目标 UDP 与整条 IP 会话，避免 UDP 套用流式半关。相对新开公共 UDP 入口，这能复用两条通路，但存在外层重传和队头阻塞；必须测真实 QUIC、丢包和资源趋势。
- OrbStack 独立 `--network none --cap-add NET_ADMIN --device /dev/net/tun` 容器的 Linux arm64 内核可用 IFF_TUN|IFF_NO_PI 创建真实非持久接口，关闭 fd 后回收。仅证明内核可用，不代表 macOS 端到端验收。
