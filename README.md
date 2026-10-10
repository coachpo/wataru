# simple-tunnel

极简加密隧道：**服务器只做加密中转，客户端在本机跑 SOCKS5/HTTP 代理**。
无第三方依赖，只用 Node.js 内置模块（`net` / `crypto` / `stream`），密码学全部来自 `node:crypto`。

```text
本地应用 ──SOCKS5 或 HTTP(明文)──> client.js(127.0.0.1:57724) ──加密隧道──> server.js(:57723) ──明文──> 目标站点
```

- **服务器（`server.js`）**：监听 57723，远端客户端连上来。它不提供任何本地 SOCKS5 / HTTP 代理服务，只做三件事——完成加密握手、按客户端要求连接目标、双向加密转发。
- **客户端（`client.js`）**：本机跑一个代理（默认 `127.0.0.1:57724`），同一个端口同时接 SOCKS5 与 HTTP 代理请求（按首字节分流），把流量加密后送到服务器。每条代理连接对应一条独立的加密 TCP 连接。
- 目标域名由**服务器**解析（带 TTL 缓存），本机不做目标 DNS 查询，避免泄漏与污染。

## 快速开始

### 一键启停（`bin/tunnel`）

```bash
cp tunnel.env.example tunnel.env    # 填口令文件路径/端口等；tunnel.env 已在 .gitignore
bin/tunnel up                       # 后台同时起 server 与 client（同机自测/同机部署）
bin/tunnel status                   # 是否在跑、端口是否在监听
bin/tunnel logs                     # 跟踪两端日志（Ctrl+C 只退出跟踪）
bin/tunnel down                     # 停止两端（不会再被拉起）

bin/tunnel start server             # 只起一个角色: server | client
bin/tunnel restart client
bin/tunnel fg client                # 前台运行，调试用
```

后台由 `daemon.js` 监管（异常退出自动拉起），pid 与日志放在 `~/.simple-tunnel/`（可用 `TUNNEL_STATE_DIR` 改）。
端口、口令、远端地址从环境变量或 `tunnel.env`（也可放 `~/.simple-tunnel/env`）读取，见 `tunnel.env.example`。
npm 里有同名快捷方式：`npm run up | down | status | logs`。

### 手动启动

服务器（有公网/内网可达地址的那台机器）：

```bash
node server.js --password '一个足够强的口令'          # 监听 0.0.0.0:57723
node server.js --host 127.0.0.1 --password '口令'      # 只允许本机连入（调试用）
```

客户端（你日常上网的机器，需要 `client.js` / `tunnel.js` / `util.js` 三个文件或整个仓库）：

```bash
node client.js --server 1.2.3.4:57723 --password '一个足够强的口令'
# 日志：本地代理（SOCKS5/HTTP）已监听 127.0.0.1:57724 → 加密隧道 1.2.3.4:57723
```

然后把应用的代理指向 `127.0.0.1:57724`（SOCKS5 与 HTTP 代理共用这个端口）：

```bash
# curl：--socks5-hostname 让服务器解析域名（推荐）
curl --socks5-hostname 127.0.0.1:57724 https://example.com

# curl：同一端口也可以当 HTTP 代理用（HTTPS 走 CONNECT，http:// 走绝对地址转发）
curl -x http://127.0.0.1:57724 https://example.com
export https_proxy=socks5h://127.0.0.1:57724 http_proxy=http://127.0.0.1:57724

# git
git -c http.proxy=socks5h://127.0.0.1:57724 clone https://github.com/user/repo.git

# ssh：把本机代理当作跳板
ssh -o ProxyCommand='nc -X 5 -x 127.0.0.1:57724 %h %p' user@host
```

macOS 系统代理：系统设置 → 网络 → 当前服务 → 详细信息 → 代理 → 打开「SOCKS 代理」，填 `127.0.0.1:57724`。
系统代理与本机解析的客户端一样**不会**把域名交给代理（相当于 `--socks5`），需要远端解析请用支持 socks5h/远程 DNS 的应用。

两端启动时都会打印同一行**口令指纹**（`口令指纹 1a2b3c4d`），不一致就说明两端口令不同：

```text
2026-… 隧道服务器已监听 0.0.0.0:57723（连接上限 1024）
2026-… 口令指纹 1a2b3c4d（客户端应打印同样的指纹）
```

## 配置

### server.js

| 参数 | 环境变量 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `-p, --port` | `TUNNEL_PORT` | `57723` | 监听端口 |
| `-h, --host` | `TUNNEL_HOST` | `0.0.0.0` | 监听地址，`127.0.0.1` 表示只允许本机连入 |
| `--password` | `TUNNEL_PASSWORD` | —（必填） | 预共享口令 |
| `--password-file` | — | — | 从文件读取口令（末尾换行不计入） |
| `--connect-timeout` | `TUNNEL_CONNECT_TIMEOUT_MS` | `15000` | 连接上游目标的超时（毫秒） |
| `--max-connections` | `TUNNEL_MAX_CONNECTIONS` | `1024` | 并发连接上限，`0` 表示不限制 |
| `--dns-ttl` | `TUNNEL_DNS_TTL` | `60` | DNS 缓存有效期（秒），`0` 表示不缓存 |
| `--help` | — | — | 显示帮助 |

### client.js

| 参数 | 环境变量 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `-s, --server` | `TUNNEL_SERVER` | —（必填） | 服务器地址：`主机`、`主机:端口`、`[v6]:端口` |
| `--password` | `TUNNEL_PASSWORD` | —（必填） | 与服务器一致的口令 |
| `--password-file` | — | — | 从文件读取口令（末尾换行不计入） |
| `-p, --port` | `TUNNEL_PORT` | `57724` | 本地代理（SOCKS5 + HTTP）监听端口 |
| `-h, --host` | `TUNNEL_HOST` | `127.0.0.1` | 本地代理监听地址 |
| `--connect-timeout` | `TUNNEL_CONNECT_TIMEOUT_MS` | `15000` | 连接服务器与等待隧道应答的超时（毫秒） |
| `--max-connections` | `TUNNEL_MAX_CONNECTIONS` | `1024` | 并发连接上限，`0` 表示不限制 |
| `--help` | — | — | 显示帮助 |

`Ctrl+C`（SIGINT/SIGTERM）会停止监听、断开所有隧道后退出。口令建议用 `--password-file`（文件权限 600）或环境变量，命令行上的 `--password` 会出现在 `ps` 输出里。

### bin/tunnel 的配置

`bin/tunnel` 把上面这些选项翻译成环境变量/命令行，并额外认几个自己的变量（都写在 `tunnel.env.example` 里）：

| 变量 | 默认值 | 说明 |
| --- | --- | --- |
| `TUNNEL_PASSWORD` / `TUNNEL_PASSWORD_FILE` | —（必填） | 口令；文件方式会以 `--password-file` 传给程序（不进 `ps`） |
| `TUNNEL_SERVER` | `127.0.0.1:<server 端口>` | client 要连的服务器 |
| `TUNNEL_SERVER_HOST` / `TUNNEL_SERVER_PORT` | `0.0.0.0` / `57723` | server 监听地址与端口 |
| `TUNNEL_LOCAL_HOST` / `TUNNEL_LOCAL_PORT` | `127.0.0.1` / `57724` | client 本地代理地址与端口 |
| `TUNNEL_STATE_DIR` | `~/.simple-tunnel` | pid、日志、可选 `env` 文件所在目录 |
| `TUNNEL_ENV` | `<仓库>/tunnel.env` | 配置文件路径 |

脚本在启动前会检查端口是否已被占用、口令是否配置，启动后以“端口是否真的在监听”判定成功，失败时打印日志尾部并把守护进程停掉（不会留下无限重试的进程）。

## 协议

线上只有两处明文：1 字节版本号（当前 `0x02`），以及一个 32 字节的临时公钥。之后全是 AEAD 密文。
两端版本号不一致会在握手第一步就报“协议版本不支持”并断开，不会出现两个版本各解析一半的情况。

### 1. 握手（1 个 RTT）

```text
客户端 → 服务器   [ver=0x02][e_c(32)]                    e_c = 客户端临时 X25519 公钥
服务器 → 客户端   [ver=0x02][e_s(32)][confirm_s(32)]      e_s = 服务器临时 X25519 公钥
客户端 → 服务器   第一条记录（目标请求头）                 紧接握手响应写出，首次往返仍是 1 个 RTT
```

密钥派生（两端一致）：

```text
psk  = scrypt(口令, 固定盐 "simple-tunnel/psk/v1", N=2^15, r=8, p=1, 32B)   启动时算一次（约 50ms）
ss   = X25519(本端临时私钥, 对端临时公钥)                                    每条连接一次
okm  = HKDF-SHA256(ikm=ss, salt=psk, info="simple-tunnel/v1"‖e_c‖e_s)
k_c2s = okm[0:32]   nonce 前缀 = okm[64:68]
k_s2c = okm[32:64]  nonce 前缀 = okm[68:72]
confirm_s = HMAC-SHA256(k_s2c, "server-confirm"‖e_c‖e_s)     常量时间比较
```

把 `psk` 作为 HKDF 的 salt 意味着密钥与口令强绑定：

- **服务器认证**（客户端侧）：口令不同就算不出正确的 `confirm_s`，客户端在握手阶段**明确失败**（报“口令不一致或对端不是本协议的服务器”），不会出现“连上了但数据是乱码”。
- **客户端认证**（服务器侧）：不额外发确认值。客户端的第一条记录（目标请求头）用 `k_c2s` 加密，服务器能解开就证明对方掌握口令；解不开就在**连接上游之前**失败并记一行握手失败。省掉一次 32 字节 HMAC 与一个协议分支，安全性不变。

### 2. 记录层

```text
| type(1) | len(2, 大端, = 明文长度 + 16) | 密文(明文长度) | tag(16) |
```

- 算法 `chacha20-poly1305`，AAD 为前 3 字节（type+len），nonce = 4 字节方向前缀 ‖ 8 字节单调计数器（12 字节）。计数器不重用即不会出现 (key, nonce) 重复。
- `type`：只有 `0x00` 数据帧。半关闭不额外定义帧：每条隧道独占一条 TCP 连接，写侧 `end()` 就是 TCP FIN，对端读到 FIN 即知道该方向结束、另一方向照常收数据（见“设计取舍”）。
- 单帧明文上限 16 KiB，更大的一次写入会切成多帧。
- 单方向记录数上限 2^48（不做 rekey 的兜底，正常连接到不了），超限即断开。
- 校验失败（口令不符、被篡改、实现不一致）一律当作连接损坏：立即断开，并用 **RST** 通知对端，避免把截断的数据流伪装成正常结束。

### 3. 隧道内第一帧：目标请求头与状态码

```text
客户端 → 服务器   | atyp | addr | port(2) |        atyp/addr 与 SOCKS5 完全一致
服务器 → 客户端   | status(1) |                   status 取值与 SOCKS5 REP 一致
之后是双向原始字节流
```

`status` 的取值就是 SOCKS5 的应答码（成功 `0x00`、连接被拒绝 `0x05`、TTL 超时 `0x06`……），客户端因此可以把服务器的应答**原样**回给本地应用，两端不需要各自的错误码映射表。

## 支持范围

客户端的本地代理同一个端口提供两种协议，按首字节分流（`0x05` 是 SOCKS5，字母开头是 HTTP 请求行，两者不会混淆）。

SOCKS5（RFC 1928）、仅 TCP `CONNECT`：

- IPv4、IPv6、域名三种目标地址类型都支持。
- 认证方式只协商 `0x00 无认证`（本地回环使用；客户端监听非回环地址时会警告）；只提供用户名/口令的客户端会收到 `0xFF`。
- `BIND` 与 `UDP ASSOCIATE` 回 `0x07 命令不支持`：**UDP 流量不可用**，所以 QUIC/HTTP3、DNS over UDP 走不了这条隧道（TCP 上的 DNS、DoH、DoT 可以）。
- SOCKS4 不支持。

HTTP 代理（首字节不是 `0x05` 时按 HTTP 请求解析）：

- `CONNECT host:port`（HTTPS 类流量走这条）与绝对地址请求（`GET http://host/path`，RFC 9112 §3.2.2）都支持；请求头原样送进隧道，正文与同一连接上的后续 keep-alive 请求继续透传。
- 只支持 `http://` 目标（`CONNECT` 默认端口 443、绝对地址默认 80）。请求头上限 16 KiB，超限或非代理形式的相对地址请求回 `400`。
- 隧道失败映射为 `502`（目标连不上）或 `504`（超时）。
- 存在的理由：Node 生态里不少客户端（https-proxy-agent、各种 SDK 自带的代理实现）拿到 `HTTPS_PROXY` 也只会发 `CONNECT`。同端口接住它，应用侧不用为协议选型操心。

服务器侧：

- 只接受上述隧道协议。SOCKS5 问候、HTTP 请求行等任何非隧道流量一律立刻用 RST 拒绝，不再提供代理服务。
- 目标域名由服务器解析；连接失败按 errno 映射成状态码回给客户端。

两种角色都不提供：用户认证、访问控制、多用户、流量统计、UDP。

## 安全提示

- **口令就是全部凭据**：服务器不区分用户，任何拿到口令的人都能把它当出口代理使用（含访问内网与云元数据地址）。口令建议 16 位以上随机串，两端都用 `--password-file` 或 `TUNNEL_PASSWORD` 提供。
- **拿到口令的人可以解密和冒充**。这是单口令（PSK）模型的固有属性：知道口令的一方能算出同样的密钥，因此既能冒充客户端也能冒充服务器。不掌握口令的第三方（包括能记录全部流量的旁路观察者）：无法解密、无法篡改（AEAD 会失败并断链）、无法重放（每次连接都是新的临时密钥），也无法离线爆破口令（口令派生用 scrypt，且线路上没有可验证口令的素材；只有抓到一个**服务器发回的握手响应**（含 `confirm_s`）才能对候选口令逐个试算，每次试算都要付一次 scrypt 的代价）。
- **历史流量**：每条连接用临时 X25519 密钥，ECDH 共享密钥不在线上，因此以后泄露口令也解不开此前录下的会话。
- 服务器不做流量伪装：它不假装成 TLS，也不加随机填充，只保证“看不懂、改不了、重放无效”。
- 服务器是出口，能看到解密后的明文（HTTPS 内容仍是端到端加密的，隧道里跑的就是 TLS 密文）。
- 客户端本地代理（SOCKS5 与 HTTP）都没有认证，默认只监听 `127.0.0.1`；改成 `--host 0.0.0.0` 等于把它开放给同网段所有人（HTTP 代理还能被浏览器等应用直接当出口用）。
- 服务器握手失败会按 10 秒窗口聚合成一行日志，端口被扫描不会刷爆日志（也不会记录明文内容）。

## 长期运行

为“连续跑几周不出事”在代码里做的部分：

| 机制 | 作用 |
| --- | --- |
| TCP keepalive（首探 30 秒） | 回收对端静默消失（休眠、断网、NAT 静默回收）后永久停在 ESTABLISHED 的半开连接——否则每个这类事件泄漏 2 个文件描述符且永不自愈 |
| 连接上限（默认 1024） | 超过上限的新连接直接拒绝；被拒连接按 10 秒窗口聚合记一行 |
| 握手阶段 30 秒空闲上限 | 只建立连接、不发握手数据的客户端不会长期占用描述符；进入隧道后取消，长连接空闲不受影响 |
| 启动期/运行期错误分级 | 端口被占等启动失败按非 0 退出码退出；运行期监听错误只记一行、继续服务 |
| 进程级兜底 | `uncaughtException` / `unhandledRejection` 记日志后以非 0 退出码退出，交由监督者重启 |
| 日志 EPIPE 容忍 | 日志管道读端先退出时只停写，不杀进程 |
| DNS TTL 缓存（默认 60 秒、负向 5 秒） | 减少 `dns.lookup` 对 libuv 线程池（默认 4 线程，与 fs/crypto 共用）的占用；同一域名的重复解析与反复失败不再排队阻塞其它连接 |
| 上游连接超时（默认 15 秒） | 目标黑洞时不会无限挂着隧道 |
| 客户端提前断开可容忍 | 请求取消、半关闭、RST（浏览器常见）不会写到已结束的 socket，也不会因无人接管的 socket 错误而崩进程；TCP 半关闭后仍能收到完整响应 |
| 隧道流常驻 error 监听 | 握手完成到 `relay()` 接管之间也挂着监听。这段窗口可能长达一次上游连接超时（默认 15 秒），期间对端 RST 若无人接管会变成未捕获异常，整个进程以非 0 退出——监督者重启会掐断所有在途连接 |
| 守护进程自动拉起 | `daemon.js` 监控子进程，异常退出后自动重启（快速失败时指数退避）；`bin/tunnel` 是它的快捷入口 |

上表里除“启动期/运行期错误分级”“守护进程自动拉起”外，其余机制**没有自动化测试覆盖**：现有测试验证的是功能正确性，不覆盖长期运行、内存上界与故障恢复。改动这些地方要看代码与本节说明，不能只看测试是否通过。

### 守护进程

日常使用直接 `bin/tunnel up|down|status|logs`（它就是用 `daemon.js` 起后台进程）。下面是要自己控制参数时的用法——`daemon.js` 把 `server.js`（或 `--entry client.js`）当子进程跑，异常退出后自动重启：

```bash
node daemon.js                                            # 前台守护服务器，用默认参数
node daemon.js -- --port 57723 --password '口令'           # “--”之后原样传给隧道程序
node daemon.js --entry client.js -- --server 1.2.3.4:57723 --password '口令'
node daemon.js --detach                                   # 转后台（日志与 pid 写文件）
kill $(cat /tmp/simple-tunnel-daemon.pid)                 # 停止（子进程一并停止且不再拉起）
```

- 子进程存活不到 10 秒就退出（端口被占、参数不对）时，重启延迟指数递增 1s → 2s → 4s → … 上限 30s；正常跑很久后再挂则回到 1s。
- 收到 SIGTERM/SIGINT 时转发给子进程并等它优雅退出，然后自己退出，**不会**再拉起；子进程 5 秒内不退则 SIGKILL。
- pid 文件（默认 `/tmp/simple-tunnel-daemon.pid`）防止双开；后台模式日志默认写 `/tmp/simple-tunnel.log`。

### 用 launchd 常驻（macOS）

`~/Library/LaunchAgents/com.example.simple-tunnel.plist`：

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
    <string>/Users/qingli/.simple-tunnel.password</string>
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

`KeepAlive` 让进程异常退出后被自动拉起，这也是进程级处理器用非 0 退出码的原因。日志由 launchd 收进上面两个文件，需要自行轮转（如 `newsyslog`），否则会持续增长。

## 从 1.x（本地代理版）升级

| 项目 | 1.x | 2.x |
| --- | --- | --- |
| 端口 | 57789 | **57723**（服务器） |
| 服务器职责 | 本地 SOCKS5 + HTTP 代理 | **只做加密中转**，不再提供任何代理服务 |
| 客户端 | 无 | `client.js`，本机 SOCKS5 + HTTP 代理（默认 57724） |
| 环境变量 | `SOCKS_*` | `TUNNEL_*` |
| HTTP 代理 | 服务器端口兼做 HTTP 代理 | 由**客户端**提供（与 SOCKS5 同端口） |

升级要点：

1. 两端必须同时升级：新旧协议完全不兼容，旧客户端连 57723 会被 RST 拒绝（这是预期行为）。协议版本号也从 `0x01` 提到 `0x02`（握手去掉了客户端确认值、记录层去掉了 FIN 帧），所以 2.x 早期版本与本版本之间同样必须成对升级；版本不匹配时日志会明确写“协议版本不支持”，不会出现两个版本各解析一半的情况。
2. 原来把应用直接指向服务器端口的配置（`curl -x`、系统代理、`git http.proxy`）要改成指向**本机** `client.js` 的 57724。
3. `SOCKS_PORT` 等旧环境变量不再读取；改成 `TUNNEL_PORT` / `TUNNEL_HOST` / `TUNNEL_PASSWORD`。
4. 明文 HTTP 代理现在在**客户端**侧（`GET http://host/` 绝对地址转发与 `CONNECT`，与 SOCKS5 共用 57724）。原来指向服务器端口的 HTTP 代理配置改成指向本机 57724 即可；服务器端口只接受隧道协议，其它流量一律 RST。

## 测试

```bash
npm test          # 等价于 node --test test/tunnel.test.js test/e2e.test.js
```

- `test/tunnel.test.js`：协议与密码学不变量（口令派生、地址编解码、1 MiB 双向转发与半关闭、线上不含明文、口令不一致、密文被篡改、目标请求头被篡改时服务器不连上游、请求头跨 TCP 分段、非隧道流量被拒、relay 的故障传播），全部用 in-process socket，含真实分片。
- `test/e2e.test.js`：真的启动 `server.js` 与 `client.js` 两个进程，既有 SOCKS5 路径（域名目标交给服务器解析、1 MiB 上下行、8 MiB 双向背压回归、20 条并发隧道、口令不一致的应答码、服务器端口拒绝非隧道流量），也有客户端 HTTP 代理路径（绝对地址、`CONNECT`、keep-alive、`502`/`400`），以及“握手后对端 RST 不会杀掉两端进程”的回归用例。

## 设计取舍

- **每条 SOCKS5 连接对应一条加密 TCP 连接**（1:1，不做多路复用）：实现简单、故障隔离好、内核负责调度；代价是每条连接多一次 TCP + 一次握手往返（同一台服务器上大约几毫秒）。
- **不做 rekey**：单条连接要跑到 2^48 条记录（约 64 TiB 以上）才可能触及上限，到不了就直接断开。省掉的状态机比省下的字节更值钱。
- **校验失败用 RST 而不是 FIN**：截断的数据流伪装成正常结束是最糟的失败方式，宁可靠对端看到一个明确的错误。
- **目标域名由服务器解析**：这是代理的意义所在（远端解析、无 DNS 泄漏）。代价是服务器能看到目标域名（它本来就知道 IP）。
- **半关闭直接用 TCP FIN**：每条隧道独占一条 TCP 连接，写侧 `end()` 就是 TCP 半关闭，对端读到 FIN 就知道该方向结束、另一方向照常收数据。隧道内不再另设 FIN 帧——那与 TCP 半关闭是同一语义的第二套实现（早期版本有 `0x01` FIN 帧，已删除）。只有将来多条隧道复用一条 TCP 时，才需要把结束语义搬回协议层。
- **SOCKS5 与 HTTP 共用客户端的同一个端口**：首字节 `0x05` 是 SOCKS5，字母开头是 HTTP 请求行，不可能混淆。省掉一个监听端口，也让分不清代理协议的客户端（把 `HTTPS_PROXY` 当 HTTP 用、只发 `CONNECT`）不用额外配置。
- **服务器侧没有任何文本协议解析**：隧道里只有固定长度的二进制头部，非隧道流量一律 RST。唯一的文本解析在客户端的 HTTP 代理前面（请求行 + 16 KiB 请求头上限），它只服务本机应用，不面向网络。

## 实现要点

- X25519 公钥用 JWK 形式在 `KeyObject` 与 32 字节裸公钥之间转换（`export({format:'jwk'})` / `createPublicKey({key:{kty:'OKP',crv:'X25519',…}})`）。
- 拒绝全零的 ECDH 共享密钥：小阶公钥会让密钥退化成“只由口令决定”，直接断链。
- 记录层先按 2 字节长度确认整帧到齐再解密，密文缓冲是单个 Buffer + 偏移，最多残留不到一帧；单帧长度不在 `[16, 16KiB+16]` 内即判为协议错误。
- 隧道对上层是一个 `Duplex`：写侧按帧切分加密，读侧解密后 `push`，`push` 返回 false 时暂停底层 socket（背压一路传回对端）。`end()` 半关闭 TCP 写侧。
- 握手里的 `SocketReader`（`util.js`）按固定字节数读，握手结束调用 `release()` 把剩余字节交还给隧道；客户端把第一条记录紧接在确认之后写出（同一次 TCP 写出），因此首次往返仍是 1 个 RTT。
- 隧道内固定头部（目标请求头、状态码）用 `readExactly()` 精确读取：它只消费解密后的字节队列，剩余字节留在队首，之后 `pipe` 按序拿到，既不丢也不重排。精确读取与流式读取互斥，混用会明确报错而不是静默错位。
- 明文缓冲有高/低水位（256 KiB / 64 KiB）：上层不读时不会无限缓存。
- 每个 socket 从创建起就常驻一个 `error` 监听（客户端在 accept 时、上游在 connect 时），隧道流（`TunnelSocket`）也在构造时挂一个——握手完成到 `relay()` 接管之间的窗口同样不允许出现无人接管的 'error' 事件。注意 Node 向已被对端 FIN 结束的 socket 写入时**不抛同步异常**，而是 `destroy(EPIPE)` 后异步 `emit('error')`（见 `net.js` 的 `writeAfterFIN`），所以 `try/catch` 拦不住，只能靠常驻监听。
- 显式写入统一走 `writeTo()`，遇到已销毁或自己已 end 的 socket 就跳过不写。
- CLI 解析、配置校验、监听与信号退出这些两端重复的样板集中在 `util.js`（`parseArgv` / `loadCommonConfig` / `startService`），`server.js` 与 `client.js` 只保留各自的选项表、日志文案与业务逻辑。
- 客户端与上游 socket 都开 `allowHalfOpen: true`：对端 FIN 只关闭它那一半，我们不自动 end 自己的写侧。好处是不再触发 write-after-FIN，且半关闭能穿过隧道。
- DNS 缓存以 `net.connect` 的 `lookup` 选项接入。`net.connect` 在 `autoSelectFamily`（默认开启）下会以 `{ all: true }` 调用 lookup，此时必须回 `[{ address, family }]` 数组，回单地址形式会让 Node 报 `Invalid IP address`。
- 内建 `server.maxConnections` 的判定是 `maxConnections != null && _connections >= maxConnections`，所以赋 `0` 是“全部拒绝”而非“不限制”；`--max-connections 0` 靠不赋值（保持 `undefined`）实现不限制。
- fd 用尽（EMFILE/ENFILE）不会以错误形式到达 JS 层：libuv 自己会暂停 accept 并在 fd 释放后恢复。实测把进程 fd 上限降到 128 时接受连接数触顶、但进程存活、监听保持、无错误上报，因此没有额外的暂停/重试逻辑。
