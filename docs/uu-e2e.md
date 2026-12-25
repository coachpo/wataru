# UU 传输与四进程验收

本记录核对桌面监管、双端 UU、内核和真实 cloudflared 之间的边界。变更旧主机来源、拨号入口、目标限制或故障切换时，按影响选择下方四进程和双线路场景。内置主控连接官方 macOS 被控端、排查开流确认及本机官方程序退出后的结果，见[单独的现场记录](../transports/uu/docs/official-macos.md)。

- **最近通过提交**：`af58a9ad05adc5241d2f2c5fe67d0d81a79b5e5a`。2026-12-25 UTC，Colima 虚拟机中的原生 Linux arm64 容器，`--network none`，Rust 1.100.1，Python 3.11.2。
- 使用回环应用描述、公开测试证书、每次新建的合成账号服务、WSS 房间及可选 TURN。没有读取用户账号或使用远端控制服务。UU 组件的源码与上次验收相同，独立双端与负载数据见 [UU 单元记录](../transports/uu/docs/transport-e2e.md#构件依据)。

## 一次跑完 UU 与内核互通

先按[UU 环境说明](../transports/uu/docs/testing.md)准备依赖和目标三元组。下列命令从 TwinFerry 根目录执行。历史提取单独核对[无标签克隆](history-e2e.md#无标签克隆和原版主机)，旧版位置或数据流变化再重跑四进程。

使用包含本仓库完整 Git 历史的副本，不需要单独的历史标签或原仓库。容器内另需 Git、Bash、`ps`、`kill` 和 Python 3.11+。无外网实验容器另加 `--sysctl net.ipv4.tcp_wmem="4096 16384 65536"` 以运行冻结测试。准备时要预取当前 UU、内核和旧提交三份锁文件的依赖：

```sh
target=$(rustc -vV | sed -n 's/^host: //p')
cargo fetch --locked --manifest-path transports/uu/Cargo.toml --target "$target"
cargo fetch --locked --manifest-path core/Cargo.toml --target "$target"
mkdir /tmp/legacy-uu
bin/test-integration --archive-legacy-host | tar xf - -C /tmp/legacy-uu
cargo fetch --locked --manifest-path /tmp/legacy-uu/Cargo.toml --target "$target"
# 以下在离线容器内执行
bin/test-integration
```

[bin/test-integration](../bin/test-integration) 核对 v0.1.0 原提交 `f0147e55583e8eca0d2e586cca447f2c0a88c9b1` 可从 HEAD 到达，在不同目录构建当前和旧版主机；从当前源码构建主控端、TURN fixture、内核和测试对端。若构建和测试分成两个容器，用 `--binaries DIR` 提供已独立构建的回环程序：`DIR/uu-client`、`DIR/relay-fixture`、`DIR/current/uu-host`、`DIR/released/uu-host`、`DIR/twinferry-core`、`DIR/twinferry-lab`。此时不读取 Git，不运行 Cargo，由准备阶段核对基线。输出中的 SHA-256 区分同为 0.1.0 的两版主机。

每组独立运行。任一检查失败都会保留原始输出，其他检查继续；最后列出失败项并返回非零状态。旧主机在目标停读时存在[上传窗口限制](../transports/uu/docs/transport-contract.md#twinferry-可选的上传流控)，不可用重跑的成功结果覆盖观察到的失败。

默认分别运行两版主机的登录、直连和 TURN（UDP、TCP、TLS）流量、远距、故障、冻结及下述四进程检查。容器应保留 Docker 缺省的 `ip6-localhost`、`ip6-loopback` 两个回环名称，支持 IPv6 回环。业务 UDP 测试不要求网络管理权限。验证实际 Linux TUN 时**仅在独立 Linux 网络命名空间**使用 `--network none --cap-add NET_ADMIN --device /dev/net/tun:/dev/net/tun:rw --sysctl net.ipv4.ip_forward=1 --sysctl net.ipv6.conf.all.forwarding=1`，保留上面的发送缓冲参数，再执行：

```sh
cc -std=c11 -O2 -Wall -Wextra -Werror networking/packet/linux/tun.c -o /tmp/twinferry-tun
bin/test-integration --tun-helper /tmp/twinferry-tun
```

增加 `--quic` 时还需 `iproute2` 和安装了 [QUIC 测试依赖](../tests/network/quic-requirements.txt) 的 Python 3.11+。用 [真实 QUIC 双端](../tests/network/quic.py)分别跑 UDP/IPv4 与 UDP/IPv6；同时给定 `--tun-helper` 时再经两端 Linux TUN 跑双栈 TCP 和 QUIC。每组都比较 UU 自身的双向字节增量，不能把本机绕开映射的回显记为成功。

## 单跑四进程

按[单元互通说明](../transports/uu/docs/transport-e2e.md#uu-client-与主机互通)准备主控、独立新旧主机与中继夹具，在 `transports/uu/` 目录执行。给 `HOST` 分别指定原版和当前主机的绝对路径，各运行一次。

[four_process.py](../transports/uu/tests/four_process.py) 通过控制适配器启动入口和组件，另行启动内核出口，验证 TLS、认证、四种入口方式、出口目标限制、故障恢复和停止清理。`packets` 复用合成账号登录和真实 UU 映射，由 `twinferry-lab` 经内核的数据报会话双向转发 UDP；带 `--tun-helper` 时还要求 Linux 内核通过虚拟接口回复 ICMPv4 和 ICMPv6，校验载荷、校验和、MTU 和释放。TURN 的协议不代表用户数据报协议。

`managed` 使用桌面控制的多线路配置，在同一 TLS 身份下启动两个独立的出口进程，使 UU 和备用 TCP 路径可区分。通过 `/proc/net/tcp{,6}` 与进程持有的 socket 对照规则说明，核对同一 IPv6 地址的域名分流、HTTP 503、响应截断、UU 中断、组件崩溃重启、网络策略切换、固定 TCP 的出口回环语义、锁定和在途请求不重放。此组只在 Linux 执行。备用 TCP 并不代替 Cloudflare 实际联调。

`packets` 还分别触发直接销毁和取消信号，验证 v7 取消通知在 UU 不传播 TCP 半关闭时也能回收映射和可选的真实 TUN。正常结束仍走有序关闭。

```sh
for group in proxy recovery packets managed; do
  python3 -IB tests/four_process.py $group --host "$HOST" --client target/release/uu-client \
    --relay target/release/examples/relay-fixture --core "$CORE" --peer "$LAB" --route direct
done
```

`CORE` 与 `LAB` 是发行构建的 `twinferry-core` 和 `twinferry-lab`。

## UU 与官方 cloudflared 同时运行

[dual.py](../transports/uu/tests/dual.py) 将真实 `uu-client` 和官方 `cloudflared access tcp` 置于同一个桌面监管进程下。UU 账号、信令、可选 TURN 与 Cloudflare WSS 边缘均为回环测试服务。两条线路共用同一出口身份，但分别连接两个出口进程，以目标 socket 的实际归属核对选择结果。[独立的扩展实现](../tests/support/bridge.py)在 Linux 上代替系统 packetFlow，检查单一 IP 会话切换、实际 TUN、双栈回包和资源释放，不代表 Apple 系统已经接管。

按[集成工作流](../.github/workflows/integration.yml)最后一个步骤，从仓库根执行。在单独的 `--network none` 容器里，用 `--dns 127.0.0.1 --add-host edge.twinferry.test:127.0.0.1` 固定测试解析和合成边缘，避免物理 DNS 地址随环境改变而影响排除路由断言。启用上文 TUN 所需的能力与双栈转发。只在该临时容器的 `/etc/ssl/certs/twinferry-edge.pem` 放入工作流生成的测试证书，密钥在 `/tmp/edge.key`；不要更改宿主机信任。使用锁定的 `/helpers/cloudflared`，将回环程序目录只读挂载到 `/bin-test`，编译 TUN helper 后运行：

```sh
python3 -IB transports/uu/tests/dual.py --client /bin-test/uu-client \
  --host /bin-test/current/uu-host --relay /bin-test/relay-fixture --core /bin-test/twinferry-core \
  --route direct --cloudflared /helpers/cloudflared --tun-helper /tmp/twinferry-tun \
  --edge-certificate /etc/ssl/certs/twinferry-edge.pem --edge-key /tmp/edge.key
```

用另一个同样隔离的容器把 `current` 改成 `released`、`--route direct` 改成 `--route tls`，核对旧主机的 TURN/TLS 路径。此处未接入线上 Access 或 Connector。

## 旧主机的上传窗口

旧主机没有逐流上传背压。目标停读且发送缓冲较小时，TURN/UDP 通路上的 TCP 业务上传可能在主机一侧以 `overflow` 失败，请求明确失败而不重放。2026-12-24 的开发记录首次在 37/38 中观察到这一项，主控端增加对旧主机的发送队列控制后同样条件通过。新旧主机标称版本均为 0.1.0，须按协商能力区分；要获得可靠的上传背压，需要同时升级主控和主机。原始反例见[上传压力记录](../transports/uu/docs/legacy-upload-e2e.md)。

## 原生 arm64 集成结果

`bin/test-integration --binaries … --tun-helper … --quic` **40/40 通过，退出 0**。v0.1.0 旧主机与当前主机各 20 组：10 组 UU 双端场景（登录、过期、协商、四种路径的传输、远距、故障、冻结）和 10 组四进程场景（受管线路一次，三种路径各跑代理、恢复、数据包）。

有两次失败没有查明原因，也没有再现。同样的 UU 组件与内核套件的编译同时运行时，旧主机的两组 UU 双端传输（TURN 的 UDP、TCP 路径）在 8 路 4 MiB 回显中超时，它们不经过内核。内核的一个较早构建在当前主机的 TURN/TLS 路径上，`proxy` 的 40 路并发中有连接被复位；此后同一场景另跑 31 次，连同完整矩阵都没有再出现。

六组 `packets` 合计 24 组 QUIC 和 12 组 IP 内 TCP，每组单向 262,150 字节。每格是 P2P、TURN/UDP、TURN/TLS 各跑 IPv4 和 IPv6 的 6 个样本范围，运行期间另有长测占用少量 CPU。

| 主机 | UDP 中的 QUIC ms | IP 中的 QUIC ms | IP 中的 TCP ms |
|---|---|---|---|
| 旧 | 353–645 | 352–1163 | 59–230 |
| 当前 | 330–493 | 311–539 | 49–111 |

- 受管线路 `four_process.py managed` 在当前、旧版主机上分别通过。两个名称指向同一 IPv6 回环地址；用 `/proc/net/tcp6` 与实际进程持有的 socket 对照，确认强制直连由本地入口拨号，强制代理由指定的 Linux 出口进程拨号。HTTP 503 不改线，已收到部分响应时由目标提前关闭会复位应用连接、记录 `ERR_INCOMPLETE_RESPONSE` 且不重放。
- 主机退出后新请求走同一 TLS 身份的备用 TCP；主机恢复后首选 UU。强制结束 `uu-client` 后本地端口与 runID 不变，替换期间备用 TCP 继续服务。锁定失效的 UU 不回落直连或备用。注入网络标识变化后重选线路策略；全局直连下的固定 TCP 回环目标仍由 Linux 出口拨号。备用 TCP 不是 Cloudflare 服务。

## 真实双组件、离线双线路

[双线路检查](../transports/uu/tests/dual.py) **2/2 通过**：当前主机走 P2P，旧主机走 TURN/TLS，分别观察到 7、9 次本地 WSS 升级。cloudflared 为[锁定的官方 2026.12.2](../packaging/runtime/lock.json)。合成边缘只在独立容器的 `edge.twinferry.test:443` 监听，测试证书不进入宿主信任。

- TCP：UU 主机退出后新连接命中 Cloudflare；仅中断 WSS 边缘、保留 cloudflared 监听时，新连接命中 UU。两条正在传输的请求都明确失败，目标仅各收到一次。双线路不可用时拒绝强制代理；仅 Cloudflare 可用时，锁定离线 UU 仍然拒绝。恢复后按策略选路。控制台所报线路与实际目标 socket 的进程归属相符，切换期间入口运行代次、PID、监听端口和两辅助程序 PID 未变。
- IP：经本机桥建立的三条会话依次走 UU、Cloudflare、UU。核对实际持有 TUN 的 helper 是对应出口进程的子进程。每次故障确认旧连接、helper 及独占 Linux TUN 释放才重建。UU 恢复不强迁现有 Cloudflare 会话。每次建立会话时观察到 5,440 个排除前缀，含回环地址；网络标识变化后仍可收发。停止后辅助程序及 WSS 连接释放。
- 此检查的包源为脚本，不安装 Mac 路由。云端 WSS 边缘和连接器由测试程序代替，不代表真实 Access 账号、Cloudflare 网络或公网 UU 控制面验证。单独经 cloudflared 的收发见[受控网络](network-e2e.md#cloudflare-离线互通)。

实测属于真实组件离线互通，不是跨地区 UU 或 Cloudflare、Apple Packet Tunnel、官方 Mac 客户端、新签名安装包验收。真实 UU 扫码、设备占用、运营商路径和跨网络恢复仍需单独授权与用户参与；[合仓前记录](../transports/uu/docs/legacy-e2e.md)仅用于追溯。
