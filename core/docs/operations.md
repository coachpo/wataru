# 内核命令行运行手册

[文档导航](README.md) · [身份与凭据](identity.md) · [Cloudflare Tunnel](cloudflare.md) · [TCP 端口映射](port-mapping.md)

使用 Node.js `^26.15.1`，各终端先从 TwinFerry 仓库根执行 `cd core`，再执行本文命令。内核使用 Node.js 内置模块，示例使用 Bash 语法。分机部署时，入口电脑只运行 client，出口电脑只运行 server。使用外部转发器时由其原管理程序维持。

使用 [TwinFerry.app](../../docs/macos.md) 或 [Linux 软件包](../../docs/linux.md)时，无需另启相同角色。两者各自维护配置和状态，不执行本文快捷脚本的环境文件。不要让不同的管理器占用同一端口。`bin/tunnel up` 仅用于同机启动双端，不是 Linux 出口管理命令。

## 直接运行

前台运行便于核对配置、查看实时日志。下面假设私有 CA、出口端口 `57723` 和本地转发端口 `57725`。按所选映射替换端口。

```bash
# 出口电脑
D="$HOME/.simple-tunnel/identity"
node server.js --host 127.0.0.1 --port 57723 --token-file "$D/client.token" \
  --cert-file "$D/server-chain.pem" --key-file "$D/server-key.pem"
```

```bash
# 入口电脑
D="$HOME/.simple-tunnel/identity"
node client.js --host 127.0.0.1 --port 57724 --server 127.0.0.1:57725 \
  --server-name exit.tunnel.test --ca-file "$D/ca.pem" --token-file "$D/client.token"
```

前台用 Ctrl+C 或向对应角色发送 SIGTERM 停止，再执行启动命令即可重启。停止会关闭监听和在途连接。用启动日志确认监听地址，用[应用请求](#应用与连通性检查)验证整条链路。前台直接运行的进程不受 `bin/tunnel status` 管理。

### 手动代理分流

命令行客户端默认把所有代理目标交给出口。要启用智能分流，可把以下内容保存为 `$HOME/.simple-tunnel/policy.json`：

```json
{
  "mode": "smart",
  "unknownAction": "auto",
  "rules": [
    { "id": "test-exit", "enabled": true, "type": "domain", "value": "example.com", "action": "proxy" }
  ]
}
```

在上面的 `node client.js` 命令末尾追加 `--policy-file "$HOME/.simple-tunnel/policy.json"` 后启动。此例强制 `example.com` 经出口，其他目标使用[智能分流](../../docs/policy.md)，未知目标按允许的建链失败条件决定是否转代理。策略文件在启动时读取，修改后重启。保留仓库根的 `networking/` 和 `rules/`。文件不提供其他线路或凭据，桌面导出的策略若引用特定出口、线路或来源应用，不能直接假设在此入口也能匹配。

命令行入口只有 `--server` 这一条外层线路。即使走直连，也须为客户端配置有效格式的出口身份和凭据。固定 TCP 目标始终交给出口，不受业务分流影响。需要同一出口多线路、网络类型策略和自动换线时使用[桌面端](../../docs/routing.md)。

## 参数与默认值

`node server.js --help` 和 `node client.js --help` 可查看入口说明。值参数可写作 `--flag value` 或 `--flag=value`。优先级依次为命令行、环境变量、默认值。直接运行 Node.js 和 npm 角色命令均不加载 Bash 配置文件。

| 公共参数 | 环境变量 | 服务端默认 | 客户端默认 | 含义 |
| --- | --- | --- | --- | --- |
| `-h`、`--host` | `TUNNEL_HOST` | `127.0.0.1` | `127.0.0.1` | 监听地址 |
| `-p`、`--port` | `TUNNEL_PORT` | `57723` | `57724` | 监听端口，0 表示系统分配 |
| `--token-file` | `TUNNEL_TOKEN_FILE` | 必须提供凭据 | 同左 | 文件优先，环境值 `TUNNEL_TOKEN` 仅在未指定文件时使用 |
| `--connect-timeout` | `TUNNEL_CONNECT_TIMEOUT_MS` | 15000 | 15000 | 出口拨号或入口建链总期限，毫秒 |
| `--heartbeat-timeout` | `TUNNEL_HEARTBEAT_TIMEOUT_MS` | 90000 | 90000 | 已建隧道接收静默期限，毫秒 |
| `--stall-timeout` | `TUNNEL_STALL_TIMEOUT_MS` | 300000 | 300000 | TCP 排空、半关闭后停顿，客户端还用于普通 HTTP，毫秒 |
| `--max-connections` | `TUNNEL_MAX_CONNECTIONS` | 1024 | 1024 | 入站连接上限，0 取消此上限 |

| 角色 | 参数 | 环境变量 | 含义 |
| --- | --- | --- | --- |
| server | `--cert-file` | `TUNNEL_TLS_CERT_FILE` | 必填，PEM 服务器证书链 |
| server | `--key-file` | `TUNNEL_TLS_KEY_FILE` | 必填，匹配证书的 PEM 私钥 |
| server | `--dns-ttl` | `TUNNEL_DNS_TTL` | 正缓存秒数，默认 60，0 禁用正负缓存和在途合并 |
| server | `--allow-target` | `TUNNEL_ALLOW_TARGET` | 只允许指定的 TCP 目标，默认不限。对经过该实例的固定和代理请求都生效，与 UDP、IP 转发互斥 |
| server | `--udp 0` 或 `--udp 1` | — | 是否提供 v7 单目标 UDP 会话，默认 0 |
| server | `--tun-helper` | — | Linux 上可执行的 `twinferry-tun` 绝对路径；指定时启用 IP 隧道 |
| server | `--mtu` | — | IP 隧道 MTU 上限，1280–9000 字节，默认 1280 |
| client | `-s`、`--server` | `TUNNEL_SERVER` | 必填，客户端实际连接的 `host[:port]` 或 `[IPv6][:port]`，省略端口用 57723 |
| client | `--target` | `TUNNEL_TARGET` | 固定 TCP 目标；未指定时按 SOCKS5、HTTP 或 CONNECT 请求选目标 |
| client | `--policy-file` | — | 业务代理的 PolicyProfile JSON 文件；见[手动代理分流](#手动代理分流) |
| client | `--server-name` | `TUNNEL_TLS_SERVER_NAME` | 预期证书 DNS 名或 IP，默认取拨号主机。转发端口通常需显式指定 |
| client | `--ca-file` | `TUNNEL_TLS_CA_FILE` | PEM 信任证书集合，省略时用 Node.js 默认 CA |

端口、超时、连接上限和 DNS TTL 使用完整十进制整数。监听端口范围 0 至 65535，连接目标端口范围 1 至 65535。超时范围 1 至 2147483647 毫秒。凭据文件只忽略末尾的一个 LF 或 CRLF。格式和签发步骤见[身份与凭据](identity.md)。

`--target` 和 `--allow-target` 均要求显式端口：`主机:端口` 或 `[IPv6]:端口`。IPv6 只接受十六进制分组及 `::`，不带区域标识或点分十进制尾段。空字符串会报错；要取消设置，删除选项并取消相应环境变量。客户端固定目标不是出口权限控制，详见[身份与授权](security.md#身份与授权)。

`--udp 1` 并不会为本地 SOCKS5 监听增加 UDP ASSOCIATE。`--tun-helper` 启用的是出口 IP 数据面，须先按 [Linux IP 出口](../../docs/linux-tun.md)准备接口权限、双栈转发和回程。IP 隧道可以承载 UDP 和 QUIC，不要求同时开启单目标 UDP。不要把内核参数 `--udp 1`、`--tun-helper` 与管理命令 `twinferry setup --udp --tun` 的参数形式混用。见[新旧协议及能力协商](../../docs/packet.md)。

## 期限与恢复

| 场景 | 如何计时和恢复 |
| --- | --- |
| 本地解析与服务端握手 | 代理模式下本地首字节与首个代理请求的协商空闲期限 30 秒；固定入口不等首字节，接入即建链。出口 TLS 握手限时 30 秒，通过后 AUTH 和 OPEN 共用 30 秒 socket 空闲控制。解析完成后交给建链或拨号期限 |
| 客户端建链 | 每条 TCP 连接从开始建链到目标交接共用 `--connect-timeout`。启用分流时，直连尝试也计入总期限；代理包含 TLS、AUTH 和出口拨号。排队等待先前 HTTP 请求时尚未开始。需要容纳跨网握手和出口解析时，可单独调长客户端的值 |
| 出口拨号 | 完整解析目标后开始，系统 DNS、排队和 TCP 连接共用出口的 `--connect-timeout`。隧道取消时释放调用方，迟到的地址或连接不能交给其他请求 |
| 已建隧道 | 双方独立按较小存活期限的三分之一发送心跳，正常接收时按各自的存活期限检测断流。停读期间用消费进度判断。双向 END 后等待 TLS 关闭也受本地存活期限约束 |
| TCP 转发 | 持续写背压、最后一块未排空，或向本地 TCP 转发 EOF 后反向一直无数据，受该端 `--stall-timeout` 约束。健康的全双工固定 TCP、SOCKS5 和 CONNECT 可长期空闲 |
| 普通 HTTP | 目标接通后按请求观察上传、响应及写入进展。等待前序报文的已排队响应按顺序释放。空闲 keep-alive 及提前响应后剩余正文也有期限。隧道心跳不能刷新 HTTP 进展 |
| 进程与转发器 | 一条目标连接失败只结束相应连接或受影响的 HTTP 会话；外层会话中断可能同时影响多条连接。程序不重放旧请求。手动入口使用的外部转发器由原工具管理 |

这些值是定时器预算。进程挂起或事件循环受阻可能推迟处理。需要较长的静默上传、等待响应或慢读时，按对应阶段调整参数。全双工字节流中，隧道对端存活无法判断远端业务是否卡住，应用仍应设置自己的请求期限。

TCP keepalive 首探延迟为 30 秒，只作用于当前一跳。出口的 DNS 缓存最多 1024 项，`ENOTFOUND` 短缓存 5 秒，其他解析错误不缓存。系统查询已提交后不能从 JavaScript 中撤销，若底层解析器持续不返回，依赖域名的请求会等到期限。参见 [Node.js DNS](https://nodejs.org/api/dns.html) 与 [libuv 线程池](https://docs.libuv.org/en/v1.x/threadpool.html)。

连接上限包含出口仍在排空的上游。普通 HTTP 每个本地连接最多同时处理 4 个安全请求。请求头预算 16 KiB，正文流式转发。源站响应解析使用 `Number.MAX_SAFE_INTEGER` 的头部预算并取消字段数量上限，以保留大字段。接入上限、流的高水位和解析配置都不能保证进程内存硬上界。

## 快捷脚本

`bin/tunnel` 需要 Bash、Node.js 和常用命令行工具。它通过环境变量启动基本 TCP 角色，不接收 `--policy-file`、`--udp`、`--tun-helper` 或 `--mtu`；这些参数可直接传给角色，或用 [daemon.js](#长期运行) 转交。先根据 [tunnel.env.example](../tunnel.env.example) 在两台电脑分别写好角色配置。只为出口配置服务器私钥。下面假设两台电脑各自使用 `$HOME/.simple-tunnel/role.env`。

```bash
export TUNNEL_ENV="$HOME/.simple-tunnel/role.env"
export TUNNEL_STATE_DIR="$HOME/.simple-tunnel/state"
```

在执行各命令的终端保持这两个路径一致。脚本首先按调用方环境确定状态目录和配置路径。状态目录默认 `$HOME/.simple-tunnel`，配置文件默认仓库下的 `core/tunnel.env`。脚本依次用 Bash 加载存在的 `$TUNNEL_STATE_DIR/env` 和 `$TUNNEL_ENV`，自动导出赋值。后加载的赋值可以覆盖调用方环境。不要加载不受信任的文件。

| 脚本设置 | 用途和默认值 |
| --- | --- |
| `TUNNEL_SERVER_HOST`、`TUNNEL_SERVER_PORT` | 出口监听，默认 `127.0.0.1`。端口未设时取 `TUNNEL_PORT`，再取 57723 |
| `TUNNEL_LOCAL_HOST`、`TUNNEL_LOCAL_PORT` | 入口监听，默认 `127.0.0.1:57724` |
| `TUNNEL_SERVER` | 入口的拨号地址，未设时取 `127.0.0.1:<出口监听端口>`。分机时填入口转发器地址 |

脚本显式传入角色专属的监听值，`TUNNEL_HOST` 对脚本无效。目标、凭据、证书、超时、DNS 和接入上限使用参数表中的变量。采用[固定 TCP 映射示例](port-mapping.md#固定-tcp-映射)时，入口设置 `TUNNEL_LOCAL_PORT=18080`、`TUNNEL_SERVER=127.0.0.1:40512`、`TUNNEL_TARGET=127.0.0.1:8080`，出口设置 `TUNNEL_SERVER_PORT=39821`、`TUNNEL_ALLOW_TARGET=127.0.0.1:8080`。

```bash
# 出口电脑
bin/tunnel start server
bin/tunnel status server
```

```bash
# 入口电脑
bin/tunnel start client
bin/tunnel status client
```

按需要单独选择维护命令。

| 操作 | 出口电脑 | 入口电脑 |
| --- | --- | --- |
| 跟踪日志 | `bin/tunnel logs server` | `bin/tunnel logs client` |
| 重启 | `bin/tunnel restart server` | `bin/tunnel restart client` |
| 停止 | `bin/tunnel stop server` | `bin/tunnel stop client` |

- `start` 启动后台监管并等待首次监听确认。已在运行时返回当前状态，修改配置后用 `restart`。首次启动失败或等待超过 15 秒时检查日志。前台使用 `bin/tunnel fg server` 或 `bin/tunnel fg client`，直接运行角色。
- `status` 查询监管通道，不建立业务 TCP 连接。单角色已就绪返回 0，启动中、退避中或通信失败返回 1，未运行返回 3。就绪只表示角色已报告监听。服务端、客户端及转发链路的完整检查仍需应用请求。
- `logs` 跟踪最后 40 行和后续输出，Ctrl+C 只退出跟踪。状态目录中的 `server.pid`、`client.pid` 记录监管进程 PID，`server.log`、`client.log` 为各自的追加日志。
- PID 用于定位控制通道。命令通过通道核对入口和 PID 文件，不直接向这个号码发停止信号。启动或停止命令在独占本代失效记录后，复核控制通道、文件标识和 PID，再清理未变化的记录。同目录中的不同角色可能复用旧 PID；仅对复核前已存在的 Unix 套接字，在目录互斥下核对文件标识后清理。互斥依赖系统文件锁（macOS、BSD）、抽象 Unix 套接字（Linux）或命名管道（Windows），不另存锁文件。遇到并发清理或记录变化时先重新查询。通信超时、权限失败或入口不匹配会报错。不要删除活动的 PID 文件和控制套接字。
- 同机使用 `bin/tunnel up` 依次启动两个角色，`bin/tunnel down` 依次停止 client、server。若 client 启动失败，server 继续运行。省略角色的 `status`、`logs` 用于两端同机，任一端未就绪时总状态为非零。无参数等同 `status`。分机请使用单角色命令。

## 长期运行

每个角色选择一个监管者。操作系统服务管理器可直接运行部署指南的 Node.js 命令，用绝对路径指定程序和文件，设置工作目录、退出重启、状态检查及日志输出。macOS 可用 [launchd](https://developer.apple.com/library/archive/documentation/MacOSX/Conceptual/BPSystemStartup/Chapters/CreatingLaunchdJobs.html) 的 `ProgramArguments`、`RunAtLoad` 和 `KeepAlive`。用户级 LaunchAgent 依赖登录会话。启动后通过对应管理器查状态、停启，避免另一个监管者重复绑定同一端口。

也可使用快捷脚本内置的 `daemon.js`。它监管角色进程，自身随主机退出时需要外部启动机制。下面展示在出口单独使用 daemon 的方式，状态目录必须存在。

```bash
D="$HOME/.simple-tunnel/identity"
S="$HOME/.simple-tunnel/state"
mkdir -p "$S"
node daemon.js --entry server.js --detach --pid-file "$S/server.pid" --log "$S/server.log" -- \
  --token-file "$D/client.token" --cert-file "$D/server-chain.pem" --key-file "$D/server-key.pem"
node daemon.js --entry server.js --pid-file "$S/server.pid" --status
```

停止该实例时，在同一终端执行 `node daemon.js --entry server.js --pid-file "$S/server.pid" --stop`。

- `--` 后原样传角色。监管参数 `--entry` 默认为同目录的 `server.js`，`--pid-file` 默认 `/tmp/simple-tunnel-daemon.pid`，`--log` 默认 `/tmp/simple-tunnel.log`，只用于后台输出。多实例使用不同路径。`--status`、`--stop` 和 `--detach` 互斥。控制命令需使用相同入口和 PID 文件。
- 不加 `--detach` 时前台监管，初次子进程退出也会重试。后台模式等内置角色第一次监听，普通脚本只确认已产生子进程。就绪后子进程退出均重启，包括退出码 0。存活不足 10 秒时，等待从基值的两倍开始逐步加倍，最多加倍 10 次，并受上限约束。存活达到 10 秒后重置为基值。`--restart-delay` 默认 1000 毫秒，`--max-delay` 默认 30000 毫秒且不得小于基值。
- 停止监管使用 `--stop` 或向监管进程发送 SIGINT / SIGTERM。监管者停止重启并转发信号，5 秒未退出则结束子进程。内置角色与监管者的 IPC 断开时退出。
- 后台日志持续追加，没有内建轮转。长期运行时交给宿主日志服务管理，或采用适用于持续打开文件描述符的外部轮转方式。检查可用磁盘、证书期限、设备在线和映射状态。仅重命名日志文件不会让在运行的进程重新打开路径。

## 应用与连通性检查

**固定 TCP**：应用直接连接本地入口，不要使用代理选项或发送代理握手。若目标是 HTTP 测试服务，按[固定 TCP 映射](port-mapping.md#固定-tcp-映射)核对响应与目标日志。客户端本地连接成功不表示出口已拨通；建链失败时入口关闭连接，不写入协议错误行。

**代理**：下面用 `P` 表示入口应用代理。端口映射示例将它设为 `127.0.0.1:40513`。使用已知响应的目标，关闭 curl 的直连例外，分别验证域名 SOCKS5、普通 HTTP 和 CONNECT。

```bash
P=127.0.0.1:57724
curl --noproxy "" -fsS --max-time 75 --socks5-hostname "$P" https://example.com/
curl --noproxy "" -fsS --max-time 75 -x "http://$P" http://example.com/
curl --noproxy "" -fsS --max-time 75 -x "http://$P" https://example.com/
```

在应用内选择 SOCKS5 并启用代理端域名解析，或设 HTTP 和 HTTPS 代理为同一个本地地址。支持环境变量的命令行程序可在单条命令前使用 `https_proxy="socks5h://$P"` 或 `http_proxy="http://$P"`。SOCKS5h 将名称交给双渡，不强制目标走出口。开启分流时，检查出口路径应使用明确的代理规则，同时核对出口目标日志与应用的预期响应。确认直连时可用可控的目标查看其收到的实际连接来源。仅凭入口监听或响应状态码不能区分两条路径。

## 切换转发方式

在 Mac 控制台中，为同一出口添加不同转发方式的线路，再从线路列表或菜单栏切换。以下步骤用于命令行入口。

1. 确认出口进程的实际监听地址、证书身份和凭据。如果两个工具均可转到这个地址，可保持同一服务端持续运行。否则先按所选指南协调出口监听与目标端口。
2. 按 [Cloudflare 指南](cloudflare.md)或[映射指南](port-mapping.md)启用所选转发。两者不要求同时运行。若本地端口冲突，先停止专属转发或选择其他空闲端口。
3. 把客户端 `--server` 或 `TUNNEL_SERVER` 改为所选工具的本地 TCP 端口。示例分别为 `127.0.0.1:57725` 和 `127.0.0.1:40512`。只有实际证书身份或信任根变化时才改相应 TLS 选项。
4. 保持入口模式和监听端口即可沿用应用设置。若更换入口地址，同步修改应用。重启客户端，按入口模式检查业务访问，再停用不需要的专属转发。切换会中断在途连接。单线路命令行客户端不会自动切换转发器。

## 日志与排障

前台读终端输出，后台用快捷脚本的 `logs` 或宿主管理器。日志时间为 UTC 的 ISO 8601 格式。来源为当前 TCP 对端，经过转发后常为本机地址。箭头后为应用目标，IPv6 目标用方括号表示。下表给出诊断顺序。

| 观察 | 含义和操作 |
| --- | --- |
| 启动错误或无监听 | 查 Node 范围、配置加载顺序、文件路径、端口占用。角色启动失败会非零退出 |
| 转发地址指向本地监听端口、`ERR_SELF` | 检查 `--server` 是否指回入口，尤其注意同端口、DNS 别名和通配监听。固定入口会在接入时立即拨号，不能把自己的入口当作转发端口 |
| `拒绝 [OPEN]`、结果码 `0x02` | 对照服务端 `--allow-target` 与实际请求的主机、端口。固定入口检查 `--target`，而不是 `--server` |
| `[daemon]`、`pid=`、`child=` | 监管者与子进程标识。子进程退出记录含 code、signal、存活时间，重启记录含等待毫秒数、累计次数 |
| `失败 [SOCKS5/TCP/TLS]` 等 | 方括号包含协议和失败阶段。先检查转发器入口和 TCP 类型路由，再核对证书链、身份、时间及 ALPN。AUTH 检查两端凭据，OPEN/RESULT 检查出口拨号 |
| `握手失败 [TLS]`、`[AUTH]`、`[OPEN]` | 服务端按阶段在 10 秒窗口聚合总数、超时数、最近一次错误。仅连接端口的健康探测也可能触发。聚合行不能定位中间哪个网络节点失败 |
| `session connected`、`next attempt in` | 来自受管 UU 组件的会话或重连状态，不是目标请求结果。核对[线路状态](../../docs/transports.md#状态和恢复)和 [macOS 诊断](../../docs/macos.md#观察与排障) |
| `隧道`、`隧道 [HTTP]` 等 | 表示目标 TCP 接通或代理开始转发。入口的此类文本不证明请求已走出口或业务已结束，须核对实际路径与目标记录 |
| `ERR_TUNNEL_CAPABILITY`、`ERR_TUN_DEVICE` | 区分仅支持 TCP 的旧出口、新出口未开启相应能力与 Linux 接口分配失败。检查版本、UDP/IP 开关、接口占用及权限 |
| SOCKS5 非零 REP、HTTP 400 / 502 / 504 | 查[结果码](architecture.md#目标与结果)。400 表示本地 HTTP 输入问题。建链超时或普通请求无进展可返回 504。其他网关故障包括已建隧道失联可返回 502。响应已开始时可能直接重置连接 |
| `中断`、`转发中断`、`请求无进展` | 区分隧道收不到对端数据、TCP 写入积压、半关闭后无数据、普通 HTTP 无进展或等待 TLS 关闭。检查两端日志、应用读写和目标状态，确认新请求能否成功 |
| `连接数已达上限` | 10 秒内拒绝的连接数。检查未完成握手和停滞连接、系统文件描述符和转发器状态 |
| `日志输出恢复` | 输出管道背压期间跳过的日志条数。管道断开时进程停止向该输出写日志，代理继续运行 |

时间对应只提供排障线索。网络切换后若既有 TCP 连接已失败，应在外部连通恢复后用新的应用连接检查。不要以关闭证书验证、重复提交有副作用的请求或重启无关进程来掩盖问题。
