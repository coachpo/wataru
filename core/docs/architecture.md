# 内核架构与 TCP 协议

[文档导航](README.md) · [运行手册](operations.md) · [安全边界](security.md)

## 连接关系

```text
手动 / 系统代理 → SOCKS5、HTTP 或 CONNECT ┐
透明代理 → 本机扩展桥 → TCP 或 UDP         ┘→ 业务策略 ┬→ 本地直连
                                                     └→ 代理分支
固定 TCP 映射 ────────────────────────────────────────→ 代理分支
Packet Tunnel → 按系统路由接管的 IP 包 → 本机扩展桥 ──→ 代理分支

代理分支 → 出口与线路选择 → 通用 TCP、UU 或 Cloudflare 承载端到端 TLS 1.3
        → server.js ┬→ v6：检查 TCP 目标 → 出口解析和拨号
                    ├→ v7：能力探测或单目标 UDP
                    └→ v7：Linux TUN → 内核转发
```

[接管](../../docs/capture.md)决定哪些流量进入内核，[业务策略](../../docs/policy.md)决定目标是直连还是代理，[线路选择](../../docs/routing.md)决定如何抵达指定出口。命令行未指定策略文件时，代理统一交给出口。**固定 TCP 绕过业务策略，直接进入出口与线路选择**。显式诊断独立检查所选线路，不反映某个普通请求必然使用的路径。

透明代理和独立 DNS 接管使用不同的 Provider。按目的地址工作的 TUN 在接管前把地址规则转成系统路由；已接管的包只能发往远端，不再转成本机 TCP 代理。具体边界见[扩展数据路径](../../docs/extensions.md)和 [DNS 分流](../../docs/dns.md)。

隧道 TLS 在客户端与出口终止。每条 v6 隧道只承载一个 TCP 目标；外层映射即使共用设备会话，也要为每条隧道提供独立、有序、双向的字节流。内层帧表达方向结束、尾部排空和错误，不能假定外层能传递 TCP 半关闭。TwinFerry 不池化业务 TCP 隧道，不恢复旧流，不重放请求。v7 的 IP 会话承载多个 IP 流，报文边界和队头阻塞见[数据报协议](../../docs/packet.md)。

## 模块职责

`core/` 下的 [client.js](../client.js) 和 [server.js](../server.js) 分别启动对应的 `main.js`。[daemon.js](../daemon.js) 和 [bin/tunnel](../bin/tunnel) 负责内核进程监管、就绪控制和启动配置，不处理业务字节。[Linux 管理命令](../../docs/linux.md)另行管理出口、UU 和 Cloudflare 组件。

[macOS 控制台](../../apps/macos/Package.swift) 通过 [desktop.js](../desktop.js) 和 [src/control/](../src/control/) 连接入口端的本地监管。控制请求、探测标识和指标不写入线上协议，普通客户端不启动桌面采样。[本地接口与数据口径](desktop-control.md)单独说明。

[传输池](../src/control/transports.js)按配置监管 [uu-client](../../transports/uu/crates/uu-client/) 和 [cloudflared](../src/control/cloudflare.js)。两者分别提供到 Linux 出口的回环 TCP 端点，使用独立的外层授权，不持有内层客户端凭据和服务器私钥。通用 TCP 不产生受管组件。传输状态经 IPC 提供给入口进程；单个辅助进程退出时只重建该组件，不必更换本地代理监听。以 UU 为例：

```text
Mac    应用 → client.js → uu-client 的回环端点
                              ⇅ UU 会话（P2P 或 TURN）
Linux  目标 ← server.js 127.0.0.1:57723 ← uu-host
```

`src/client/` 和 `src/server/` 互不引用，共用 `src/tunnel/` 中的隧道协议和 `src/shared/` 中的基础模块。隧道层可以依赖基础模块，基础模块不依赖隧道层或任一端。

| 模块（相对 `core/src/`） | 行为边界 |
| --- | --- |
| [client/main.js](../src/client/main.js) | 本地监听、入口模式选择、代理首字节分流 |
| [client/fixed-forward.js](../src/client/fixed-forward.js) | 固定目标 TCP 建链和原始字节交接 |
| [client/socks5.js](../src/client/socks5.js) | SOCKS5 协商、请求解析和连接接管 |
| [client/http-proxy.js](../src/client/http-proxy.js) | 普通 HTTP 逐请求路由、调度、报文转发和 CONNECT 切换 |
| [client/open-tunnel.js](../src/client/open-tunnel.js) | 客户端建链总期限、关闭取消和交接校验 |
| [client/bridge.js](../src/client/bridge.js)、[client/packet-routes.js](../src/client/packet-routes.js) | 本机扩展的会话认证、流与报文交接、TUN 路由投影及更新 |
| [packet/](../src/packet/) | v7 的能力协商、报文边界、目标 UDP 和 Linux TUN 组件 |
| [server/main.js](../src/server/main.js) | 出口接入、认证后读取及限制目标、取消拨号、结果交付和转发 |
| [shared/dial.js](../src/shared/dial.js) | 目标 TCP 拨号、超时与取消 |
| [shared/dns.js](../src/shared/dns.js) | 系统解析调度、在途查询共享与缓存 |
| [tunnel/tls-transport.js](../src/tunnel/tls-transport.js) | TLS 拨号、服务器工厂、证书身份与 ALPN 校验 |
| [tunnel/handshake.js](../src/tunnel/handshake.js) | TLS 内认证、交换存活期限和交还握手余留字节 |
| [tunnel/framed-socket.js](../src/tunnel/framed-socket.js) | 应用层 Duplex、精确读取、帧编解码、心跳、背压与关闭 |
| [tunnel/protocol.js](../src/tunnel/protocol.js) | 协议标识、目标编码、结果码和连接错误映射 |
| [shared/config.js](../src/shared/config.js) | 运行时范围、两端公共配置、凭据编码、服务器证书和客户端信任 |
| [shared/cli.js](../src/shared/cli.js) | 命令行选项与数值解析 |
| [shared/address.js](../src/shared/address.js) | 主机与端口解析、地址格式化和回环判断 |
| [shared/listener.js](../src/shared/listener.js) | 监听地址冲突判断、固定入口同端口拨号时过滤回指地址 |
| [shared/socket-reader.js](../src/shared/socket-reader.js) | 握手期间按需读取字节，交还未消费数据 |
| [shared/relay.js](../src/shared/relay.js) | 双向转发、TCP 排空和半关闭 |
| [shared/service.js](../src/shared/service.js) | 监听、连接上限、就绪通知和进程退出 |
| [shared/log.js](../src/shared/log.js) | 日志背压、错误输出和进程级异常处理 |

## 线上协议

本节只定义 TCP 的 `simple-tunnel/6`（v6）。同一出口监听点接收的 [`twinferry/7`](../../docs/packet.md) 使用独立 ALPN、AUTH 版本、OPEN 与 RESULT；不能用 v6 解释 v7 的业务数据。旧 TCP 出口可继续用于 v6，不能通过它提供 UDP 或 IP 隧道。本机扩展的 [`twinferry/local-2`](../../docs/control.md#系统扩展) 不属于出口协议。

多字节整数均为网络字节序。TCP、TLS 记录、应用帧和应用写入的分界彼此独立。握手、地址和结果都按字节数读取，解析器必须保留同批后续字节。

### 传输与认证

1. 客户端连接配置的 TCP 地址。双方只交接 TLS 1.3、套件 `TLS_CHACHA20_POLY1305_SHA256`、ALPN `simple-tunnel/6` 的连接。TLS 握手完成前收到 FIN，服务端即结束该连接。通过校验后交付的 TLS 通道才允许独立关闭读写方向。
2. 客户端验证证书链与预期 DNS 或 IP 身份，确认 ALPN 后才发 AUTH。服务器按版本和固定长度凭据进行校验，不使用 mTLS。
3. 两端在 TLS 内交换下表字节。认证成功后进入帧流，服务器只在完整读到 OPEN 且目标获准后解析域名和拨号。

| 消息 | 字段顺序 |
| --- | --- |
| 客户端 AUTH | 版本 `0x06` 1 字节、凭据原始值 32 字节、客户端存活期限 4 字节 |
| 服务端通过 | `0x00` 1 字节、服务端存活期限 4 字节 |
| 服务端凭据不符 | `0x01` 1 字节，随后关闭 |

存活期限以毫秒计，范围为 1 至 2147483647。版本不符、期限非法、握手截断或非成功应答均终止建链。每端按本地期限判断失联，双方使用较小期限计算发送间隔。

### 帧与应用字节流

每帧包含 1 字节类型、2 字节载荷长度和对应载荷。长度只计算载荷。所有帧都在 TLS 内。

| 类型 | 载荷 | 语义 |
| --- | --- | --- |
| `0x00 DATA` | 0 至 16384 字节 | 正常应用数据，零长度不产生应用字节 |
| `0x01 END` | 空 | 本方向应用 EOF，只允许一次 |
| `0x02 HEARTBEAT` | 空 | 单向存活信号，不进入应用数据，不需要应答 |

未知类型、超长、非法载荷、残帧、重复 END 或 END 之后的 DATA 都是错误。END 后只允许完整合法的心跳。解析同批帧时先检查相邻的非法尾部，再交付应用 EOF。后续错误无法撤销已交付的前缀或 EOF。

### 目标与结果

OPEN 和 RESULT 分别是两个方向 DATA 流的前缀，允许跨帧。OPEN 依次为地址类型、地址和 2 字节非零端口。

| 地址类型 | 地址字段 |
| --- | --- |
| `0x01` | IPv4 的 4 字节 |
| `0x03` | 1 字节非零长度及相应数量的 UTF-8 域名字节 |
| `0x04` | IPv6 的 16 字节 |

服务器向客户端交付一次单字节 RESULT。成功后剩余 DATA 是应用字节。客户端收到成功码还要确认本地连接和隧道都可交接。已经失败的上游不能报告成功，合法的单向结束仍可读取反向数据。各入口在停读且读取队列达到高水位时，发送 OPEN 和交接成功隧道前检查已有的本地 TCP 错误。在 TLS、AUTH 或 RESULT 持续等待期间，也会在本地写侧空闲时用空写检查复位，不读走应用字节、不把正常 FIN 当作取消。发送 OPEN 或交接前，若前序 HTTP 响应已有在途写入，只让当前 I/O 回调先执行，不把后序建链排在前序业务写入之后。等待仍受原建链期限约束，空写成功不证明对端存活。

出口设置 `--allow-target` 时先比较 OPEN 中的主机与端口，不匹配则返回 `0x02`，不提交 DNS 或拨号。匹配时使用出口配置的地址拨号。该限制只适用于经过此出口实例的 TCP 请求，不能与 UDP 或 IP 转发同时启用，不约束本地直连或独立的 UU 映射。匹配规则见[身份与授权](security.md#身份与授权)。

| 结果 | SOCKS5 REP 对应语义 |
| --- | --- |
| `0x00` | 成功 |
| `0x01`、`0x02` | 常规失败、规则不允许 |
| `0x03`、`0x04` | 网络不可达、主机不可达 |
| `0x05`、`0x06` | 连接拒绝、超时 |
| `0x07`、`0x08` | 命令不支持、地址类型不支持 |

## 半关闭与资源回收

- `SocketReader` 将握手尾部按序归还。帧流的 `readExactly()` 与流式读取互斥。精确读取等待足够字节后才完成，流式读取根据消费速度暂停和恢复 TLS 读取。内部明文队列使用 256 KiB 高水位和 64 KiB 低水位。
- 写入按 16 KiB 分帧。底层写满后在 `drain` 续写未发送部分。取消时移除等待监听，当前及排队的写入、结束回调和 `finished()` 都要收尾一次。
- END 只结束应用方向。写侧排空本地 END 且读到对端 END 后才结束 TLS 写侧。双向 END 未完成时遇到 TLS EOF 或异常关闭按取消或截断处理。应用半关闭后仍能取消在途拨号、迟到的连接和活动上游。
- `finished()` 等待 TLS 实际关闭。自动销毁进入关闭等待时，仍须传播 TLS 错误、尾部错误、取消和超时。TLS 先正常关闭时，已接收的应用字节仍要交付。
- 普通 TCP 停读时的复位检查随连接而非单次请求管理，覆盖建链、排队及上传背压。恢复读取即停止定时检查；读侧结束、写侧结束或连接关闭均移除观察。检查不会向已结束写侧的连接或 TLS 流空写。
- `relay()` 让正常结束的源保留对端的排空机会。最后一块 TCP 数据写完才调用 `end()`，排空期限持续到实际 TCP 端点。失败时对尚可重置的普通 TCP 发送 RST。已请求写侧 shutdown 的 socket 和 TLSWrap 禁用 `resetAndDestroy()`。
- 已建隧道分别定时发送心跳。发送不依赖另一方向有没有数据，控制写最多一条在途。仅对端送达的 TLS 应用字节刷新接收期限。主动停读时由 TCP 排空或 HTTP 请求期限约束，恢复读取时重新计时。双向 END 后停止心跳，TLS 关闭等待有独立期限。

## 固定 TCP 入口

指定 `--target` 后，监听端口只用于固定目标，每条本地 TCP 连接独立建链。目标始终由 Linux 出口解析或拨号，包括 `127.0.0.1:8080`。接入时立即暂停本地读取并启动建链，不等首字节，允许目标先发送欢迎消息。交接后按序转发早到数据及 FIN，沿用双向 END 和排空流程。失败时关闭连接，不插入代理响应；即便传输 HTTP，也不会解析请求或切换目标。

本地监听与实际拨号端点 `--server` 不能回指同一入口。固定模式在报告监听就绪前检查已知地址；同端口拨号时按实际 DNS 候选过滤自指地址，保留其余地址顺序，证书身份校验不变。此处比较的是转发器地址，不是出口的业务目标。

## 代理调度

**SOCKS5** 使用无认证方式，只接受 TCP CONNECT。方法协商失败回 `0xff`。代理应答的绑定地址为 `0.0.0.0:0`。请求解析完即暂停读取，建链时的早到字节按序交还给双向流。

**HTTP CONNECT** 使用 authority，默认端口 443。IPv6 目标写作 `[IPv6]:port`，编码器接受十六进制分组与 `::`，内嵌 IPv4 请写成十六进制，例如 `[::ffff:c000:201]:443`。等待前序普通报文完成再写状态行，建链期间暂停本地读取。成功后先转发同批早到数据，然后透传双向 TCP。

**普通 HTTP** 接受 `http://` 绝对地址。每个请求都从 URL 确定目标并独立建链，按目标更新 Host，移除逐跳字段、代理认证字段以及 Connection 指定的字段。分块正文和 trailer 经解析后重建。

- 同一代理连接按接收顺序调度。连续 GET、HEAD、OPTIONS、TRACE 最多同时处理 4 条，响应按请求顺序写回。其他方法独占，前序请求体与响应都完成后才开始。
- 已有完整请求头等待时暂停下一批输入，解析器同批交付的请求仍可排队。不能暂停当前必须读完的请求体。后序已排队的响应受前序写入顺序约束，静默请求各自计时。
- 提前响应需摘除上传管道、释放对应隧道、排空剩余请求体或关闭本地连接。取消覆盖活动请求和等待队列。HTTP 解析器为 CONNECT 移交连接时，前序写入仍按实际写回调解除背压。
- 已有未完成报文时，解析错误不能直接写入原始错误行。已开始的不完整响应需要显式失败，避免应用把关闭分帧的前缀当作完整响应。

## DNS 和接入名额

出口使用系统 `dns.lookup`，IP 字面量直接拨号。启用缓存时按主机、地址族、hints 和 all 合并在途工作，给各次拨号独立的候选地址列表。取消只移除该等待者。无人等待的任务退出队列，已提交的系统查询实际返回后释放名额，结果不能覆盖其他批次。

系统查询提交量按 `UV_THREADPOOL_SIZE` 的规模约束，默认 4，上限 1024。调用方的取消不能中断已经执行的系统查询。接入上限按角色的入站连接计算，包含正在握手的连接。TLS 关闭后尚在排空的上游继续占用出口名额。默认值、超时和资源边界见[运行手册](operations.md)。
