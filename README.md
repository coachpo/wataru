# simple-tunnel

TLS 1.3 TCP 隧道：**服务器作为出口，客户端在本机提供 SOCKS5 / HTTP 代理**。服务器证书验证与独立客户端凭据分开；密码协议交给 Node.js / OpenSSL，应用只保留薄 DATA/END 分帧。仅使用 Node.js 内置模块，无第三方依赖。

```text
应用 ── SOCKS5 / HTTP ──> client.js (127.0.0.1:57724)
                            │ TLS 1.3 + simple-tunnel/5
                         server.js (:57723) ── TCP ──> 目标
```

SOCKS5 / CONNECT 每条代理连接对应一条独立 TLS 隧道；普通 HTTP 每次请求独立建隧道，同一代理连接可访问不同目标。应用提交域名时由服务器解析；若应用先在本机解析成 IP，隧道不能消除已经发生的 DNS 查询。

**4.0.0 使用不兼容的 `simple-tunnel/5`，两端必须一起升级，不回退 `/4` 或旧口令协议。** 从 3.0.0 升级可沿用有效证书和独立客户端凭据；新部署或从旧口令协议迁移时需准备它们。升级步骤见[兼容性说明](docs/operations.md#升级与兼容性)。

## 文档导航

完整索引与权威范围见 **[文档集合](docs/README.md)**。

- [运行与配置](docs/operations.md)：证书、凭据、参数、启停、日志和升级。
- [架构与协议](docs/architecture.md)：TLS、AUTH、DATA/END、数据流与实现不变量。
- [安全边界](docs/security.md)：信任、身份、DNS、日志和完整性限制。
- [贡献指南](CONTRIBUTING.md)：环境、测试和设计原则。
- [AGENTS.md](AGENTS.md)：agent 的仓库指引。
- [审阅与迁移记录](docs/review-2026-11-04.md)：历史发现、修复和验证范围。

## 快速开始

使用 **Node.js 24.22.1+（24 LTS）或 26.12.1+（26 LTS）**；CLI 会拒绝范围外的运行时。无须 `npm install`，以下命令从仓库根执行。

### 1. 准备服务器证书

为服务器准备 PEM 证书链及匹配私钥，证书 SAN 必须包含客户端预期的 DNS 名或 IP。可使用公网可信 CA 或自行管理的私有 CA；本项目不自动申请、签发或续期真实证书。

- 私有 CA 部署：只向客户端分发 **CA 公钥证书**，通过 `--ca-file` 信任。
- **不要向客户端分发服务器私钥。** 私钥留在服务器，建议权限 `600`。
- 仓库 `test/fixtures/tls-*.pem` 包含公开测试 CA / 私钥，**绝不能用于真实部署**。

详细身份配置见[服务器证书与客户端信任](docs/operations.md#服务器证书与客户端信任)。

### 2. 生成独立客户端凭据

只生成一次，安全复制到两端；已有文件时不覆盖：

```bash
mkdir -p "$HOME/.simple-tunnel"
if [ ! -e "$HOME/.simple-tunnel/client.token" ]; then
  (umask 077; node -e 'console.log(require("node:crypto").randomBytes(32).toString("base64url"))' > "$HOME/.simple-tunnel/client.token")
fi
chmod 600 "$HOME/.simple-tunnel/client.token"
```

凭据是 **32 个随机字节的规范 base64url 编码，共 43 字符**。格式检查不能证明随机熵；不要自行编写口令或从证书私钥派生凭据。两端需保存相同值，文件末尾的一个 LF / CRLF 会被忽略。

### 3. 启动两个角色

服务器主机（替换证书路径）：

```bash
node server.js --token-file "$HOME/.simple-tunnel/client.token" \
  --cert-file /path/to/server-chain.pem --key-file /path/to/server-key.pem
# 默认 0.0.0.0:57723；同机测试可加 --host 127.0.0.1
```

客户端主机（替换真实服务器名；公网可信证书可省略 `--ca-file`）：

```bash
node client.js --server proxy.example.com:57723 \
  --token-file "$HOME/.simple-tunnel/client.token" --ca-file /path/to/private-ca.pem
# 默认本地代理 127.0.0.1:57724
```

连接 IP、但证书使用 DNS 身份时，加 `--server-name proxy.example.com`。证书、主机名或 ALPN 校验失败会终止，不会发送客户端凭据或回退旧协议。

### 4. 使用本地代理

```bash
curl --socks5-hostname 127.0.0.1:57724 https://example.com
curl -x http://127.0.0.1:57724 https://example.com
```

环境变量、Git、SSH 和系统代理见[应用代理设置](docs/operations.md#应用代理设置)。Ctrl+C / SIGTERM 会关闭监听及当前连接，不保证在途业务完成。

### 可选：后台启停

按 [tunnel.env.example](tunnel.env.example) 配置凭据、证书与信任；不要覆盖已有 `tunnel.env`。同机测试可在配置文件中设 `TUNNEL_SERVER_HOST=127.0.0.1`。

```bash
bin/tunnel up
bin/tunnel status
bin/tunnel logs       # Ctrl+C 只退出日志跟踪
bin/tunnel down
```

分机使用 `bin/tunnel start server` / `start client`。Bash 配置会被执行，后加载文件可覆盖已 export 的值，见[加载顺序](docs/operations.md#配置加载顺序)。

## 支持范围与限制

| 能力 | 当前行为 |
| --- | --- |
| SOCKS5 | 本地无认证，仅 TCP CONNECT；IPv4、IPv6、域名 |
| HTTP CONNECT | 默认目标端口 443，成功后透传 |
| 普通 HTTP | `http://` 绝对地址、IPv6、跨目标 keep-alive / pipeline；安全方法组并行，有副作用的方法保持处理顺序 |
| 传输 | TLS 1.3 / 标准 ChaCha20-Poly1305 套件，精确 ALPN `simple-tunnel/5`，服务器证书 + 独立客户端凭据 |
| DNS / 并发 | 服务器正 / 负缓存默认 60 / 5 秒；每角色接入上限默认 1024，`0` 不设此上限 |
| 不支持 | 旧密码协议自动回退、SOCKS4、BIND、UDP / QUIC / HTTP3、多用户身份、出口 ACL、流量统计 |

本地代理仍应保持回环监听；客户端凭据持有者可使用服务器可达的出口。TLS 只保护 client→server 链路，不替代应用的 HTTPS。应用 END 只结束单向应用流，双向 END 完成前保留 TLS 以识别后续取消；它不代表远端业务已持久化。完整边界见[安全说明](docs/security.md)。

## 测试与开发

```bash
npm test
```

证书、认证、地址编码、大流量、半关闭、背压、取消和 HTTP 调度回归由内置测试运行器执行。具体命令及覆盖边界见[贡献指南](CONTRIBUTING.md)，实际执行结果由[审阅记录](docs/review-2026-11-04.md)保存，不把历史测试数量当作当前结果。
