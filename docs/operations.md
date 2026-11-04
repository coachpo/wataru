# 运行与配置

命令从仓库根执行。使用 Node.js **24.22.1+（24 LTS）或 26.12.1+（26 LTS）**，范围外 CLI 启动会失败。无第三方依赖，无须 `npm install`；快捷入口另需 Bash、`seq`、`tail` 等工具。实际验证记录见[审阅记录](review-2026-11-04.md)。

## 身份与客户端凭据

### 服务器证书与客户端信任

服务器必须提供 PEM 证书链和匹配私钥。证书 SAN 应包含客户端预期的 DNS 名，或其直接使用的 IP SAN；证书不能过期，私钥建议权限 `600`。当前 CLI 不提供加密私钥的口令选项，需提供可直接读取的 PEM 私钥。

- **公网 CA：**按 CA 的签发 / 续期流程取得真实主机证书，客户端可使用 Node.js 默认 CA 信任。
- **私有 CA：**由你管理的 CA 签发服务器证书；把 CA **公钥证书**交给客户端，用 `--ca-file` 信任。自定义 CA 文件可以是 PEM 证书集合。
- **绝不向客户端分发服务器私钥。** 项目不会自动申请、签发、部署或续期真实证书。
- 仓库 `test/fixtures/tls-*.pem` 是公开测试材料，包含测试私钥及故意过期的证书，**不可用于生产**。

`--server-name proxy.example.com` 表示预期的隧道服务器 DNS 身份，同时用于 SNI 与标准 hostname 检查；它不是目标站点名。连接 IP、证书为 DNS 身份时显式指定该值；直接用 IP 身份则在 `--server` 使用该 IP，并配置对应 IP SAN。没有跳过证书验证的参数。

### 客户端凭据

独立凭据必须由 32 个安全随机字节编码成规范 base64url 文本（43 字符）。只生成一次，再安全复制到两端：

```bash
mkdir -p "$HOME/.simple-tunnel"
if [ ! -e "$HOME/.simple-tunnel/client.token" ]; then
  (umask 077; node -e 'console.log(require("node:crypto").randomBytes(32).toString("base64url"))' > "$HOME/.simple-tunnel/client.token")
fi
chmod 600 "$HOME/.simple-tunnel/client.token"
```

不要覆盖正在使用的凭据，不要分别生成不同值，也不要从服务器私钥派生 token。编码校验只能确认格式，不能证明随机熵。核心支持 `--token-file`、`TUNNEL_TOKEN_FILE` 或 `TUNNEL_TOKEN`，没有内联 `--token` 或旧 `--password` 参数；优先使用文件，避免环境变量成为额外暴露面。

## 直接运行两个角色

服务器：

```bash
node server.js --token-file /path/to/client.token \
  --cert-file /path/to/server-chain.pem --key-file /path/to/server-key.pem
# 默认 0.0.0.0:57723；同机自测可加 --host 127.0.0.1
```

客户端（将服务器名替换为真实可达身份；公网可信证书可省略 CA 文件）：

```bash
node client.js --server proxy.example.com:57723 --token-file /path/to/client.token \
  --ca-file /path/to/private-ca.pem
# 默认本地 SOCKS5 / HTTP 127.0.0.1:57724
```

若 TCP 地址是 IP、证书身份为 DNS，追加 `--server-name proxy.example.com`。只有证书、TLS 版本与 ALPN 验证成功后才发送 token；AUTH 成功且 OPEN 目标完整解析后服务器才拨号。

建议复制整个仓库。手动最小部署的共同文件为 `protocol.js`、`config.js`、`tls-transport.js`、`tunnel.js`、`framed-socket.js`、`util.js`；服务器另需 `server.js`，客户端另需 `client.js`、`client-tunnel.js`、`http-proxy.js`。监督和快捷入口另需 `daemon.js`、`bin/tunnel`。

直接 Node 入口不读取 shell 配置 `tunnel.env`；但会读取下表的环境变量，包括 `TUNNEL_TOKEN_FILE`。

### 应用代理设置

```bash
curl --socks5-hostname 127.0.0.1:57724 https://example.com
curl -x http://127.0.0.1:57724 https://example.com
export https_proxy=socks5h://127.0.0.1:57724 http_proxy=http://127.0.0.1:57724
git -c http.proxy=socks5h://127.0.0.1:57724 clone https://github.com/user/repo.git
# 需要本机 nc 支持 -X / -x
ssh -o ProxyCommand='nc -X 5 -x 127.0.0.1:57724 %h %p' user@host
```

环境变量采纳取决于应用。macOS 可在“系统设置 → 网络 → 当前服务 → 详细信息 → 代理”设 SOCKS 为 `127.0.0.1:57724`，但设置本身不保证应用提交域名；`socks5h` / `--socks5-hostname` 才明确要求远端目标解析。

普通 HTTP 支持 IPv6 绝对地址、跨目标 keep-alive / pipeline。安全方法组可并行，有副作用的方法等待前序正文与响应完成。提前 `413` 等响应后排空当前请求体再复用；CONNECT 回复也等待前序 HTTP 完成，并保留建链期间早到的字节。

请求头遵循 Node.js `maxHeaderSize=16 KiB` 计数，正文不计。无 pending 请求时，超限 / 解析错误回 `400`；已有报文未完成则重置连接，防止错误文本混入正文。CONNECT 的 IPv6 文本仅接受十六进制分组 / `::`；如 `::ffff:192.0.2.1` 可改为 `::ffff:c000:201`。

## 核心 CLI 配置

普通选项按 **CLI > 环境变量 > 默认值**，支持 `--flag value` 和 `--flag=value`。凭据来源为 **`--token-file` > `TUNNEL_TOKEN_FILE` > `TUNNEL_TOKEN`**。文件只移除一个末尾 LF / CRLF，不去掉其他空白；空值和非规范编码报错，错误不回显 token。

| 参数 | 环境变量 | server 默认 | client 默认 | 说明 |
| --- | --- | --- | --- | --- |
| `-p, --port` | `TUNNEL_PORT` | `57723` | `57724` | 监听端口，`0` 由系统分配 |
| `-h, --host` | `TUNNEL_HOST` | `0.0.0.0` | `127.0.0.1` | 监听地址 |
| `--token-file` | `TUNNEL_TOKEN_FILE` / `TUNNEL_TOKEN` | 必填其一 | 必填其一 | 32 字节随机凭据的 base64url 文本 |
| `--connect-timeout` | `TUNNEL_CONNECT_TIMEOUT_MS` | `15000` | `15000` | 正整数毫秒，作用范围见下文 |
| `--max-connections` | `TUNNEL_MAX_CONNECTIONS` | `1024` | `1024` | 接入上限，`0` 不设此上限 |
| `--help` | 无 | — | — | 输出帮助退出 |

| 角色 | 参数 | 环境变量 | 要求 / 默认 |
| --- | --- | --- | --- |
| server | `--cert-file` | `TUNNEL_TLS_CERT_FILE` | 必填，PEM 证书链 |
| server | `--key-file` | `TUNNEL_TLS_KEY_FILE` | 必填，匹配 PEM 私钥 |
| server | `--dns-ttl` | `TUNNEL_DNS_TTL` | 正缓存秒数 `60`；`0` 完全禁用正 / 负缓存 |
| client | `-s, --server` | `TUNNEL_SERVER` | 必填，`host[:port]` / `[v6][:port]`，默认端口 `57723` |
| client | `--ca-file` | `TUNNEL_TLS_CA_FILE` | 可选；省略使用 Node.js 默认 CA 信任 |
| client | `--server-name` | `TUNNEL_TLS_SERVER_NAME` | 可选 DNS 身份，默认服务器主机；IP 用 IP SAN 检查 |

**期限与取消：**client 的共同期限从 `openTunnel()` 开始，覆盖 TCP、TLS、AUTH 和 RESULT 等待；超时回 SOCKS5 `0x06` / HTTP `504`，清理在途连接。本地完整关闭取消，合法单向结束不取消；交接前检查失败状态，成功后清除期限。它不覆盖本地解析、HTTP 调度屏障、后续正文、目标应用自身 TLS 或业务处理。server 的同名参数仅控制目标 TCP 拨号；隧道关闭也取消 pending / 迟到上游。

`simple-tunnel/5` 的 END 只结束单向应用流，TLS 要等双向 END 完成才关闭；因此半关闭后再取消，仍会释放服务器的待拨号 / 已连接上游。不保证已经收到 TCP FIN 的目标应用立即观察到完整关闭，保证的是本项目持有的连接被回收。完整状态规则见[分帧协议](architecture.md#tls-内的薄应用分帧)。

server TLS 握手默认 30 秒限时；TLS 就绪后 AUTH / OPEN 阶段另有 30 秒 socket 空闲控制，成功建链后取消。数值选项应使用完整十进制整数，不依赖当前 `parseInt` 宽松接受后缀的行为。

## 快捷入口 bin/tunnel

按 [tunnel.env.example](../tunnel.env.example) 设置证书、凭据及信任，保留已有文件。同机测试可配置 `TUNNEL_SERVER_HOST=127.0.0.1`，客户端证书身份仍须匹配。

```bash
bin/tunnel up                  # 顺序启动 server、client；适合同机
bin/tunnel status              # 或 status server / status client
bin/tunnel logs                # 或 logs server / logs client
bin/tunnel down                # 先 client，再 server
bin/tunnel start server        # 分机服务器
bin/tunnel start client        # 分机客户端，配置远端 TUNNEL_SERVER
bin/tunnel stop client
bin/tunnel restart client
bin/tunnel fg client           # 前台，不经 daemon
```

无参数等同 `status`；`logs` 的 Ctrl+C 只退出跟踪。npm 有 `up / down / status / logs` 别名；`npm run server / client` 直接运行角色，不加载 shell 配置。

### 配置加载顺序

脚本先用调用方环境确定 `STATE_DIR=${TUNNEL_STATE_DIR:-$HOME/.simple-tunnel}` 和 `ENV_FILE=${TUNNEL_ENV:-<仓库>/tunnel.env}`，再依次 source：

1. `$STATE_DIR/env`（存在时）；
2. `$ENV_FILE`（存在时）。

后加载文件的直接赋值覆盖先前值，**也会覆盖已 export 的调用方环境**。配置可自行用条件赋值保留环境。source 可执行任意 shell，且 `set -a` 导出赋值，只能加载可信文件。

因此 `TUNNEL_SERVER_PORT=60000 bin/tunnel up` 未必覆盖文件内值。测试要隔离 `TUNNEL_STATE_DIR` 和 `TUNNEL_ENV`，不要覆盖真实配置。

### 快捷脚本变量

| 变量 | 默认 / 作用 |
| --- | --- |
| `TUNNEL_TOKEN_FILE` / `TUNNEL_TOKEN` | 必填其一；文件转为 `--token-file`，优先于环境 token |
| `TUNNEL_TLS_CERT_FILE` / `TUNNEL_TLS_KEY_FILE` | server 必需，转为证书 / 私钥参数 |
| `TUNNEL_TLS_CA_FILE` / `TUNNEL_TLS_SERVER_NAME` | client 可选，转为 CA / DNS 身份参数 |
| `TUNNEL_SERVER` | 默认 `127.0.0.1:<server端口>` |
| `TUNNEL_SERVER_PORT` | 先取 `TUNNEL_PORT`，再回退 `57723` |
| `TUNNEL_SERVER_HOST` | `0.0.0.0` |
| `TUNNEL_LOCAL_PORT` / `TUNNEL_LOCAL_HOST` | `57724` / `127.0.0.1`，不取核心角色端口 / 地址作为回退 |
| `TUNNEL_STATE_DIR` | `~/.simple-tunnel`，PID / 日志及可选 env |
| `TUNNEL_ENV` | `<仓库>/tunnel.env`，第二个配置文件 |
| `TUNNEL_DNS_TTL`、`TUNNEL_CONNECT_TIMEOUT_MS`、`TUNNEL_MAX_CONNECTIONS` | 转为对应角色选项，未设用核心默认 |

脚本传入角色专属 host / port，核心 `TUNNEL_HOST` 不会覆盖它们。旧 `TUNNEL_PASSWORD*` 不再作为凭据读取，也不会触发旧协议；只有旧配置会启动失败。

## 状态与日志

- 文件为 `<state>/server.pid`、`client.pid`、`server.log`、`client.log`；PID 是 daemon。日志跟踪为 `tail -n 40 -f`。
- 启动检查 token 变量与端口，先最多 40 轮等 PID（100ms 间隔），再最多 30 轮探测监听（失败后 100ms，另计每次最多 500ms 的 TCP 探测与进程耗时）。不是总共 3 秒；失败打印日志末尾并停该角色。client 失败不会回滚已启动的 server。
- `status` 只检查 PID 和 TCP 连接，不验证 TLS 身份、AUTH、目标或完整代理请求；端口未监听但 daemon 存活时也可能返回成功。TLS 端口探测不是端到端健康证明。
- `stop` 发 SIGTERM，最多约 6 秒再 SIGKILL，删除 PID；PID 不是原子锁或身份验证，不盲删正在使用的文件。
- daemon 不再回显子进程 argv，角色不打印口令指纹；日志仍含来源 / 目标及错误路径。没有内建轮转和保留期，见[安全边界](security.md#本地代理dns-与日志)。

### daemon 单独使用

```bash
node daemon.js -- --token-file /path/to/client.token --cert-file /path/to/server-chain.pem --key-file /path/to/server-key.pem
node daemon.js --entry client.js -- --server proxy.example.com:57723 --token-file /path/to/client.token --ca-file /path/to/private-ca.pem
node daemon.js --detach --log /path/to/server.log --pid-file /path/to/server.pid -- --token-file /path/to/client.token --cert-file /path/to/server-chain.pem --key-file /path/to/server-key.pem
# 确认 PID 属于目标守护进程后
kill "$(cat /path/to/server.pid)"
```

daemon 不加载 `tunnel.env`；`--` 后原样交角色，之前为监管选项：`--entry` 默认同目录 server，`--restart-delay` 默认 1000ms，`--max-delay` 默认 30000ms 且不得小于基值，`--detach` 后台，`--log` 默认 `/tmp/simple-tunnel.log`，`--pid-file` 默认 `/tmp/simple-tunnel-daemon.pid`。

子进程任何退出均重启，包括 0。存活不足 10 秒的退避从 **2→4→8→16→30 秒**开始；存活至少 10 秒后回 1 秒。停止应向 daemon 发 SIGINT / SIGTERM：转发后不再重启，5 秒未退则 SIGKILL，再等最多约 1 秒退出。直接角色停止会立即断开连接，不保证完成在途业务。

### macOS launchd 示例

可让 launchd 直接监督角色，不叠加 daemon。模板放 `~/Library/LaunchAgents/com.example.simple-tunnel.plist`，先替换支持版本的 Node、仓库、凭据、证书与私钥绝对路径：

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>com.example.simple-tunnel</string>
  <key>ProgramArguments</key>
  <array>
    <string>/path/to/supported-node/bin/node</string>
    <string>/path/to/socks/server.js</string>
    <string>--token-file</string><string>/path/to/client.token</string>
    <string>--cert-file</string><string>/path/to/server-chain.pem</string>
    <string>--key-file</string><string>/path/to/server-key.pem</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>/tmp/simple-tunnel.log</string>
  <key>StandardErrorPath</key><string>/tmp/simple-tunnel.err</string>
</dict>
</plist>
```

```bash
launchctl load -w ~/Library/LaunchAgents/com.example.simple-tunnel.plist
```

这是部署模板，本次未安装或验证 launchd；需核对目标 macOS 的命令和路径，没有自动证书续期或日志轮转。

## 运行机制与排障

保留 TCP keepalive 首探 30 秒、接入上限默认 1024（0 不设）、drop / 握手错误 10 秒聚合、DNS 正 / 负缓存 60 / 5 秒、启动错误非 0 退出及运行监听错误日志、进程级兜底和日志管道容忍。正常源 close 不能取消对端待写 END，异常取消与 HTTP 中途失败仍要传播错误。

排障顺序：

1. 先核对实际 Node 版本及加载的两个配置文件，不仅看 shell export。
2. 检查证书 / 私钥匹配、有效期、链与权限，以及 client 预期 DNS / IP SAN。不要用关闭验证“解决”证书错误。
3. 核对双方 token 来源，不能沿用旧人工口令；日志不会显示值或可离线筛选的指纹。
4. 区分 `400`（可按序返回的输入错误）、`502`（TLS / AUTH / 目标失败）、`504`（共同期限）。已有响应未完成时可能直接重置，而非再返回状态行。
5. 完整连通性要实际代理请求；仅监听不证明证书、凭据或出口可用。对外检查由操作者按环境执行。

功能测试不证明数周稳定性、内存硬上界或完整跨平台兼容。

## 升级与兼容性

当前 package `4.0.0` 使用 TLS 1.3 / `simple-tunnel/5`（AUTH `0x05`）。**`simple-tunnel/4` 及旧 `0x01–0x03` 自定义密码协议均不互通，也不会自动回退。** `/5` 保留 DATA/END 格式，但 END 不再立即触发 TLS FIN，必须显式区分新旧半关闭语义。

**从 3.0.0 / `/4` 升级：**可继续使用有效的服务器证书、CA 信任、预期服务器名和独立客户端凭据，无须因为此次升级重新生成秘密。成对更新角色与全部共同模块并重启，不能只升级一端；CLI、端口及本地 SOCKS5 / HTTP 用法不变。可在独立端口成对验证后切换业务。

新部署或从旧口令协议迁移：

1. 先升级到受支持的已修补 24 / 26 LTS。
2. 为真实服务器准备匹配身份的证书链及私钥；私有 CA 只把公钥证书交客户端。
3. 生成新的独立 32 字节随机客户端凭据，安全配置两端；移除旧 password 参数，人工合并现有 env，不覆盖真实秘密。
4. 同时更新角色及全部共同模块，并重启两端。可显式用不同端口分阶段验证，但 TLS 验证失败时不得偷偷改连旧协议。
5. 确认错误证书 / token 失败、正确配置可代理、半关闭和取消符合需要，再切换业务。应用仍指向本地 `57724`，不是远端 TLS 入口。

| 历史版本 | 历史差异 / 当前处理 |
| --- | --- |
| 1.x（原文档描述，未重新验证发布包） | 服务端本地代理、57789、SOCKS_*，无独立 client |
| 2.x / 应用版本 0x01–0x03 | client 本地代理、server 加密出口、TUNNEL_* 与旧口令；现已退役 |
| 3.0.0 / simple-tunnel/4 | 引入 TLS 服务器证书 + 独立客户端凭据；END 后立即 TLS 半关闭，现不再支持 |
| 4.0.0 / simple-tunnel/5 | END 为逻辑半关闭，双向 END 完成后才关闭 TLS，保留 END 后取消；当前唯一模式 |

本项目没有自动部署、真实证书签发 / 续期或生产验收。升级步骤不代表本次已经完成这些外部操作。
