# 架构与协议

本文维护当前实现。旧 PSK / `0x01–0x03` 和 TLS `simple-tunnel/4` 格式仅作为[历史记录](review-2026-11-04.md)，不再受支持。使用见[项目入口](../README.md)，配置见[运维](operations.md)，信任见[安全边界](security.md)。

## 组件与依赖

```text
应用 ── SOCKS5 / HTTP ──> client.js / http-proxy.js
                             │ client-tunnel.js
                             │ TLS 1.3 + simple-tunnel/5
                             ↓
                         server.js ── TCP ──> 目标

两端共用：tls-transport.js → tunnel.js AUTH → framed-socket.js DATA/END
          protocol.js（常量 / 地址 / 状态）   util.js（socket / DNS / relay）
配置：config.js       监管：bin/tunnel → daemon.js → 角色进程
```

SOCKS5 / CONNECT 每连接一条 TLS 传输；普通 HTTP 每请求一条，同一代理连接可跨目标。每条传输只连接一个上游，不做传输多路复用。只有 client→server 链路由本隧道加密；目标本身的 HTTPS 等端到端加密仍保留。

| 文件 | 责任 |
| --- | --- |
| [client.js](../client.js) | 本地协议分流与 SOCKS5 协商 |
| [http-proxy.js](../http-proxy.js) | HTTP 请求路由、CONNECT、pipeline 调度和错误边界 |
| [client-tunnel.js](../client-tunnel.js) | TCP / TLS / AUTH / 目标结果的共同期限、取消和交接检查 |
| [tls-transport.js](../tls-transport.js) | TLS 客户端可信拨号、TLS 服务端工厂；不负责客户端 token 认证 |
| [tunnel.js](../tunnel.js) | TLS 就绪后执行 AUTH，交接为应用分帧流 |
| [framed-socket.js](../framed-socket.js) | DATA/END Duplex、精确读取、背压、半关闭、EOF 与取消 |
| [protocol.js](../protocol.js) | ALPN / 应用版本、地址编码及 SOCKS 状态 |
| [config.js](../config.js) | 受支持运行时、凭据格式、服务器 PEM 身份和客户端 CA / 名称 |
| [server.js](../server.js) | 认证和目标解析后拨号、服务器 DNS、出口 relay |
| [util.js](../util.js) | socket 工具、DNS、监听、信号与 relay；不实现密码记录 |
| [daemon.js](../daemon.js)、[bin/tunnel](../bin/tunnel) | 子进程监管及 shell 用户入口，不参与流量 |

运行时仅 Node.js 内置模块，没有数据库或构建产物。

## 连接生命周期

TLS 传输使用标准 `TLS_CHACHA20_POLY1305_SHA256` 套件，密码实现与记录序号仍由 OpenSSL 管理。它延续旧传输使用的算法与较宽记录空间，不把 ChaCha 的预算套给 AES-GCM，也不依赖未验证的主动 KeyUpdate 能力。当前没有实际最大吞吐 / 容量承诺；若未来增加其他套件，需要同时核验目标运行时的密钥使用预算与更新策略，而不是引入猜测性的流量上限。

1. 服务器使用 `createTlsServer()` 接受 TLS 连接；客户端本地监听仍是 SOCKS5 / HTTP 明文入口。TLS 握手阶段由工厂的超时与失败回收管理，TLS 就绪后交付的 `TLSSocket` 纳入共享连接生命周期。
2. 客户端解析本地目标后，`openTunnel()` 调用 `dialTls()`；TLS 为 1.3，证书链、预期主机身份及精确 ALPN 必须通过。
3. 只有验证通过后才发送独立客户端凭据；服务器 AUTH 通过后才交付应用流。
4. 客户端发送 OPEN 目标前缀，服务器完整解析后才 `dial()` 上游。服务器域名经系统 `dns.lookup` 缓存解析，IP 字面量不需查询。
5. 服务器在 DATA 流回一个 RESULT 状态字节。客户端每次异步阶段后及实际接管前检查本地关闭 / 流失败；然后回复本地成功或发上游 HTTP 请求。
6. SOCKS5 / CONNECT 与服务器出口用双向 `relay()`；普通 HTTP 由内置请求 / 响应流按报文转发。写侧发送应用 END 只结束该方向的应用流，仍保留 TLS 写侧；本地 END 排空且收到对端 END 后才结束 TLS。

客户端默认 15 秒共同期限从开始建立传输到收到目标结果，包含 TCP、TLS、AUTH 和目标等待，不包含本地解析、HTTP 顺序屏障、后续业务或成功后的空闲。关闭取消在途阶段；合法单向结束不当作取消。服务器同名参数仅控制目标 TCP 拨号，隧道关闭也会取消 pending / 迟到上游。

## TLS 与 AUTH

客户端使用 Node.js 默认 CA 信任，或显式提供私有 CA；使用标准主机名 / IP SAN 检查。DNS 身份明确用于 SNI；连接 IP 时可指定预期 DNS 身份。没有关闭证书校验的配置。精确协商 **`simple-tunnel/5`**，TLS / 身份 / ALPN 失败直接终止，不尝试旧端点。

这是 TLS 上的专用应用协议，**不是远端 HTTPS CONNECT 代理**。Node.js / OpenSSL 负责密钥交换、密码套件、TLS 记录与加密；应用不再包含 X25519、scrypt、HKDF、确认 HMAC、自定义 nonce / AEAD 或口令指纹。

AUTH 在 TLS 内、应用分帧前执行：

```text
客户端 → 服务器  | AUTH_VERSION=0x05:1 | token:32 |
服务器 → 客户端  | AUTH_OK=0x00 或 AUTH_REJECTED=0x01:1 |
```

凭据文件存储 32 个随机字节的规范 base64url 文本（43 字符），网络发送解码后的 32 字节；格式校验不保证熵。服务器以常量时间比较固定长度凭据；认证失败不交付目标，也不拨号。未启用 mTLS，服务端不依赖 `TLSSocket.authorized` 来判断客户端身份。

## TLS 内的薄应用分帧

AUTH 成功后，每个方向使用：

```text
| type:1 | payloadLength:2，大端 | payload:payloadLength |
```

- `DATA=0x00`，载荷最多 16 KiB；大写入分成多帧。
- `END=0x01`，载荷长度必须为 0，表示本方向的应用字节已结束；不是 TLS FIN，也不新增 CANCEL 帧。
- 长度仅指应用载荷，不再包含 16 字节密码标签。帧头和载荷都在 TLS 内，不自行认证或加密。
- 未知类型、超长、不完整帧、非空 / 重复 END、END 后任何字节均失败。
- 收到 END 后，先验证同批剩余字节，再按序排空明文并交付应用读侧 EOF；不等待 TLS EOF，因而目标可在请求半关闭后继续响应。END 后跨次到达的非法字节仍使隧道失败，不能回滚已经交付的前缀或 EOF。
- 本地 END 排空且收到对端 END 后才关闭 TLS 写侧；双向 END 完成前发生 TLS EOF / 关闭属于取消或截断，不能变成正常整隧道结束。`end()` 后再 `destroy()` 因而仍能触发对端取消清理。
- 整个隧道的正常 `finished()` 等待 TLS 实际关闭，保留关闭期间的错误监听；TLS 先关闭而应用尚未读完时，已缓冲明文仍须排空。**仅有 TLS `end` 不能证明收到 `close_notify`**；完整性仍依靠 TLS 认证的应用 END，而非裸 EOF。

### OPEN 与 RESULT

二者是 DATA 字节流的固定阶段含义，不是另外两个帧类型：

```text
客户端首段 DATA  | atyp | addr | port:2，大端 |
服务器首段 DATA  | SOCKS STATUS:1 |
随后             应用字节流，直至各方向 END
```

地址复用 SOCKS5：IPv4 `0x01` 加 4 字节、域名 `0x03` 加长度和域名字节、IPv6 `0x04` 加 16 字节。拒绝空域名、未知地址类型和端口 0；文本 IPv6 编码只接受十六进制分组 / `::`，不接受内嵌点分 IPv4，SOCKS 二进制 IPv6 会先格式化。前缀可跨帧 / 跨次到达，不要求一次读齐。

状态与 SOCKS5 REP 一致：`0x00` 成功，`0x01–0x08` 为常规失败、拒绝、网络 / 主机不可达、连接拒绝、超时、命令 / 地址类型不支持。HTTP 将超时映射 `504`，其他隧道失败为 `502`。

## 本地协议与 DNS

- SOCKS5 仅协商无认证方式和 TCP CONNECT；BIND / UDP ASSOCIATE 回 `0x07`，无可接受方法回 `0xFF`。
- HTTP CONNECT 不向目标转发其请求头；状态行等待前序 HTTP 完成，建链暂停读取保留早到字节。
- 普通 HTTP 只接受 `http://` 绝对目标，每请求路由并独立建传输；清理逐跳 / 代理认证头，按 URL 更新 Host，重建分块与 trailer。
- 每本地连接的 GET / HEAD / OPTIONS / TRACE 组可并行；其他方法隔开前后处理，正文排空且响应完成才释放屏障。本地关闭后 queued 请求不再拨号。
- 提前响应先 unpipe / 清理上游，再排空本地正文后复用。已有报文未完成时的解析错误以 RST 失败，不能插入原始 `400`；无 pending 请求时仍回 `400`。
- 请求头按 Node.js `maxHeaderSize=16 KiB` 计数，正文不计；响应解析保持宽松预算 `Number.MAX_SAFE_INTEGER` 与 `maxHeadersCount=0`，不是内存 / 容量保证。
- DNS 正缓存默认 60 秒、负缓存 5 秒、最多 1024 项，按最早插入淘汰；禁用时直接用系统解析器。缓存键包含 hostname、family、hints、all。

## 实现不变量

- 精确读取与流读取互斥，释放握手读取器时交还尾部，不能吞掉或重排数据。
- 保留 `allowHalfOpen` 与 HTTP 层 `httpAllowHalfOpen`。正常源 close（无错误且读写都完成）不等于对端已排空；relay 不能取消待写 DATA / END / `_final()`。
- 写背压必须在 drain 后续写；取消恰好一次完成当前和 queued write / end / finished。读侧高 / 低水位为 256 / 64 KiB，不是进程硬内存上界。
- socket / 分帧流从创建起常驻异步错误监听。TLSWrap 和已请求写侧 shutdown 的 TCP socket 不能用 reset 接口；取消必须回收服务端自身的上游 fd，不能依赖已半关闭的外部目标立即观察到 close。应用错误向本地传播为失败，不能掩盖关闭分帧截断。
- 已交付的合法前缀不会被后续错误回滚。END 不代表目标业务已提交或持久化，见[安全边界](security.md#完整性限制)。

保持既有连接数和阶段控制；后续改动原则与检查见[贡献指南](../CONTRIBUTING.md)。
