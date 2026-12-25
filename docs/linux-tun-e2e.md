# Linux IP 出口验收 · 2026-12-24 UTC

涉及封装、设备权限、生命周期或 NAT 的变更，应核对真实内核回程和退出状态；只有模拟帧的测试不覆盖这些条件。 这是工作树或构件记录，未标记为整库提交通过。

本轮只使用 OrbStack 原生 Linux arm64，内核 `7.2.12-orbstack-00394-gbecdd6130068`，Node.js 26.15.1 LTS、Python 3.11.2、GCC 12.2、iproute2 6.1.0、nftables 1.0.6。测试使用源码副本、公开测试身份、隔离的 HOME / XDG / TUNNEL 状态目录，不接入真实 UU、Cloudflare 或公网目标。

## Linux 内核与协议

[功能实验](../tests/network/linux-tun.py)使用 `--network none`、`--cap-add NET_ADMIN`、`--device /dev/net/tun:/dev/net/tun:rw`，仅在容器内启用双栈转发。入口分别使用[直接 v7 客户端](../tests/network/linux-client.js)和[受管入口](../tests/network/managed-tun.js)。受管入口使用真实监管者、worker、控制桥和 TLS 出口；由脚本提供 IP 包，不是 macOS 的 `packetFlow`。

- **受管入口**：[测试客户端](../core/test/fixtures/bridge.js)通过 TLS 1.3 协商 `twinferry/local-2`，将回环桥提供的自签叶证书与本代托管的证书逐字节比对，再发送独立的 32 字节令牌，收到成功应答后才请求 IP 或路由订阅。到 Linux 出口则使用独立认证的 `twinferry/7`。核对双栈路由排除项、隧道 DNS 例外、切网时的订阅更新，以及锁定至不可用线路时关闭原 IP 会话、拒绝另走备用线路。
- **权限**：Node 进程及 helper 以 UID/GID 65534 运行，只有 [helper](../networking/packet/linux/tun.c) 被授予文件能力。未授权的副本执行 `--check` 报 `missing effective CAP_NET_ADMIN`，有权限的副本成功。监听 RTMGRP_LINK 未见预检创建设备；独立容器关闭 IPv6 转发时预检也失败。就绪后核对 helper 的 CapEff、CapPrm、CapAmb 均为 0、NoNewPrivs 为 1。
- **认证与会话**：错误凭据、能力探测不会留下虚拟接口。已授权 IP OPEN 协商 MTU 1500 → 1280；尝试并发建立第二条会话被拒绝，原会话仍可收发。正常关闭、取消、直接强杀 helper 和强杀其父出口后，接口及双栈路由均回收；新连接再次成功。
- **首包和边界**：仅等待地址配置 ACK 时曾在 50 次建链中丢失 5 个 IPv6 首包。等待对应接口的 IPv6 local 路由通知后，100 次快速建链的满 MTU IPv6 首包全部回显。两种入口均校验 IPv4 / IPv6 的 1280 字节 ICMP、逆序分片后由内核重组的 1800 字节 UDP 载荷。残帧、超长、错误源地址、非法 MTU 必须失败。
- **回程**：第二个真实 TUN `wanlab` 充当隔离的出网口。抓取经过 [nftables 规则](../networking/packet/linux/tun-network) 的 IPv4 / IPv6 UDP，核对源地址转换、目的地址、端口、校验和与随机载荷。向此接口注入反向应答后，在入口核对恢复后的虚拟地址及全部数据。两种入口用不同的源端口避免复用旧 conntrack 映射。重载防火墙后可重装已消失的专用表；与外部同名或规则已被他人改动时不得覆盖或删除。单独以仅有 NET_ADMIN 的能力集和 NoNewPrivileges 执行 up / status / down 成功。
- **背压与退出**：MTU 9000 下，阻塞下行时反向 UDP 仍能送达。独立复现输出管道容量 4096、满 MTU 回包已开始写出时关闭 stdin：旧实现 IPv4、IPv6 都以 0 退出，却仅输出 4096 字节，前缀声明 9000；修复后均交付 9002 字节（含前缀）。持续测试用小发送缓冲的 socketpair，避免依赖不同架构的页大小；同一测试在修复前的 helper 均触发 `assert len(data) == 9002`。
- **独立静态检查**：Linux arm64 上以 GCC `-std=c11 -O2 -Wall -Wextra -Werror -pedantic -fanalyzer` 编译通过。[Linux IP 出口](linux-tun.md)的可选系统单元与随包用户单元通过 systemd 252.39 的 `systemd-analyze verify`，不等于验证了真实系统启动。

## 复现及取样口径

从仓库根执行 [tests/network/linux-lab](../tests/network/linux-lab)，或在[网络验收](network-e2e.md#复现)的专属实验容器中执行 `bin/test-network packet`。前者固定 `node:26.15.1-bookworm`，用临时卷准备依赖，实际实验断网。二者都可以追加受管通路的持续采样秒数，如 `bin/test-network packet 1800`。并发拒绝与强制中止用例会输出 `TUNSETIFF twinferry0: Device or resource busy` 和 `TUN or control channel closed`，是否通过以断言和退出码为准。

本次使用第二种方式：在原生 Debian Bookworm arm64 容器中用只读卷完整挂载 `/usr/local`，另外挂载网络工具。运行前核对引擎为 `linux/arm64`，容器首条检查 `node -p process.version+process.arch` 返回 `v26.15.1arm64`，实际程序为 `/usr/local/bin/node`，版本与[运行时锁定清单](../packaging/runtime/lock.json)一致。独立入口已在容器内通过 `bash -n`，未将本地挂载实验视为固定镜像拉取验证。

[持续采样](../tests/network/linux-soak.py)保持一条 v7 IP 会话，预热后每约 250 ms 做一次单包 RTT 和一批 32 个大包的回显。IPv4、IPv6 交替，每个 ICMP 载荷为 1200 字节，核对序号、随机内容和校验和。单向字节数不含 IP / ICMP 首部及回程。每分钟报告当分钟的 RTT p50、p95 和突发回显吞吐；吞吐为突发批次的单向载荷除以批次发出到完整回显的累计时长，不含间隔，不是持续速率或链路容量。

CPU 为各进程相对预热后累计的用户态和内核态时间，RSS 和 FD 为活动时的 `/proc` 采样。不含 Python 压测器。不同轮次的路径、代码和共享机器负载不同，不以差值推断性能回归。弱网、QUIC、TCP-over-TCP 和 DNS 数据另见[受控网络验收](network-e2e.md)。真实 macOS Network Extension、真实跨网链路及生产系统恢复不在这些实验的证明范围内。

## 本轮验收：Node.js 26.15.1，twinferry/local-2

UTC 15:37:21 从工作树复制后启动 `bin/test-network packet 1800`，退出 0。直接和受管入口的双栈功能回归先通过，随后以 **local-2 受管入口**维持一条 IP 会话 1800 秒。只有这轮长测计入当前版本的验收；旧本地桥结果分列在下方。

30 个分钟窗口共核对 **232,848 个回显包、279,417,600 字节单向载荷**，IPv4 和 IPv6 各 116,424 包。各窗口 RTT p50 为 1097–1567 µs，p95 为 1885–2370 µs，突发单向载荷吞吐为 97.60–120.91 Mbit/s。四个进程每分钟的 FD 均保持不变。结束时复核入口计量只有代理流量，虚拟接口及对应路由已释放。

| 进程 | CPU ms | 第 1 / 15 / 30 分钟 RSS KiB | FD |
|---|---:|---|---:|
| 入口 worker | 15300 | 92392 / 63336 / 62844 | 24 |
| Linux 出口 | 12430 | 72576 / 54504 / 59340 | 23 |
| helper | 2980 | 984 / 128 / 128 | 4 |
| 监管者 | 220 | 57168 / 30904 / 31076 | 20 |

受测副本 SHA-256 前 12 位：`core/src/client/bridge.js` 为 `58f8a7deb974`，`bridge-identity.js` 为 `44d4c4dbc9db`，`core/test/fixtures/bridge.js` 为 `dca2c77fe509`，`managed-tun.js` 为 `612e90dba731`，`tun.c` 为 `4a2025304287`，`linux-soak.py` 为 `694edc61b9d5`。

## 历史样本：Node.js 26.15.1，旧本地 PSK 桥

UTC 15:12:55 启动的 `bin/test-network packet 1800` 退出 0。该快照已使用当前 Node.js 版本，但本地桥仍为旧 PSK 方式，**不计入 local-2 验收**。30 个窗口校验 233,937 包、280,724,400 字节，RTT p50 为 550–1382 µs，p95 为 1321–3318 µs，突发单向载荷为 91.42–185.52 Mbit/s。

| 进程 | CPU ms | 第 1 / 15 / 30 分钟 RSS KiB | FD |
|---|---:|---|---:|
| 入口 worker | 12950 | 94376 / 65556 / 67196 | 24 |
| Linux 出口 | 10720 | 72148 / 47096 / 53396 | 23 |
| helper | 2570 | 980 / 304 / 304 | 4 |
| 监管者 | 140 | 56308 / 26320 / 25908 | 20 |

该快照 `core/src/client/bridge.js` 和 `tests/network/managed-tun.js` 的 SHA-256 前 12 位分别为 `7e58062edeed`、`dcd909dd14a3`。

## 历史样本：运行时统一前

以下三轮为统一至 Node.js 26.15.1 LTS 之前的开发记录，不计入本轮验收。每批完整回显后再断开，没有刻意制造半帧积压，不代替上述 EOF 排空回归。表中 RSS 是第 1 / 15 / 30 分钟的活动采样，FD 是全部分钟采样的范围。

### 三进程：直接 v7 IP 客户端

UTC 13:58:50 启动，`tests/network/linux-check 1800` 退出 0。使用当时的 `linux-client.js`，不经过本地控制桥和监管者；v7 尚未加入显式取消帧及字节计量。`linux-soak.py` / `tun.c` 的 SHA-256 前 12 位分别为 `f9c262672527` / `c9dc52dfcf91`。共校验 235,719 包、282,862,800 字节。30 个分钟窗口的 RTT p50 为 336–783 µs、p95 为 709–2654 µs，突发 150.02–302.07 Mbit/s。

| 进程 | CPU ms | RSS KiB | FD |
|---|---:|---|---:|
| 入口（含测试驱动） | 6870 | 68444 / 67884 / 50664 | 21 |
| 出口 | 5980 | 69564 / 69588 / 50928 | 23 |
| helper | 1900 | 980 / 608 / 308 | 4 |

### 四进程：受管入口，本地桥切换 TLS PSK 之前

UTC 14:13:59 启动，`bin/test-network packet 1800` 退出 0。受管入口使用真实监管者、worker、线路健康探测和本地控制桥；到出口使用 TLS v7，测试驱动通过当时的回环明文桥送入 IP 包。CPU / RSS / FD 不含扮演 packetFlow 的独立测试驱动。`linux-soak.py` / `bridge.js` / `tun.c` 的 SHA-256 前 12 位分别为 `694edc61b9d5` / `b46be6459c1f` / `1a9f8aebcc08`。共校验 235,851 包、283,021,200 字节。30 个分钟窗口的 RTT p50 为 440–1087 µs、p95 为 1123–4232 µs，突发 124.27–270.13 Mbit/s。

| 进程 | CPU ms | RSS KiB | FD |
|---|---:|---|---:|
| 入口 worker | 9390 | 77720 / 62188 / 62584 | 24 |
| 出口 | 7790 | 70244 / 60696 / 62544 | 23 |
| helper | 2020 | 980 / 304 / 304 | 4 |
| 监管者 | 110 | 52312 / 33648 / 33104 | 20 |

### 四进程：TLS PSK 受管入口

本地控制桥切换 TLS PSK 时，未同步更新的测试驱动通过明文连接，报 `Error: 连接在读取完成前关闭`。改用[控制桥测试客户端](../core/test/fixtures/bridge.js)后，`tests/network/linux-lab 2` 从准备临时依赖到执行双栈回归、短采样均退出 0。

UTC 14:27:59 从工作树复制启动 `bin/test-network packet 1800`，退出 0。本机桥使用 TLS 1.3 PSK，出口使用独立认证的 v7；同时检查首次路由投影、订阅更新和切网时锁定到不可用线路会关闭旧 IP 会话。在连续负载阶段保持单条已建立的 IP 会话。测试驱动代替系统 packetFlow，测试期间未启用真实 Mac 扩展。

30 个分钟窗口共核对 236,148 个回显包、283,377,600 字节单向载荷。各窗口 RTT p50 为 417–977 µs，p95 为 1079–8885 µs，突发单向有效载荷为 72.66–288.98 Mbit/s。四个进程每分钟的 FD 均保持不变。

| 进程 | CPU ms | 第 1 / 15 / 30 分钟 RSS KiB | FD |
|---|---:|---|---:|
| 入口 worker | 9330 | 78836 / 62524 / 57152 | 24 |
| Linux 出口 | 7720 | 70548 / 58312 / 58680 | 23 |
| helper | 1990 | 980 / 928 / 928 | 4 |
| 监管者 | 100 | 52456 / 33156 / 32668 | 20 |

本轮 `bridge.js` / `packet/client.js` / `framed-socket.js` / `tun.c` / `linux-soak.py` 的 SHA-256 前 12 位依次为 `7e58062edeed` / `09110757c8bd` / `473340b4f86b` / `4a2025304287` / `694edc61b9d5`。快照未包含后续对**新建连接**等待主动探测的预算调整；这项变化另以[首选黑洞与备用落点回归](../core/test/routing.test.js)核对，不把保持同一 IP 会话的长测当作多线路建链证明。
