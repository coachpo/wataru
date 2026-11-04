# 架构与协议

本文描述已实现系统，不把后续建议当作现有能力。使用范围见[项目入口](../README.md)，配置见[运行与配置](operations.md)，信任与完整性限制见[安全边界](security.md)。

## 组件与依赖

```text
应用 ── SOCKS5 / HTTP ──> client.js ── 加密 TCP ──> server.js ── TCP ──> 目标
                            │                       │
                            └──── tunnel.js ────────┘  共享协议实现
                            └──── util.js ──────────┘  socket / DNS / 生命周期

bin/tunnel ──> daemon.js ──> server.js 或 client.js
```

应用到本地代理的链路不额外加密；目标原本使用 HTTPS 等协议时，其端到端加密仍然保留。SOCKS5 / CONNECT 每条代理 TCP 连接对应一条加密 TCP 隧道；普通 HTTP 每次请求对应一条隧道，同一代理 TCP 连接可按请求访问不同目标。每条隧道只连接一个服务器侧上游 TCP，不做隧道多路复用。

| 文件 | 责任与关系 |
| --- | --- |
| [client.js](../client.js) | 本地入口分流与 SOCKS5 协商；将 HTTP 交给共享端口上的 HTTP 处理器 |
| [http-proxy.js](../http-proxy.js) | 使用 Node.js HTTP 解析器逐请求选择目标、流式转发正文 / 响应，处理 CONNECT、请求头限制与 IPv6 URL 规范化 |
| [client-tunnel.js](../client-tunnel.js) | 客户端拨号、隧道握手、目标状态读取的共同期限和取消；成功后把隧道交给代理处理器 |
| [server.js](../server.js) | 验证隧道、读取加密目标头，使用服务器侧 DNS 连接目标，回传状态并中转；不提供 SOCKS5 / HTTP 入口 |
| [tunnel.js](../tunnel.js) | 两端共用的密钥派生、握手、目标编码、记录层和 `TunnelSocket`；协议格式的唯一实现 |
| [util.js](../util.js) | `SocketReader`、`dial`、`relay`、DNS 缓存、参数和口令读取、监听及信号处理；不放密码协议逻辑 |
| [daemon.js](../daemon.js) | 监督一个 Node.js 入口进程，负责重启、退避、PID 文件、后台日志和停止信号 |
| [bin/tunnel](../bin/tunnel) | 加载 shell 配置、按角色组装参数、探测监听、调用 daemon；不参与流量处理 |

运行时只使用 Node.js 内置模块；没有构建产物、数据库或第三方运行时依赖。

## 连接生命周期

1. `startService()` 接受本地 / 隧道连接，设置常驻错误监听、TCP keepalive、`allowHalfOpen`，并跟踪连接以便退出时销毁。
2. 客户端用 `SocketReader` 读取首字节：`0x05` 走 SOCKS5，其余暂停 socket、交还缓冲字节并转入 Node.js HTTP 解析器。每个 SOCKS5 / CONNECT 会话或普通 HTTP 请求解析目标后，`openTunnel()` 用 `dial()` 连接服务器。
3. 两端执行临时 X25519 握手；客户端验证服务器确认值，然后发送加密目标头。
4. 服务器完整解密并解析目标头之后才 `dial()` 上游。域名解析经 `createDnsLookup()`，IP 字面量不需要目标 DNS 查询。拨号期间隧道完整关闭会取消拨号；成功返回时再次检查取消，避免 DNS 或 TCP 建连迟到后遗留上游，合法单向结束不会取消。
5. 服务器在隧道中回一个状态字节；成功时客户端向应用回复 SOCKS5 成功或 HTTP CONNECT `200`，普通 HTTP 使用该隧道执行本次上游 HTTP 请求。`openTunnel()` 的共同期限覆盖步骤 2 中开始拨号至收到此状态；本地连接关闭会取消在途建链，成功后移除阶段计时器。
6. SOCKS5 / CONNECT 和服务器上游使用 `relay()` 双向 `pipe()`；普通 HTTP 使用内置请求 / 响应流按报文转发，保持 pipeline 响应顺序。隧道写侧结束先发送认证结束记录再 TCP FIN，另一方向仍可继续接收；错误或取消销毁连接。

DNS 使用系统 `dns.lookup`，并非自行查询权威 DNS：正向缓存默认 60 秒，负向 5 秒，最多 1024 项，达到容量时淘汰最早插入的一项。缓存键包含 hostname、family、hints、all；禁用缓存时直接调用系统解析器。`lookup({all:true})` 返回地址数组，兼容 Node.js 的地址族选择路径。

### 本地协议边界

- SOCKS5 仅协商无认证方式，仅支持 TCP `CONNECT`；IPv4、IPv6、域名使用 SOCKS5 对应地址类型。`BIND` 和 `UDP ASSOCIATE` 返回 `0x07`，没有可用认证方法返回 `0xFF`。
- HTTP `CONNECT` 只用 authority 决定目标，不向目标转发 CONNECT 请求头；建链期间暂停本地读取以保留早到字节，成功后先转发已解析的剩余字节，再恢复双向流。
- 普通 HTTP 只接受 `http://` 绝对地址，按每个请求独立建隧道，因此 keep-alive / pipeline 可跨目标。移除连接专属、代理认证与 `Connection` 指定的逐跳头，按 URL 更新 Host；正文分块编码和 trailer 在两跳分别重建。保留绝对形式请求目标，正文和响应流式转发，不再原样透传整条代理连接。
- 请求头限制由 Node.js 内置解析器的 `maxHeaderSize=16 KiB` 执行，解析错误 / 超限回 `400`；正文不计入头部限制。此配置使用 Node.js 的头部计数语义，不是手写缓冲区的精确线上总字节算法。
- 为保持原有响应透传范围，上游响应解析预算使用 `Number.MAX_SAFE_INTEGER`，两侧 `maxHeadersCount=0` 不按字段数量裁剪。它们是宽松解析配置，不是实际最大容量、内存上界或资源保障；版本能力假设与重审条件见[贡献指南](../CONTRIBUTING.md#设计与开发原则)。
- URL 中 IPv6 方括号在编码隧道目标前移除，避免将 `[::1]` 误作域名。CONNECT authority 的 IPv6 文本仍受下述纯十六进制编码边界约束。

## 线上协议 v0x03

### 握手与密钥派生

```text
客户端 → 服务器  [version=0x03][e_c:32]
服务器 → 客户端  [version=0x03][e_s:32][confirm_s:32]
客户端 → 服务器  加密目标请求头
```

`e_c`、`e_s` 是每条连接新生成的 X25519 公钥；服务器确认值是未加密的 HMAC，不是 AEAD 数据记录。客户端收到服务器响应后即可发送首条记录；隧道握手需要一次往返，此外仍需 TCP 建连和服务器连接目标。

```text
psk = scrypt(UTF8(password), "simple-tunnel/psk/v1", 32 bytes,
             N=2^15, r=8, p=1)
ss = X25519(本端临时私钥, 对端临时公钥)
transcript = e_c || e_s
okm = HKDF-SHA256(ikm=ss, salt=psk,
                  info="simple-tunnel/v1" || transcript, length=72)
c2s.key = okm[0:32]    s2c.key = okm[32:64]
c2s.prefix = okm[64:68]  s2c.prefix = okm[68:72]
confirm_s = HMAC-SHA256(s2c.key, "server-confirm" || transcript)
```

PSK 启动时派生一次；ECDH 每连接一次。全零 ECDH 结果被拒绝，服务器确认值用常量时间比较。客户端认证没有单独确认消息：服务器必须成功解密第一条目标记录，才会尝试连接上游。上述 `v1` 派生标签是当前代码中的固定字节串，不等于线上版本 `0x03`。

### 记录层

```text
| type:1 | length:2，大端 | ciphertext:length-16 | tag:16 |
```

- 算法为 `chacha20-poly1305`；AAD 是前 3 字节明文帧头。
- nonce 为 4 字节方向前缀加 8 字节大端记录计数器；发送和接收分别计数，起点均为 0。
- 数据帧为 `0x00`，单帧明文最多 16 KiB，长度字段合法范围为 `[16, 16384+16]`。认证结束帧为 `0x01`，必须为空载荷，长度字段为 16，整条结束记录为 19 字节。
- 大块写入被切成多个记录。结束记录与数据记录使用连续计数器；单方向合计最多 `2^48` 条记录，超限断开，不做 rekey。这不是流量配额，也不代表经过审计的密码学安全用量承诺。
- 完整记录的认证失败、非法帧长、未知类型均导致错误销毁；可用时用 TCP RST 通知对端。
- 写侧 `end()` 排空认证结束记录后半关闭 TCP。接收方只有收到认证结束记录、没有残余密文且收到干净 TCP EOF，才正常结束可读侧；结束之后的任何字节、重复 / 非空结束记录、缺少结束记录或不完整帧都会报错。已交付的合法明文前缀不会被回滚，应用仍应处理流错误；见[完整性边界](security.md#完整性限制)。

### 目标与状态

```text
客户端 → 服务器  | atyp | addr | port:2，大端 |
服务器 → 客户端  | status:1 |
随后             双向应用字节流
```

地址使用 SOCKS5 编码：IPv4 `0x01` 加 4 字节地址，域名 `0x03` 加 1 字节长度和域名字节，IPv6 `0x04` 加 16 字节地址。当前 IPv6 文本编码器仅接受十六进制分组与 `::` 压缩，不接受内嵌点分 IPv4 文本；SOCKS5 的二进制 IPv6 地址会先转换成十六进制文本。解码拒绝空域名、未知类型和端口 0。目标头是解密后字节流中的前缀，**不要求完整落在一条记录或一次 TCP 到达内**。

状态码与 SOCKS5 REP 共用：`0x00` 成功、`0x01` 常规失败、`0x02` 不允许、`0x03` 网络不可达、`0x04` 主机不可达、`0x05` 连接拒绝、`0x06` TTL / 超时、`0x07` 命令不支持、`0x08` 地址类型不支持。服务器通过 `mapConnectError()` 映射连接错误；SOCKS5 直接回传，HTTP 将 `0x06` 映射为 `504`、其他失败为 `502`。

## 实现不变量与取舍

- **协议实现共享**：变更 `tunnel.js` 要同时考虑客户端和服务器。改变线上格式或认证 / 结束语义时需明确版本与成对升级方案，不能只改一端。
- **精确读取与流读取互斥**：握手用 `SocketReader`，释放时交还未消费字节；解密目标头 / 状态用 `readExactly()`，剩余明文留队。开始 `pipe` / `data` / `_read` 后不能再精确读取，避免丢字节和重排。
- **认证半关闭保留**：`TunnelSocket`、接入 socket、拨号 socket 都保留 `allowHalfOpen`；HTTP 处理器还保留 HTTP 层的 `httpAllowHalfOpen`，避免应用发完请求即 FIN 时截断仍在等待的响应。隧道写侧认证结束不能使另一方向丢失仍在回传的数据。正常底层关闭后仍须排空已解密但未消费的明文。
- **背压不是丢弃**：`raw.write()` 返回 false 时，等待 drain 后续写同一块数据的剩余帧；读侧 `push()` 返回 false 时暂停底层读取。明文队列高 / 低水位为 256 / 64 KiB，低水位恢复不能只依赖下一次 `_read()`。这些是调节水位，不是整个进程内存的硬上界。
- **错误监听无空窗**：socket 和隧道从创建起常驻 `error` 监听，尤其握手成功到上游建连 / relay 之间。`try/catch` 不能替代异步错误监听；显式写入用 `writeTo()` 检查已销毁或写侧已结束状态。
- **错误传播到应用**：`relay()` 解开双向 pipe 后，将隧道错误传播到另一侧；可重置的 TCP socket 优先发 RST，其他流以 `destroy(err)` 结束，避免内部已报截断、应用却只看到正常 FIN。
- **单目标隧道而非多路复用**：故障隔离与实现简单，代价是每个 SOCKS5 / CONNECT 会话、每个普通 HTTP 请求额外 TCP / 握手开销和文件描述符。HTTP 代理连接复用不改变这一隧道边界。
- **不伪装 TLS、不填充**：自定义协议可被识别，记录长度和通信时序可见；不用流量伪装换取复杂度。
- **共享启动样板**：CLI / 监听 / 信号处理在 `util.js`，角色特有行为留在对应入口，监督逻辑独立于数据路径。

既有默认连接数、空闲超时与缓存限制是当前行为，不能因为设计原则偏向宽松能力而擅自删除。修改依据及验证要求见[贡献指南](../CONTRIBUTING.md)。
