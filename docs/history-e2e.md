# 合仓历史、独立克隆与兼容基线

变更历史导入、仓库布局或旧端提取步骤时，在干净的完整克隆验证可达性与原始对象。只有工作树副本的试验单列；提交 ID、目录树 ID、标签对象和构件摘要不能互相代替。

## 原始基线 · 2026-12-24 UTC

两个旧工作树均为干净的非浅 main。simple-tunnel 为 a55fe83182269b6cacee4f7c778f04aef53c67a3（19 个提交、158 个跟踪路径、5.0.0），uu-transport 为 ce4c852c20c133833739fbed896f3e08cc698d41（6 个提交、102 个跟踪路径、0.1.0，8 个 crate）。两者没有额外本地分支，源仓无改动。新仓起始为无提交的 main。

- 原 Node 版本范围 ^24.22.1 或 ^26.12.1，无第三方运行依赖。合并前以旧 HEAD 的 git archive 输入 `docker --context orbstack run --rm --init -i --network none`，一次性根下设置 HOME、TUNNEL_ENV、TUNNEL_STATE_DIR 和 XDG_STATE_HOME。node:24-bookworm v24.24.0 执行 `npm test`，340/340 通过，0 跳过，62351.956316 ms。涵盖 TLS / AUTH、SOCKS5、HTTP 每次请求、CONNECT、固定 TCP、取消、背压与半关闭、服务监管、控制/探测与 UU 替身；不是新应用验收。
- 原 Swift 6 / macOS 14+ 依赖外部 Node 和源码目录。原 Rust 1.100.1 四进程检查要求外部源码，CI 比较 v0.1.0 主机。合并前 Rust 全目标 107/107、双主机验证及原内核四进程结果见 [UU 基线](../transports/uu/docs/transport-e2e.md#基线与协议)。UU 的可靠 FILE 通道只有 TCP 映射，不保证原生半关闭；独立主机有任意可达 TCP 访问能力，内层授权不限制它。旧 Linux 出口只支持 TCP。原 Cloudflare 手动方式是外部 TCP 映射。
- 迁移先以 git fetch 引入本地对象，再用 read-tree 对照两份原树对象，同一合并提交 7c3c6115b328812a8994e56ede928c0fe803b576 整理路径，父提交依次为以上两个原 HEAD，合计 26 个可达提交，260 个路径。旧注释标签对象 1537abcfaa55de95ac5df254a1cd0344a91ed334 保留为 `legacy/uu-transport/v0.1.0`，指向 f0147e55583e8eca0d2e586cca447f2c0a88c9b1。git fsck --full 退出 0，仅报告中间索引生成的一个 dangling tree。

## 关键限制与决策

- [TN3120](https://developer.apple.com/documentation/technotes/tn3120-expected-use-cases-for-network-extension-packet-tunnel-providers) 要求包由真实远端注入网络。采用系统[目的路由](https://developer.apple.com/documentation/networkextension/routing-your-vpn-network-traffic)预先排除直连目标和传输端点，不在 Packet Tunnel 内二次代理；目的 IP 模式无通用应用身份。同 IP 不代表同一域名，不能把按应用/域名策略冒充为任意 IP 路由。
- [透明代理](https://developer.apple.com/documentation/networkextension/netransparentproxyprovider)只在来源可靠时使用签名标识及域名，不接管 DNS；[DNS Proxy](https://developer.apple.com/documentation/networkextension/nednsproxyprovider)单独启用，需考虑同机 DNS 代理互斥。按 [TN3134](https://developer.apple.com/documentation/technotes/tn3134-network-extension-provider-deployment) 使用 System Extension 独立目标，直接分发需匹配的 Developer ID 和能力配置。临时签名不能验证系统激活。
- UU 与 [Cloudflare Access TCP](https://developers.cloudflare.com/cloudflare-one/access-controls/applications/non-http/cloudflared-authentication/arbitrary-tcp/) 只提供有序字节流。后者走 [WebSocket](https://developers.cloudflare.com/tunnel/concepts/routing/)，不能假设长流永续。保持 v6 TCP；单独 ALPN 协商带长度的每目标 UDP 与整条 IP 会话，避免 UDP 套用流式半关。相对新开公共 UDP 入口，这能复用两条通路，但存在外层重传和队头阻塞；必须测真实 QUIC、丢包和资源趋势。
- OrbStack 独立 `--network none --cap-add NET_ADMIN --device /dev/net/tun` 容器的 Linux arm64 内核可用 IFF_TUN|IFF_NO_PI 创建真实非持久接口，关闭 fd 后回收。仅证明内核可用，不代表 macOS 端到端验收。

## 独立开发副本

最近通过提交：`1b19bfc001044bfe2fd625fe43972c4b7d7262da`。在断网的 OrbStack Linux arm64 容器里，用 `git bundle create - --all` 的独立克隆运行 `git fsck --full`，当时有 27 个可达提交、459 个文件，两份原始 HEAD 都是主线祖先。该副本含本地历史标签，不要求远程也有标签。

在同一副本，使用 Node.js 26.15.1、公开夹具和临时状态目录。运行 `python3 -IB packaging/macos/stage.py /tmp/resources` 并从单独目录加载桌面、桥和路由模块。合成描述文件 5/5、新旧 TCP 双向 2/2、旧端及当前端 DNS 各 2/2、规则 20/20、DNS 29/29、桥与桌面控制 25/25。命令链退出 0。仅这些复验有此提交标识，不能代替 Swift 实机和完整交付矩阵。

## 无标签克隆和原版主机

旧 UU 主线另有 `f4bc01c7371da318fd3208b6b6d7a36a0d51a3a9`，父提交为 `ce4c852c20c133833739fbed896f3e08cc698d41`。通过 `ee47dcb0a73a10ff977906b99aefa657c9db4e8a` 保存了原始对象，树与接入前完全相同。旧远程后继仅改上传测试诊断和缓冲设置；本仓保留原来的严格缓冲条件，不采用增大缓冲后的结果。

- 场景：仅有 main 的完整克隆应能取出原版 UU 主机；浅克隆缺失历史时必须报错，不得改用当前主机。
- 最近通过提交：`c252ee466f06a6e3a9148ee7fbfd35cc472def65`。2026-12-25 UTC，OrbStack 原生 Linux arm64、Git 2.47.3、无外网。只传入 `git bundle create - refs/heads/main`，以 `git clone --single-branch --no-tags --branch main` 建立独立工作区。修复前 `bin/test-integration` 退出 128：`fatal: Needed a single revision`。
- 在新克隆运行 `git fsck --full`、`bin/test-integration --archive-legacy-host`、`git get-tar-commit-id`、`cmp`，整组退出 0。基线提交为 `f0147e55583e8eca0d2e586cca447f2c0a88c9b1`，树为 `f7a24fc7d5c9e22ce22e09270264dbe383264e74`。输出与对原提交执行 `git archive` 逐字节相同，该环境中 tar 的 SHA-256 为 `b35bc0f8e099182da1fea9e0da33c208d8adb47c509c39ff135bb4b00ff26fcd`。不同归档工具版本应以提交和树对象为准。
- `--depth=1 --no-tags` 对照下，归档模式与默认入口都在构建前报 `Missing uu-host v0.1.0 in HEAD history` 并非零退出，未输出误导性归档。七份工作流经 actionlint 1.7.12 和 YAML 检查，入口经 ShellCheck 0.10.0 和 `bash -n`，均退出 0。仅验证源码来源与 CI 配置，不把[旧版 40 项互通](uu-e2e.md)冒充为该提交重跑。
