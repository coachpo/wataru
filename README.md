# simple-tunnel

极简加密 TCP 隧道：**服务器作为出口中转，客户端在本机提供 SOCKS5 / HTTP 代理**。只使用 Node.js 内置模块，无第三方依赖，使用一个预共享口令。

```text
应用 ── SOCKS5 / HTTP ──> client.js (127.0.0.1:57724)
                            │ 加密 TCP 隧道
                         server.js (:57723) ── TCP ──> 目标
```

SOCKS5 / CONNECT 每条代理连接对应一条独立隧道；普通 HTTP 按每次请求建立隧道，同一代理连接可访问不同目标。应用把目标域名交给代理时，由服务器解析；若应用已在本地解析成 IP，则不能消除已经发生的 DNS 查询。

## 文档导航

完整索引与文档职责见 **[文档集合](docs/README.md)**。

- [运行与配置](docs/operations.md)：参数、配置优先级、后台启停、日志、排障与升级。
- [架构与协议](docs/architecture.md)：组件、握手、记录层、数据流和实现不变量。
- [安全边界](docs/security.md)：口令、信任、DNS、日志和结束完整性限制。
- [贡献指南](CONTRIBUTING.md)：开发环境、验证命令与设计原则。
- [AGENTS.md](AGENTS.md)：agent 的仓库工作指引。
- [项目审阅与修复 · 2026-11-04](docs/review-2026-11-04.md)：历史发现、修复映射、测试结果与未验证范围。

## 快速开始

要求 Node.js `>=18`（manifest 声明范围），无须 `npm install`。以下操作在仓库根执行。

### 1. 准备口令文件

两台主机分别保存**相同的强随机口令**，仅首次创建，不要覆盖正在使用的凭据。例如先生成一次口令，安全地复制到另一端：

```bash
# 已有文件时保留原值；新文件使用仅当前用户可读写的权限
if [ ! -e "$HOME/.simple-tunnel.password" ]; then
  (umask 077; node -e 'console.log(require("node:crypto").randomBytes(24).toString("base64url"))' > "$HOME/.simple-tunnel.password")
fi
chmod 600 "$HOME/.simple-tunnel.password"
```

不要在两端独立生成不同口令。文件末尾的一个换行会被忽略；不要提交口令文件或 `tunnel.env`。

### 2. 启动服务器和客户端

服务器主机：

```bash
node server.js --password-file "$HOME/.simple-tunnel.password"
# 默认监听 0.0.0.0:57723；同机测试可加 --host 127.0.0.1
```

客户端主机（将示例服务器地址替换为真实可达地址）：

```bash
node client.js --server 1.2.3.4:57723 --password-file "$HOME/.simple-tunnel.password"
# 默认本地代理监听 127.0.0.1:57724
```

两端日志中的口令指纹应相同；这只是配置排障，不代替身份认证。Ctrl+C / SIGTERM 会关闭监听和当前连接后退出。

### 3. 使用本地代理

```bash
# SOCKS5：把目标域名交给服务器解析
curl --socks5-hostname 127.0.0.1:57724 https://example.com
# HTTP CONNECT：与 SOCKS5 共用本地端口
curl -x http://127.0.0.1:57724 https://example.com
```

代理环境变量、Git、SSH 和系统设置见[应用代理设置](docs/operations.md#应用代理设置)。

### 可选：一键后台启停

需要 Bash 及 `seq`、`tail` 等工具。先按 [tunnel.env.example](tunnel.env.example) 配置仓库的 `tunnel.env` 或状态目录中的 `env`，保留现有配置；同机测试建议在文件内设 `TUNNEL_SERVER_HOST=127.0.0.1`。

```bash
bin/tunnel up             # 同机后台启动 server 和 client
bin/tunnel status
bin/tunnel logs           # Ctrl+C 只退出日志跟踪
bin/tunnel down
```

分机运行使用 `bin/tunnel start server` / `start client`。脚本通过 `daemon.js` 监督进程；默认 PID 和日志位于 `~/.simple-tunnel/`。配置会被 shell 执行，且后加载文件可覆盖已 export 的环境变量，务必查看[实际加载顺序](docs/operations.md#配置加载顺序)。

## 支持范围与已知限制

| 能力 | 当前行为 |
| --- | --- |
| SOCKS5 | 无本地认证，仅 TCP CONNECT；支持 IPv4、IPv6、域名 |
| HTTP CONNECT | 支持 authority，默认目标端口 443，成功后透传 |
| 普通 HTTP 代理 | 支持 `http://` 绝对地址、IPv6 字面量、跨目标 keep-alive 与 pipeline；安全方法组可并行，有副作用的方法保持处理顺序；默认端口 80 |
| DNS | 域名目标由服务器系统解析器处理；正 / 负缓存默认 60 / 5 秒 |
| 并发 | 每角色接入连接默认上限 1024，可配置；`0` 不设此上限 |
| 不支持 | SOCKS4、BIND、UDP ASSOCIATE、UDP / QUIC / HTTP3、多用户身份、出口 ACL、流量统计 |
| 兼容性 | 线上协议 `0x03`，认证结束记录与旧版本不兼容，两端必须同步升级；见[升级说明](docs/operations.md#升级与兼容性) |

**使用前注意：**

- 本地 SOCKS5 和 HTTP 都无认证，保持回环监听；服务器共享口令持有者能使用其可达的出口与内网资源。
- 隧道只加密 client 到 server 的链路，不替代 HTTPS，也不伪装成 TLS。
- 协议 `0x03` 通过认证结束记录和干净 TCP EOF 检测流截断，仍不能证明目标应用已持久化或完成处理；应用级确认不可由隧道替代。
- HTTP 请求头由 Node.js 内置解析器按 `maxHeaderSize=16 KiB` 限制，正文不计入此限制。没有待处理请求时，解析错误 / 超限回 `400`；已有请求或响应未完成时重置连接，避免错误报文混入前序响应。客户端 `--connect-timeout` 是拨号、隧道握手与目标应答的共同期限；建立成功后不限制空闲时间。
- 仓库未提供独立密码学审计、长期稳定性或跨平台验证结论，本次也未开展这些验证；完整信任模型见[安全边界](docs/security.md)。

## 测试与开发

```bash
npm test
# node --test test/tunnel.test.js test/e2e.test.js test/client-tunnel.test.js test/http-proxy.test.js test/http-failure.test.js test/server-cancel.test.js
```

现有测试覆盖握手、地址编码、大流量、背压恢复与取消、认证半关闭、截断向应用传播、代理功能、跨目标 HTTP 路由与处理顺序、头部边界、IPv6、建链期限和交接。历史问题及后续修复见[审阅记录](docs/review-2026-11-04.md#7f48e55-复核及后续修复)，开发检查见[贡献指南](CONTRIBUTING.md)。
