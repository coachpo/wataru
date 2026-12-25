# UDP 与 IP 隧道协议

> **读取时机**：改动 UDP/IP 能力协商、报文边界、取消或设备接口之前
> **适用路径**：`core/crates/tunnel/src/packet/**`、`core/crates/tunnel/src/frame.rs`、`core/crates/tunnel/src/handshake.rs`、`core/crates/tunnel/src/link.rs`、`core/crates/tunnel/src/open.rs`、`core/crates/tunnel/src/proto.rs`、`core/crates/server/src/session.rs`、`core/crates/server/src/tun.rs`、`networking/packet/linux/**`、`apps/macos/Extensions/Packet*.swift`

TwinFerry 在同一个出口监听端口上以 ALPN 区分两种协议。传输线路只提供双向字节流，不终止内层 TLS；外层使用了 UDP、WebRTC 或 QUIC，不等于应用可以发送 UDP。

| 用途 | ALPN | AUTH 版本 | 出口能力 |
|---|---|---|---|
| SOCKS5 CONNECT、HTTP、HTTPS CONNECT、固定 TCP、经代理的 TCP 流 | `simple-tunnel/6` | `0x06` | [原 TCP 契约](../core/docs/tcp.md#线上协议)，旧出口可用 |
| 探测、单目标 UDP、完整 IP 会话 | `twinferry/7` | `0x07` | 新版出口；UDP 与 IP 各自显式启用 |

[Linux 管理器](linux.md)用 `twinferry setup --udp` 开启单目标 UDP，`--tun` 开启 IP 隧道。直接运行 `twinferry-server` 时分别使用 `--udp 1`、`--tun-helper /绝对路径/twinferry-tun`，可用 `--mtu 1280` 设定上限。默认只提供 TCP 转发和能力探测。TCP 出口设置 `--allow-target` 时不得同时启用这两种数据面；这一限制不约束其他独立的 UU 映射。

## 协商和认证

所有多字节整数均为网络字节序。一个 TLS 连接只承载一个请求和对应会话。切换线路必须建立新的 TLS 连接，不迁移旧流，不重放已发送的应用字节。

1. 两端只使用 TLS 1.3、`TLS_CHACHA20_POLY1305_SHA256`。客户端验证服务器证书链和指定的 DNS 名或 IP 身份，身份不必等于本机映射地址。协议不使用 mTLS。
2. TCP 客户端仅提出 v6。数据报客户端依次提出 v7、v6；新版出口优先 v7。若选中 v6，数据报客户端在发送任何应用字节前返回 `ERR_TUNNEL_CAPABILITY`，以 TLS 关闭通知结束这次连接。不会把请求改成 TCP 或直连。健康检查只记录旧端的 TLS 与能力状态；客户端认证和目标访问需由显式链路检查或实际业务验证。未协商 ALPN、证书失败等不是能力不足。
3. 客户端发 AUTH：`07`、32 字节客户端凭据原值、4 字节存活超时（毫秒）。服务端只接受与 ALPN 匹配的版本；凭据不符时回 `01` 并结束。通过时回 `00` 和本端 4 字节存活超时。两端期限均为 1 至 2147483647；非法版本、期限或截断终止会话。
4. 认证成功后进入帧流，只有收到完整且允许的 OPEN 后，出口才解析目标、绑定 UDP 对端或启动 TUN 组件。每次会话独立认证，包括能力探测。

## 帧和会话

帧格式为 `type:u8 | length:u16 | payload:length`。TCP 的读写块、TLS 记录、帧和数据报边界相互独立。

| 类型 | 载荷 | 语义 |
|---|---|---|
| `00` DATA | 0–16384 字节 | 按顺序拼接为本方向的字节流，包括 OPEN / RESULT 和报文 |
| `01` END | 空 | 本方向已完成写入。数据报没有独立半关闭，只排空在途报文并完成反方向 END |
| `02` HEARTBEAT | 空 | 不计业务量，不进入报文，不要求回显 |
| `03` CANCEL | 空 | 仅 v7，立即撤销整条会话，不是正常 EOF，不回送 CANCEL |

不认识的类型、非法长度、残帧、重复 END 及 END 后除完整空心跳外的任何数据均为协议错误。双向 END 前发生的 TLS EOF 或复位均表示会话中断。双向 END 后等待实际 TLS 关闭。IP 组件输入已排空、输出已交付且进程正常退出，出口才会正常结束 IP 会话。

完成协商后，心跳周期取双方存活超时较小值的三分之一（至少 1 毫秒）。每一端独立判断对端沉默期限。主动停读期间用排空期限约束背压；心跳不会延长排空期限或在收到 END 后无限保留另一方向。

[UU 映射](../transports/uu/docs/transport-contract.md)不保证端到端传递 TCP FIN。已协商 TLS、等待 AUTH 应答时主动撤销，客户端用有界的 TLS `close_notify` 通知出口，不发送 OPEN。v6 等 RESULT 时的撤销也使用提前的 TLS 关闭，不为取消而补发应用 END，出口据此取消尚在进行的解析或拨号。

已认证的 v7 会话尚未发 END 时，主动撤销会在仍可写的 TLS 中尽力发送 CANCEL。帧流的撤销通知最多等待本端存活期限和 2 秒中的较小值。写入完成不证明对端已释放接口；外层彻底断开时需依靠远端连接关闭或存活超时回收。参见[协议兼容与取消验收](protocol-e2e.md)。

## OPEN 和 RESULT

客户端 DATA 前缀：`kind:u8 | mtu:u16 | target?`。

| kind | MTU 字段 | 后续字段与效果 |
|---|---|---|
| `00` 探测 | 0 | 无目标，仅返回配置能力和上限，结束会话 |
| `01` UDP | 0 | [v6 OPEN 地址](../core/docs/tcp.md#目标与结果)：`01` + IPv4 4 字节、`04` + IPv6 16 字节，或 `03` + 非零 u8 长度 + UTF-8 主机名；末尾均为非零 u16 端口 |
| `02` IP | 1280–9000 | 无目标，设置本次虚拟接口的 MTU 上限 |

服务端 DATA 前缀：`status:u8 | capabilities:u8 | mtu:u16`。能力位 `0x01` 表示 UDP，`0x02` 表示 IP，其余位必须为 0。未启用 IP 时 MTU 为 0；启用时返回出口上限，IP 成功响应返回双方允许的较小值。缺少所请求能力但声称成功、MTU 非法或超过请求值，均不能交付会话。

- `00` 成功。UDP 仅表示已在出口解析并[绑定指定对端](https://man7.org/linux/man-pages/man2/connect.2.html)，不证明应用收到数据或能够响应。IP 表示本次 Linux 虚拟接口已就绪，不证明出口公网路由可用。
- `01` 至 `08` 沿用 v6 结果语义，`07` 表示未启用所需能力。
- `09` 表示 Linux 接口未能建立（`ERR_TUN_DEVICE`），例如已有 IP 会话、缺少权限或转发未开启。`0a` 表示 UDP 目标解析错误或超时（`ERR_TARGET_DNS`）。

示例：IP 请求的 DATA 前缀为 `02 05 00`，表示请求 1280 字节。成功结果 `00 03 05 00` 表示已启用两种能力，本次使用 1280 字节。外层包长、身份和路由不在这个前缀中。

## 业务报文

应答成功后，两方向均使用重复的 `length:u16 | packet:length`，长度不含前缀。完整报文可以跨多个 DATA 或与其他报文共用一帧；未收齐时不向目标或系统接口提交部分内容。流量计量不含 2 字节前缀、握手、TLS、心跳或传输外壳。

**UDP** 只承载 UDP 载荷，允许空报文；IPv4 载荷最多 65507 字节，普通 IPv6 载荷最多 65527 字节。实际可达长度取决于路径 MTU。一个会话仅与一个对端通信，不根据回包更改目标。上行遵守写入背压；下行不能让目标停止发包，阻塞时只丢弃完整 UDP 报文，待恢复后记录数量。不存在 UDP 交付保证。

**IP** 承载一整个 IPv4 或 IPv6 包，长度不能大于协商 MTU。校验版本、首部与包长，保留扩展首部和原始分片，由目标 IP 栈重组。客户端使用 `10.77.0.2` 和 `fd77:7477:696e::2`；[Linux helper](../networking/packet/linux/tun.c)校验源地址和回包目的地址。helper 独占非持久 TUN，管道起始的 `00 00` 仅在本机表示就绪，不发送到远端。Linux 端路由、转发、权限与恢复见[Linux IP 出口](linux-tun.md)。

IP 隧道直接承载 TCP、UDP、QUIC 等 IP 流量，不依赖单目标 UDP 开关。双栈 MTU 下限按 [IPv6 的最小链路 MTU](https://www.rfc-editor.org/rfc/rfc8200.html#section-5)设置；[QUIC Initial](https://www.rfc-editor.org/rfc/rfc9000.html#section-14.1)要求足够的 UDP 载荷空间。外层仍是有序字节流：某段丢包会推迟后续报文，IP 会话中的不同流也可能一起等待。隧道不终止内层 QUIC、重写 HTTPS 或替应用重试。

## 实现与验证

- [客户端](../core/crates/tunnel/src/open.rs)的 `open_packet` 返回隧道，以及出口给出的能力与 MTU。`Tunnel::peer` 是本次实际拨号地址，可能是回环地址，不是 UU 或 Cloudflare 公网端点清单。能力探测返回时会话已经正常关闭；UDP 和 IP 的隧道双向传递长度前缀字节流，每次读取的边界不是协议边界。正常退出用 `finish` 并等待 `closed`，撤销使用 `Abort` 或 `destroy`；双向 END 完成前丢弃隧道也按撤销处理。
- 在[隔离环境](../CONTRIBUTING.md#验证命令)中运行 `bin/test-core -p twinferry-tunnel -p twinferry-server`，核对拒绝路径、回收、背压与双栈 UDP。测试中的替身组件仅验证协议，不证明真实 TUN 可用。不带参数的 `bin/test-core` 另用[独立协议实现](../tests/integration/wire.py)双向核对线上字节。
- 在专属的无外网 Linux 网络空间运行 `bin/test-network packet`、`bin/test-network weak`、`bin/test-network outage`，以及[四进程互通](uu-e2e.md#一次跑完-uu-与内核互通)。实际 Cloudflare 客户端的本地 WSS 检查见[传输线路](transports.md#离线验证)。离线检查不能替代真实账号、Apple 系统扩展与跨网验收。
