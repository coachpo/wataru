# Linux IP 出口验收

涉及封装、设备权限、生命周期或 NAT 的变更，应核对真实内核回程和退出状态；只有模拟帧的测试不覆盖这些条件。

- **最近通过提交**：`af58a9ad05adc5241d2f2c5fe67d0d81a79b5e5a`。2026-12-25 UTC，Colima 虚拟机中的原生 Linux arm64，内核 `6.8.0-117-generic`。源码只读挂载，公开测试身份，隔离的 HOME / XDG / TUNNEL 状态目录，不接入真实 UU、Cloudflare 或公网目标。

## Linux 内核与协议

[功能实验](../tests/network/linux-tun.py)使用 `--network none`、`--cap-add NET_ADMIN`、`--device /dev/net/tun:/dev/net/tun:rw`，仅在容器内启用双栈转发。入口分别使用直接的 v7 客户端（`twinferry-lab tun`）和[受管入口](../tests/network/managed-tun.py)。受管入口使用真实监管者、入口、本机桥和 TLS 出口；由脚本提供 IP 包，不是 macOS 的 `packetFlow`。

- **受管入口**：[独立的 Python 扩展](../tests/support/bridge.py)通过 TLS 1.3 协商 `twinferry/local-2`，将叶证书与本代托管的证书逐字节比对，再发送独立的 32 字节令牌，收到成功应答后才请求 IP 或路由订阅。核对双栈路由排除项、隧道 DNS 例外、切网时的订阅更新，以及锁定至不可用线路时关闭原 IP 会话、拒绝另走备用线路。
- **权限**：出口及 helper 以 UID/GID 65534 运行，只有 [helper](../networking/packet/linux/tun.c) 被授予文件能力。未授权的副本执行 `--check` 报 `missing effective CAP_NET_ADMIN`，有权限的副本成功。监听 RTMGRP_LINK 未见预检创建设备；独立容器关闭 IPv6 转发时预检也失败。就绪后核对 helper 的 CapEff、CapPrm、CapAmb 均为 0、NoNewPrivs 为 1。
- **认证与会话**：错误凭据、能力探测不会留下虚拟接口。已授权 IP OPEN 协商 MTU 1500 → 1280；尝试并发建立第二条会话被拒绝，原会话仍可收发。正常关闭、取消、直接强杀 helper 和强杀其父出口后，接口及双栈路由均回收；新连接再次成功。
- **首包和边界**：helper 等到对应接口的 IPv6 local 路由通知后才报告就绪，仅等待地址配置 ACK 会丢失 IPv6 首包。两种入口均校验 IPv4 / IPv6 的 1280 字节 ICMP、逆序分片后由内核重组的 1800 字节 UDP 载荷。残帧、超长、错误源地址、非法 MTU 必须失败。
- **回程**：第二个真实 TUN `wanlab` 充当隔离的出网口。抓取经过 [nftables 规则](../networking/packet/linux/tun-network) 的 IPv4 / IPv6 UDP，核对源地址转换、目的地址、端口、校验和与随机载荷，再注入反向应答核对恢复后的虚拟地址及全部数据。重载防火墙后可重装已消失的专用表；与外部同名或规则已被他人改动时不得覆盖或删除。
- **背压与退出**：MTU 9000 下，阻塞下行时反向 UDP 仍能送达。满 MTU 回包已开始写出时关闭标准输入，仍须交付 9002 字节（含前缀）的完整帧。

并发拒绝与强制中止用例会输出 `TUNSETIFF twinferry0: Device or resource busy` 和 `TUN or control channel closed`，是否通过以断言和退出码为准。

## 三十分钟持续采样

`bin/test-network packet 1800` 退出 0。双栈功能回归先通过，随后以受管入口维持一条 v7 IP 会话 1800 秒。[采样](../tests/network/linux-soak.py)每约 250 ms 做一次单包 RTT 和一批 32 个大包的回显，IPv4、IPv6 交替，每个 ICMP 载荷为 1200 字节，核对序号、随机内容和校验和。

共校验 282,704,400 字节单向载荷。30 个窗口的单包 RTT p50 为 481–1,329 µs，p95 为 1,561–13,491 µs；突发回显 62–262 Mbit/s。期间另有集成测试和其他长测占用 CPU，延迟只说明没有停顿。结束后接口、路由和会话全部回收。

| 进程 | CPU 累计 ms | RSS KiB（约第 5、15、30 分钟） | 峰值 RSS KiB | 描述符 |
|---|---:|---|---:|---:|
| 入口 | 7,890 | 13,044 → 13,056 → 13,064 | 13,064 | 15 |
| 出口 | 6,880 | 8,184 → 8,244 → 8,320 | 8,320 | 14 |
| TUN 组件 | 3,450 | 972 → 972 → 972 | 972 | 4 |
| 监管者 | 70 | 6,196 → 6,196 → 6,196 | 6,196 | 12 |

CPU 为各进程相对预热后累计的用户态和内核态时间，RSS 和 FD 为活动时的 `/proc` 采样，不含 Python 压测器。吞吐为突发批次的单向载荷除以批次发出到完整回显的累计时长，不含间隔，不是持续速率或链路容量。真实 macOS Network Extension、真实跨网链路及生产系统恢复不在这些实验的证明范围内。

## 复现

在开发机上从仓库根执行 [tests/network/linux-lab](../tests/network/linux-lab)，它准备镜像并在断网容器中运行实验；也可以在[网络验收](network-e2e.md#复现)的专属实验容器中执行 `bin/test-network packet`。两者都可以追加受管通路的持续采样秒数，如 `bin/test-network packet 1800`。
