# UU 传输与四进程验收 · 2026-12-24

本页记录自建主机及合成控制面的验收。内置主控连接官方 macOS 被控端、排查开流确认及本机官方程序退出后的结果，见[单独的现场记录](../transports/uu/docs/official-macos.md)。

## 环境和样本

测试在 OrbStack 的独立原生 Linux arm64 容器（`--network none`）中运行。Rust 1.100.1，Node.js 26.15.1 LTS，Python 3.11.2；Chromium 独立检查用 Playwright 镜像中的 Python 3.12.3。源码来自 Git 归档及本次工作区的运行文件副本，设置隔离的 HOME、XDG 与 TUNNEL 状态目录。依赖按 Cargo.lock 校验后离线构建。使用回环应用描述、公开测试证书、每次新建的合成账号服务、WSS 房间及可选 TURN。没有读取用户账号或使用远端控制服务。

四进程与双线路复验使用 `/opt/node26/bin/node`（`v26.15.1 Lithium arm64`，SHA-256 `62ef2e996f2243b00e542354359321a1fad6325906847ae49f6df1db3c2b5f5b`）。旧运行时上的开发记录单列，不计入现行内核验收；Rust 组件的单项检查和长测不启动 Node.js。

本记录核对桌面监管、双端 UU、内核和真实 cloudflared 之间的边界。变更旧主机来源、拨号入口、目标限制或故障切换时，按影响选择下方四进程和双线路场景。工作树样本的构件摘要、独立双端与负载数据见[UU 单元记录](../transports/uu/docs/transport-e2e.md#构件依据)。不从入库提交倒推验收通过的提交。

## 一次跑完 UU 与内核互通

先按[UU 环境说明](../transports/uu/docs/testing.md)准备依赖和目标三元组。下列命令从 TwinFerry 根目录执行。历史提取单独核对[无标签克隆](history-e2e.md#无标签克隆和原版主机)，旧版位置或数据流变化再重跑四进程。

使用包含本仓库完整 Git 历史的副本，不需要单独的历史标签或原仓库。容器内另需 Git、Bash、`ps`、`kill` 和 Node.js 26.15.1 LTS。将运行时的 `bin` 放在 PATH 首位；四进程与双线路检查按解析后的绝对路径启动，并报告路径和版本。无外网实验容器另加 `--sysctl net.ipv4.tcp_wmem="4096 16384 65536"` 以运行冻结测试。准备时还要为旧提交预取锁文件依赖：

```sh
target=$(rustc -vV | sed -n 's/^host: //p')
mkdir /tmp/legacy-uu
bin/test-integration --archive-legacy-host | tar xf - -C /tmp/legacy-uu
cargo fetch --locked --manifest-path /tmp/legacy-uu/Cargo.toml --target "$target"
# 以下在离线容器内执行
bin/test-integration
```

[bin/test-integration](../bin/test-integration) 核对 v0.1.0 原提交 `f0147e55583e8eca0d2e586cca447f2c0a88c9b1` 可从 HEAD 到达，在不同目录构建当前和旧版主机；从当前源码构建主控端与 TURN fixture。若构建和测试分成两个容器，用 `--binaries DIR` 提供已独立构建的回环应用：`DIR/uu-client`、`DIR/relay-fixture`、`DIR/current/uu-host`、`DIR/released/uu-host`。此时不读取 Git，不运行 Cargo，由准备阶段核对基线。输出中的 SHA-256 区分同为 0.1.0 的两版主机。

每组独立运行。任一检查失败都会保留原始输出，其他检查继续；最后列出失败项并返回非零状态。旧主机在目标停读时存在[上传窗口限制](../transports/uu/docs/transport-contract.md#twinferry-可选的上传流控)，不可用重跑的成功结果覆盖观察到的失败。

默认分别运行两版主机的登录、直连和 TURN（UDP、TCP、TLS）流量、远距、故障、冻结及下述四进程检查。容器应保留 Docker 缺省的 `ip6-localhost`、`ip6-loopback` 两个回环名称，支持 IPv6 回环。业务 UDP 测试不要求网络管理权限。验证实际 Linux TUN 时**仅在独立 Linux 网络命名空间**使用 `--network none --cap-add NET_ADMIN --device /dev/net/tun:/dev/net/tun:rw --sysctl net.ipv4.ip_forward=1 --sysctl net.ipv6.conf.all.forwarding=1`，保留上面的发送缓冲参数，再执行：

```sh
cc -std=c11 -O2 -Wall -Wextra -Werror networking/packet/linux/tun.c -o /tmp/twinferry-tun
bin/test-integration --tun-helper /tmp/twinferry-tun
```

增加 `--quic` 时还需 `iproute2` 和安装了 [QUIC 测试依赖](../tests/network/quic-requirements.txt) 的 Python 3.11+。用 [真实 QUIC 双端](../tests/network/quic.py)分别跑 UDP/IPv4 与 UDP/IPv6；同时给定 `--tun-helper` 时再经两端 Linux TUN 跑双栈 TCP 和 QUIC。每组都比较 UU 自身的双向字节增量，不能把本机绕开映射的回显记为成功。

## 单跑四进程

按[单元互通说明](../transports/uu/docs/transport-e2e.md#uu-client-与主机互通)准备主控、独立新旧主机与中继夹具，在 `transports/uu/` 目录执行。给 `HOST` 分别指定原版和当前主机的绝对路径，各运行一次。

[four_process.py](../transports/uu/tests/four_process.py) 自动从本仓库读取 `core/`、公共测试证书和运行模块。TCP 通过桌面接口启动两端，验证 TLS、认证、四种入口方式、出口目标限制、故障恢复和停止清理。`packets` 复用合成账号登录和真实 UU 映射，经内核的 `openPacket` 与 `server.js` 双向转发 UDP；带 `--tun-helper` 时还要求 Linux 内核通过虚拟接口回复 ICMPv4 和 ICMPv6，校验载荷、校验和、MTU 和释放。TURN 的协议不代表用户数据报协议。

`managed` 使用桌面控制的多线路配置，在同一 TLS 身份下启动两个独立的出口进程，使 UU 和备用 TCP 路径可区分。通过 `/proc/net/tcp{,6}` 与进程持有的 socket 对照规则说明，核对同一 IPv6 地址的域名分流、HTTP 503、响应截断、UU 中断、组件崩溃重启、网络策略切换、固定 TCP 的出口回环语义、锁定和在途请求不重放。此组只在 Linux 执行。备用 TCP 并不代替 Cloudflare 实际联调。

`packets` 还分别触发 `destroy()` 和取消信号，验证 v7 取消通知在 UU 不传播 TCP 半关闭时也能回收映射和可选的真实 TUN。正常结束仍走有序关闭。

```sh
for group in proxy recovery packets managed; do
  python3 -IB tests/four_process.py $group --host "$HOST" --client target/release/uu-client \
    --relay target/release/examples/relay-fixture --route direct
done
```

## UU 与官方 cloudflared 同时运行

[dual.py](../transports/uu/tests/dual.py) 将真实 `uu-client` 和官方 `cloudflared access tcp` 置于同一个桌面监管进程下。UU 账号、信令、可选 TURN 与 Cloudflare WSS 边缘均为回环测试服务。两条线路共用同一出口身份，但分别连接两个 `server.js`，以目标 socket 的实际归属核对选择结果。[控制桥驱动](../transports/uu/tests/dual-peer.js) 在 Linux 上代替系统 packetFlow，检查单一 IP 会话切换、实际 TUN、双栈回包和资源释放，不代表 Apple 系统已经接管。

按[集成工作流](../.github/workflows/integration.yml)最后一个步骤，从仓库根执行。在单独的 `--network none` 容器里，用 `--dns 127.0.0.1 --add-host edge.twinferry.test:127.0.0.1` 固定测试解析和合成边缘，避免物理 DNS 地址随环境改变而影响排除路由断言。启用上文 TUN 所需的能力与双栈转发。只在该临时容器的 `/etc/ssl/certs/twinferry-edge.pem` 放入工作流生成的测试证书，密钥在 `/tmp/edge.key`；不要更改宿主机信任。使用锁定的 `/helpers/cloudflared`，将回环程序目录只读挂载到 `/bin-test`，编译 TUN helper 后运行：

```sh
python3 -IB transports/uu/tests/dual.py --client /bin-test/uu-client \
  --host /bin-test/current/uu-host --relay /bin-test/relay-fixture --route direct \
  --cloudflared /helpers/cloudflared --tun-helper /tmp/twinferry-tun
```

用另一个同样隔离的容器把 `current` 改成 `released`、`--route direct` 改成 `--route tls`，核对旧主机的 TURN/TLS 路径。此处未接入线上 Access 或 Connector。

## 开发阶段的小缓冲失败

历史开发记录（Node.js v24.24.0）：首轮完整 `bin/test-integration --tun-helper /tmp/twinferry-tun --quic` 从历史标签独立编译旧主机，**37/38**。新主机 19/19 通过，旧主机 18/19，唯一失败是 TURN/UDP 通路上的 TCP 业务上传。增补异常帧回收、令牌过期和截断响应验证后，用 `--binaries` 重跑，**39/40**，同一项失败。两次脚本均返回非零，未跳过其余检查。增加旧主机发送队列控制后，同样条件下复测 **40/40**。首轮实际失败输出：

```text
AssertionError: upload: reply=b'', target=None, viewer={'active': 0, 'bytes_received': 65011717, 'bytes_sent': 44071162, 'connecting': 0, 'credited': 0, 'draining': 1, 'failed': 0, 'last_failure': None, 'opened': 12, 'unconfirmed_bytes': 0}, host={'active': 0, 'bytes_received': 43567354, 'bytes_sent': 65011717, 'connecting': 0, 'draining': 0, 'failed': 1, 'last_failure': 'overflow', 'opened': 12}
FAILED /lab/final-build/legacy/release/uu-host: client traffic --route udp
```

## 原生 arm64 集成复验

执行 [bin/test-integration](../bin/test-integration) `--binaries /lab/test-bdp --tun-helper ./twinferry-tun --quic`，**40/40 通过，退出状态 0**。旧主机、新主机各 20/20。每台包含 10 组 Rust 双端场景（登录、过期、相应的协商验证、四种路径的传输、远程时延、故障、冻结）和 10 组四进程场景（一次受管线路和三种路径各跑代理、恢复、数据包）。20 次四进程运行均报告 `/opt/node26/bin/node v26.15.1`。之后仅收窄内核允许的运行时范围，再次运行新主机 `managed`，10.1 秒通过。编译所用的 Cargo 清单、锁文件与全部 crate 对照最终源码一致。

六组 `packets` 合计 24 组 QUIC、12 组 TCP-over-IP。每格是 P2P、TURN/UDP、TURN/TLS 各跑 IPv4 和 IPv6 得出的 6 个样本范围。CPU 为 `quic.js` 这一 Node 进程的累计时间；IP 模式包含同一次调用中的 TCP 与 QUIC，不含 Python、UU、出口或 TUN helper。

| 主机 | UDP 中的 QUIC ms | IP 中的 QUIC ms | IP 中的 TCP ms | 客户端 CPU（UDP / IP）ms |
|---|---|---|---|---|
| 旧 | 183–257 | 174–261 | 22–57 | 11–26 / 12–36 |
| 新 | 162–184 | 157–179 | 16–18 | 9–14 / 10–17 |

## 受管线路

- 受管线路 `four_process.py managed` 在当前、旧版主机上分别通过。两个名称指向同一 IPv6 回环地址；用 `/proc/net/tcp6` 与实际进程持有的 socket 对照，确认强制直连由本地入口拨号，强制代理由指定的 Linux 出口进程拨号。HTTP 503 不改线，已收到部分响应时由目标提前关闭会复位应用连接、记录 `ERR_INCOMPLETE_RESPONSE` 且不重放。
- 主机退出后新请求走同一 TLS 身份的备用 TCP；主机恢复后首选 UU。强制结束 `uu-client` 后本地端口与 runID 不变，替换期间备用 TCP 继续服务。锁定失效的 UU 不回落直连或备用。注入网络标识变化后重选线路策略；全局直连下的固定 TCP 回环目标仍由 Linux 出口拨号。备用 TCP 不是 Cloudflare 服务。
- 双栈 UDP 从零长度到 32,769 字节，真实 Linux TUN 的 ICMPv4/ICMPv6 各满 MTU 1280 字节，验证双向回包、会话有序结束、取消及设备释放。真实 aioquic 在同一映射上校验每个协议和地址族 262,150 字节的双向载荷，检查 UU 自身字节增量。IP 路径使用两端真实 Linux TUN，并另跑内层 TCP；与 [Linux 数据面](linux-tun-e2e.md)及[受控网络](network-e2e.md)的检查互补。

## 真实双组件、离线双线路

[双线路检查](../transports/uu/tests/dual.py)在原生 Linux arm64、Node.js 26.15.1 上复验 **2/2 通过**。当前主机 P2P、旧主机 TURN/TLS 分别观察到 7、9 次本地 WSS 升级。重新离线构建的两版主机、主控端与 relay-fixture 均与上文最终矩阵的 SHA-256 一致。另从校验过的 Linux arm64 统一出口包提取官方 cloudflared 2026.12.2（SHA-256 `4dcab96c353485a9b7f3919c2762f2875560553469460c821a696b6f16e2d947`）和 twinferry-tun（`f23e272d74b836fc5b685520178253afc53c76e5c3ac1ea16e59033a763d109a`）。合成边缘只在独立容器的 `edge.twinferry.test:443` 监听，测试证书不进入宿主信任。

- TCP：UU 主机退出后新连接命中 Cloudflare；仅中断 WSS 边缘、保留 cloudflared 监听时，新连接命中 UU。两条正在传输的请求都明确失败，目标仅各收到一次。双线路不可用时拒绝强制代理；仅 Cloudflare 可用时，锁定离线 UU 仍然拒绝。恢复后按策略选路。控制台所报线路与实际目标 socket 的进程归属相符，切换期间入口运行代次、PID、监听端口和两辅助程序 PID 未变。
- 本地控制桥：[测试客户端](../core/test/fixtures/bridge.js)要求 TLS 1.3、ALPN `twinferry/local-2` 和 `TLS_CHACHA20_POLY1305_SHA256`。通过证书验证并逐字节比对本代叶证书后，发送 32 字节令牌，收到成功应答才发 IP 请求。检查事件记录不包含桥证书或令牌。
- IP：经控制桥建立的三条会话依次走 UU、Cloudflare、UU。核对实际持有 TUN 的 helper 是对应出口进程的子进程。每次故障确认旧连接、helper 及独占 Linux TUN 释放才重建。UU 恢复不强迁现有 Cloudflare 会话。每组分别收发 12,800 字节，含 5 轮 IPv4/IPv6 各 1280 字节的 ICMP 校验。每次建立会话时观察到 5,440 个排除前缀，含回环地址；网络标识变化后仍可收发。停止后辅助程序及 WSS 连接释放。
- 此检查的包源为脚本，不安装 Mac 路由。云端 WSS 边缘和连接器由测试程序代替，不代表真实 Access 账号、Cloudflare 网络或公网 UU 控制面验证。
- 单独复验 [cloudflare-edge.js](../core/test/fixtures/cloudflare-edge.js) 原入口，9 条会话完成并释放。TCP 262,144 字节；双栈 UDP 长度分别覆盖 0、1、1,200、16,384、32,000 字节。QUIC 和内层 TCP 每组各用四条并发流，每方向合计 262,150 字节。IPv4 / IPv6 单次耗时：QUIC 经 UDP 198 / 235 ms，经 IP 246 / 277 ms，TCP 经 IP 25 / 16 ms。

## 复现及边界

如需完整复验，请按上面的隔离条件准备主机和网络空间，回到仓库根执行：

```sh
bin/test-uu
cc -std=c11 -O2 -Wall -Wextra -Werror networking/packet/linux/tun.c -o /tmp/twinferry-tun
bin/test-integration --tun-helper /tmp/twinferry-tun --quic
```

实测属于真实组件离线互通，不是跨地区 UU 或 Cloudflare、Apple Packet Tunnel、官方 Mac 客户端、新签名安装包验收。真实 UU 扫码、设备占用、运营商路径和跨网络恢复仍需单独授权与用户参与；[合仓前记录](../transports/uu/docs/legacy-e2e.md)仅用于追溯。
