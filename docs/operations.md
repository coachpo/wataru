# 运行与配置

所有命令从仓库根目录执行。Node.js 声明要求为 `>=18`；快捷入口另需 Bash、`seq`、`tail` 等系统工具。没有第三方依赖，无须先 `npm install`。当前版本验证范围见[审阅记录](review-2026-11-04.md#验证记录)。

## 直接运行两个角色

两端需要相同的口令，各自保存到权限 `600` 的文件；不要用下面的示例路径覆盖已有凭据。

```bash
# 服务器主机
node server.js --password-file /path/to/password
# 默认监听 0.0.0.0:57723；同机自测可加 --host 127.0.0.1

# 客户端主机
node client.js --server 1.2.3.4:57723 --password-file /path/to/password
# 默认本地代理 127.0.0.1:57724，SOCKS5 与 HTTP 共用
```

手动部署服务器至少需要 `server.js`、`tunnel.js`、`util.js`，客户端至少需要 `client.js`、`client-tunnel.js`、`http-proxy.js`、`tunnel.js`、`util.js`；也可复制整个仓库。单独运行入口脚本不会读取 `tunnel.env` 或 `TUNNEL_PASSWORD_FILE`，文件口令必须显式传 `--password-file`。当前协议为 `0x03`，两端须同步更新，见[升级说明](#升级与兼容性)。

### 应用代理设置

```bash
# 域名交给服务器解析；普通 --socks5 可能由应用先在本地解析
curl --socks5-hostname 127.0.0.1:57724 https://example.com
# HTTPS 使用 HTTP CONNECT
curl -x http://127.0.0.1:57724 https://example.com
export https_proxy=socks5h://127.0.0.1:57724 http_proxy=http://127.0.0.1:57724
git -c http.proxy=socks5h://127.0.0.1:57724 clone https://github.com/user/repo.git
# 需要本机 nc 支持 -X / -x 选项
ssh -o ProxyCommand='nc -X 5 -x 127.0.0.1:57724 %h %p' user@host
```

环境变量是否被采纳取决于具体应用。macOS 可在“系统设置 → 网络 → 当前服务 → 详细信息 → 代理”设置 SOCKS 代理为 `127.0.0.1:57724`；系统设置本身不保证应用提交域名，远端 DNS 仍取决于应用行为。

普通 HTTP 绝对地址转发支持同一代理连接跨目标 keep-alive / pipeline，每个请求独立建隧道；支持 IPv6 字面量 URL。安全方法组可并行，有副作用的方法等待前序请求体和响应完成，后继再继续；CONNECT 的状态行也等待前序 HTTP 完成。源站提前返回 `413` 等响应时，代理会排空当前上传的剩余正文后再复用连接，不会把剩余正文当成下一请求。

请求头由 Node.js 内置解析器按 `maxHeaderSize=16 KiB` 限制，正文不计入；这是 Node.js 的头部计数语义，而非线上整个报文的字节上限。没有待处理请求时，超限或解析错误回 `400`；已有请求或响应未完成时会重置连接，避免错误报文混入前序响应。CONNECT 的 IPv6 文本仍须使用纯十六进制分组；当前编码器不接受 `::ffff:192.0.2.1` 这类内嵌点分 IPv4 尾部，可改写为 `::ffff:c000:201`。

## 核心 CLI 配置

`server.js` 和 `client.js` 的普通选项按 **CLI > 环境变量 > 默认值** 取值，支持 `--flag value` 与 `--flag=value`。口令另按 `--password` > `--password-file` > `TUNNEL_PASSWORD` 取值；口令文件只移除一个末尾 LF / CRLF，不会去掉其他空白。空口令报错。

| 参数 | 环境变量 | server 默认 | client 默认 | 说明 |
| --- | --- | --- | --- | --- |
| `-p, --port` | `TUNNEL_PORT` | `57723` | `57724` | 当前角色的监听端口；`0` 由系统分配 |
| `-h, --host` | `TUNNEL_HOST` | `0.0.0.0` | `127.0.0.1` | 当前角色的监听地址 |
| `--password` | `TUNNEL_PASSWORD` | 必填 | 必填 | 预共享口令；避免通过命令行暴露 |
| `--password-file` | 无 | 无 | 无 | 文件路径，优先于环境中的口令 |
| `--connect-timeout` | `TUNNEL_CONNECT_TIMEOUT_MS` | `15000` | `15000` | 毫秒，正整数；server 约束目标 TCP 拨号，client 为拨号、隧道握手与目标状态的共同期限 |
| `--max-connections` | `TUNNEL_MAX_CONNECTIONS` | `1024` | `1024` | 接入连接上限，`0` 表示不设此上限 |
| `--help` | 无 | — | — | 输出帮助并退出 |

角色专属参数：

| 角色 | 参数 | 环境变量 | 默认 / 格式 |
| --- | --- | --- | --- |
| server | `--dns-ttl` | `TUNNEL_DNS_TTL` | 正向 DNS 缓存秒数 `60`，`0` 完全禁用缓存（包括负缓存） |
| client | `-s, --server` | `TUNNEL_SERVER` | 必填；`host`、`host:port`、`[v6]`、`[v6]:port`，省略端口为 `57723` |

**期限与取消：**客户端共同期限从 `openTunnel()` 开始，超时返回 SOCKS5 `0x06` / HTTP `504`，并清理在途连接。本地 socket 完整关闭也会取消建链；合法 TCP 写侧半关闭不视为取消。成功建链后清除该期限，允许空闲；交接前仍会检查隧道是否已失败。它不覆盖本地 SOCKS5 / HTTP 请求解析、HTTP 顺序屏障等待、后续正文、应用 TLS 或业务处理；监听侧另有初始 30 秒 socket 空闲超时。服务器的同名参数仍仅约束连接目标的 TCP 拨号；隧道完整关闭时也会取消目标拨号，并清理与取消竞态的迟到连接。

数值配置应使用完整十进制整数，不依赖当前 `parseInt` 对后缀文本的宽松接受行为。参数依据为 [server.js](../server.js)、[client.js](../client.js) 和 [util.js](../util.js) 的 `loadCommonConfig()`。

## 快捷入口 bin/tunnel

首次配置可参考 [tunnel.env.example](../tunnel.env.example)。复制前确认没有需要保留的同名本地文件，填写口令文件路径；同机自测建议在文件内设置 `TUNNEL_SERVER_HOST=127.0.0.1`。

```bash
bin/tunnel up                  # 顺序启动 server、client；适合同机自测
bin/tunnel status              # 或 status server / status client
bin/tunnel logs                # 或 logs server / logs client；Ctrl+C 只退出跟踪
bin/tunnel down                # 先停 client，再停 server
bin/tunnel start server        # 远端服务器只启动 server
bin/tunnel start client        # 本地只启动 client，需配置远端 TUNNEL_SERVER
bin/tunnel stop client
bin/tunnel restart client
bin/tunnel fg client           # 直接前台运行，不经 daemon
```

无参数等同于 `status`。npm 提供 `npm run up`、`down`、`status`、`logs` 别名；`npm run server` / `client` 直接运行角色，不加载 shell 配置。

### 配置加载顺序

脚本先根据调用方环境确定 `STATE_DIR=${TUNNEL_STATE_DIR:-$HOME/.simple-tunnel}` 和 `ENV_FILE=${TUNNEL_ENV:-<仓库>/tunnel.env}`，再依次 source：

1. `$STATE_DIR/env`（存在时）；
2. `$ENV_FILE`（存在时）。

后 source 的文件中的直接赋值会覆盖先前值，**也会覆盖调用方已经 export 的值**；配置可以自行用 shell 条件赋值保留环境值。脚本源码中“环境变量优先”的注释与此行为不符，本文以实际循环为准。`set -a` 会将配置赋值导出给子进程；配置文件可执行任意 shell 代码，只能信任自己管理的文件。

这意味着 `TUNNEL_SERVER_PORT=60000 bin/tunnel up` 不一定覆盖配置文件中的端口。需要明确隔离时，使用独立的 `TUNNEL_STATE_DIR` 和 `TUNNEL_ENV`，或直接运行 Node 入口；不要为调试覆盖已有 `tunnel.env`。

### 快捷脚本变量

| 变量 | 默认 | 作用 |
| --- | --- | --- |
| `TUNNEL_PASSWORD` / `TUNNEL_PASSWORD_FILE` | 必填其一 | 文件变量被翻译为 `--password-file`；二者均有值时文件优先 |
| `TUNNEL_SERVER` | `127.0.0.1:<server 端口>` | client 连接的远端 |
| `TUNNEL_SERVER_PORT` | `TUNNEL_PORT`，再回退 `57723` | server 监听端口 |
| `TUNNEL_SERVER_HOST` | `0.0.0.0` | server 监听地址 |
| `TUNNEL_LOCAL_PORT` / `TUNNEL_LOCAL_HOST` | `57724` / `127.0.0.1` | client 本地代理；不会取 `TUNNEL_PORT` / `TUNNEL_HOST` 作为回退 |
| `TUNNEL_STATE_DIR` | `~/.simple-tunnel` | PID、日志和可选 `env` 的目录 |
| `TUNNEL_ENV` | `<仓库>/tunnel.env` | 第二个配置文件的路径 |
| `TUNNEL_DNS_TTL` | 核心默认 `60` | 转为 server 的 `--dns-ttl` |
| `TUNNEL_CONNECT_TIMEOUT_MS` | 核心默认 `15000` | 转为两端 `--connect-timeout` |
| `TUNNEL_MAX_CONNECTIONS` | 核心默认 `1024` | 转为两端 `--max-connections` |

脚本传入角色专属的 `--host` / `--port`，因此核心 `TUNNEL_HOST` 不会覆盖这些地址。`TUNNEL_PASSWORD_FILE` 只由脚本识别，不是核心入口的环境选项。

## 状态与日志

- 脚本使用 `<state>/server.pid`、`client.pid`、`server.log`、`client.log`。PID 是 **daemon**，不是角色子进程；`logs` 为 `tail -n 40 -f`。
- 启动前检查口令变量和监听端口；启动后先最多 40 轮等待 PID 文件（每轮间隔 100ms），再最多 30 轮监听探测（每次失败后间隔 100ms，另计每次最多 500ms 的探测与进程启动耗时）。这不是总共 3 秒的启动期限；失败则显示日志末尾并停止该角色。`up` 中 client 失败不会自动回滚此前已启动的 server。
- `status` 检查 PID 是否存活和端口是否能建立 TCP 连接，不校验对端身份、口令、上游或代理请求。端口未监听但 daemon 存活时仍可能返回成功退出码，不能用作完整健康检查。
- `stop` 给记录的 PID 发 SIGTERM，最多等约 6 秒，再 SIGKILL，并删除 PID 文件。PID 文件是进程存活检查，不是身份验证或原子启动锁；不要盲目删除一个仍在使用的文件并重启。
- 日志没有内建轮转或保留期；需要时由运行环境配置。来源 / 目标地址等日志信息的边界见[安全文档](security.md#日志与持久化)。

### daemon 单独使用

```bash
node daemon.js -- --password-file /path/to/password
node daemon.js --entry client.js -- --server 1.2.3.4:57723 --password-file /path/to/password
node daemon.js --detach --log /path/to/server.log --pid-file /path/to/server.pid -- --password-file /path/to/password
# 确认该 PID 属于要停止的守护进程后再发送信号
kill "$(cat /path/to/server.pid)"
```

daemon 不加载 `tunnel.env`。`--` 后的参数交给子进程，之前属于监督者：

| 参数 | 默认 |
| --- | --- |
| `--entry` | 同目录 `server.js` |
| `--restart-delay` | `1000` 毫秒，长时间存活后的重启延迟基值 |
| `--max-delay` | `30000` 毫秒，不得小于基值 |
| `--detach` | 默认前台；指定后转后台 |
| `--log` | `/tmp/simple-tunnel.log`，后台追加写入 |
| `--pid-file` | `/tmp/simple-tunnel-daemon.pid` |
| `--help` | 输出帮助 |

子进程退出后都会重启，包括退出码为 0；主动停止应向 daemon 发 SIGINT / SIGTERM。子进程存活不足 10 秒时，计数先加一，因此默认快速失败退避从 **2s → 4s → 8s → 16s → 30s** 开始，而不是 1s。存活至少 10 秒后，下次延迟回到 1s。

停止信号转发给子进程并禁止重启；5 秒未退则 SIGKILL，再等最多约 1 秒退出。单独运行 server / client 收到 SIGINT / SIGTERM 会停监听、销毁当前连接并立即退出，不保证在途请求完成。

### macOS launchd 示例

也可直接让 launchd 监督角色，不必叠加 daemon。将下列模板保存为 `~/Library/LaunchAgents/com.example.simple-tunnel.plist`，先替换 Node、仓库和口令文件的绝对路径：

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>com.example.simple-tunnel</string>
  <key>ProgramArguments</key>
  <array>
    <string>/opt/homebrew/bin/node</string>
    <string>/path/to/socks/server.js</string>
    <string>--password-file</string>
    <string>/Users/your-user/.simple-tunnel.password</string>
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

这是保留的部署模板，本次未安装或验证 launchd 任务；使用时应核对目标 macOS 的命令和路径。此方式没有 shell 配置加载，也没有内建日志轮转。

## 运行机制与排障

| 已实现机制 | 行为 / 排障意义 |
| --- | --- |
| TCP keepalive 首探 30 秒 | 由系统后续探测决定静默断网连接何时回收；不是 30 秒总期限 |
| 默认连接上限 1024 | 超限拒绝，按 10 秒窗口汇总 drop 日志；`0` 不设置 `server.maxConnections` |
| 接入握手空闲 30 秒 | 成功建链后取消，允许合法长连接空闲；不是完整建链超时保证 |
| 建链默认 15 秒 | client 共同约束拨号、隧道握手与目标应答；server 约束目标 TCP 拨号，不是应用 TLS / 正文期限 |
| DNS 正缓存 / 负缓存 | 默认 60 / 5 秒，减小重复系统解析压力；`--dns-ttl 0` 禁用 |
| 监听错误区分阶段 | 启动失败以非 0 退出；成功监听后的错误记录日志，不主动退出 |
| 进程兜底 | 未捕获异常 / 未处理拒绝记日志后非 0 退出，交给监督者重启 |
| 错误监听与背压 | 保留半关闭、大流量完整转发；背压取消会完成待写回调，HTTP 未完成响应的中断也传播为连接失败 |
| 日志管道容忍 | stdout 写入出错后停止写日志，避免管道读端退出杀死服务 |

常见排障顺序：

1. 核对加载的是哪两个配置文件、实际角色与端口，而非只看调用方环境变量。
2. 若启动失败，看该角色日志末尾；端口占用、口令文件不可读、参数错误不会因无限重启自动修好。
3. 两端口令指纹应相同；不同先核对口令来源与末尾换行。相同不代表网络和协议版本一定匹配。
4. 区分本地 `400`（无待处理报文时的请求解析错误，或可按序返回的目标形式错误）、`502`（隧道或目标连接失败）、`504`（已映射的超时）。若已有响应未完成，解析 / 上游中断可能直接表现为连接重置，而非再返回状态行；没有得到 `504` 不能证明没有超时问题。
5. 单独端口监听不证明整个出口可用。完整连通性检查需要实际代理请求；对外网络检查由操作者按环境执行。

现有测试没有证明数周稳定性、内存硬上界、日志轮转或跨平台兼容；不能只凭一次功能测试通过宣称这些性质。

## 升级与兼容性

| 项目 | 1.x（旧 README 的历史描述） | 当前代码 |
| --- | --- | --- |
| 服务端口 | `57789` | server `57723`，client 本地 `57724` |
| 代理入口 | 服务端本地 SOCKS5 / HTTP | 仅由 client 提供 |
| 环境变量 | `SOCKS_*` | `TUNNEL_*` |
| 客户端 | 无独立角色 | `client.js` 必需 |

历史 1.x 描述来自原有文档，本次未获取旧发布包验证。当前源码不读取 `SOCKS_*`。

两端必须成对升级。当前线上版本 `0x03` 新增空载荷 AEAD 结束记录，不能与仅依赖 TCP FIN 的 `0x02` 或早期 `0x01` 互通；版本不匹配会报错断开，不自动回退。升级时同时替换两端程序及其共享模块，并重启两端；只替换一端不可用。不能只看 `package.json` 的 `2.x` 判断兼容性。应用代理配置应指向 client 的本地端口，而不是 server 的隧道端口，服务器拒绝直接 SOCKS5 / HTTP 流量。

`7f48e55` 后续的 HTTP 错误边界、调度和取消收尾修复保持 `0x03` 格式不变，不产生新的协议版本迁移要求。
