# Mac 与 Linux 离线成品互通 · 2026-12-24

本机握手、跨平台封装、入口或包布局变化时复验。入口和出口须来自独立成品，不能用同一侧的回环服务自证远端路径。 这是工作树或构件记录，未标记为整库提交通过。

**通过：原生 arm64 的两个成品和独立 Swift 进程。未激活 Apple 的系统扩展。** [脚本](../tests/packaging/native-pair.py)使用当前 [Mac Loopback 应用和 GNU Linux 包](product-e2e.md#构件与完整性)。双方内置 Node.js 26.15.1，均不从源码树加载运行时模块。Mac 测试进程另从部署目标的源码副本编译[通道客户端](../tests/packaging/PacketPeer.swift)，它使用实际的 `Channel`、`BridgeTLS`、`PacketSettings` 和 `IPDatagram`，以测试输入代替系统交付的流、应用标识和 `packetFlow`。不安装路由或 DNS 设置。

## 数据实际经过哪里

1. Linux 包管理器 `twinferry setup --udp --tun --mtu 1280` 生成全新的实验身份，启动出口，`doctor` 执行能力探测。只将这次新建的公开 CA 和客户端令牌交给临时 Mac 环境。
2. Mac 端从独立复制的应用启动 `desktop.js`，经过预检、监管与入口进程。通用 TCP 线路连接一个临时的 IPv4 回环端口；该转发器仅用 `docker exec -i` 传递 TLS 字节，不终止内层握手。容器不发布端口，初始和停止后均只有 `lo`。这里不使用 UU、Cloudflare 账号或真实公网。
3. **固定映射**：策略设为全局直连，固定目标为 `127.0.0.1:8080`。Mac 上传后先发 FIN；[Linux 回环目标](../tests/packaging/paired-targets.cjs)等到 FIN 才返回本轮 16 字节随机标记和完整正文。Mac 逐字节比对，Linux 核对接收次数，证实没有把目标改为 Mac 本机。
4. **透明流和分流 DNS**：为一个合成应用标识明确指定代理线路，其他默认直连。通过 `twinferry/local-2` 和真实 v6 隧道完成 TCP 半关闭回显；对同一 A/AAAA 问题，直连应用得到本地决定（不查询真实 Mac 解析器），代理应用得到 Linux 合成解析器返回的完整应答。目标端检查两次 TCP 正文和两个 DNS 事务，严格按预期各收到一次。双栈透明 UDP 另外检查活动记录中的应用、命中规则、动作和被锁定线路。
5. **IP 会话**：Mac 请求 MTU 1500，协商为 1280。检查两族包含路由、指定解析器、路由订阅及 Linux 设备实际 MTU。[流量发生器](../tests/network/quic.py)把专用 Linux 入口 TUN 的包通过标准流交给独立 Swift 客户端，进 Mac 内核后经 v7 发回 Linux 出口，注入第二个真实 TUN。回程反向通过相同路径。实验路由仅在该容器内生效；两个地址族分别验证 DNS、TCP 和 QUIC。每组结束后检查真实出口接口释放，再建下一会话。

## 本轮样本

以下为最后一次完整运行。每项 TCP 或 QUIC 使用四条并发流，每方向校验 262,150 字节随机正文。表内字节为测试驱动观察到的出向 / 回程载荷，IP 模式包括 IP 头；DNS 单列。延迟是一次业务阶段的耗时，不能外推公网质量。

| 路径 | DNS 字节 | TCP 字节 / 耗时 | QUIC 所用 UDP 字节 / 耗时 |
|---|---:|---|---|
| 透明 UDP，IPv4 | — | — | 275866 / 273491，428 ms |
| 透明 UDP，IPv6 | — | — | 275854 / 273424，288 ms |
| IP，IPv4 | 110 / 154 | 278562 / 281368，45 ms | 282881 / 283690，524 ms |
| IP，IPv6 | 150 / 194 | 285006 / 287244，23 ms | 287721 / 288109，463 ms |

Mac 的 IP 模式业务计量为上传 **1,134,430**、下载 **1,140,759** 字节，分别等于表中两个 IP 行三类计数之和；直连上下行均为零。两次完整运行均退出 0。测试期间未根据已发送数据重试业务。

## 发现和修复

- 较早的本机 TLS 1.3 PSK 设计在 SwiftPM 测试进程通过，但独立客户端在发出第一个 TLS 字节前报 `-9858: handshake failed` 和 `NO_SUPPORTED_VERSIONS_ENABLED`，与 [Apple TN3213 说明的限制](https://developer.apple.com/documentation/technotes/tn3213-moving-from-multipeer-connectivity-to-network-framework)一致。现用[本代证书、独立令牌和确认字节](control.md#系统扩展)，不退回明文或较低 TLS 版本。普通与 Loopback 的[包级验证](../tests/packaging/macos.sh)都会在 SwiftPM 之外另编译并运行这条通道。
- 初版测试转发器在出口先关闭时曾有 `EPIPE`，后台线程异常未影响进程退出码。改为保留 TCP 双向独立排空，线程异常也必须使整项失败。固定 TCP 夹具还曾在收到 FIN 后返回空数据，在不经过双渡的独立 Linux 直连中也复现；改为按流的 `end` 事件应答，直连对照返回 21 字节，跨包检查保留完整内容比对。

## 复现

仅在明确获准的 Apple 芯片 Mac 上执行。先准备 `apps/macos/.build/TwinFerry Loopback.app`、`dist/` 的 arm64 GNU 包和配套 `.sha256`。使用[网络实验](network-e2e.md#复现)同样的原生 arm64 工具环境，需有 `ip`、Python 3.11+ 和锁定的 aioquic。下例使用 [CI 的 network 阶段](../.github/scripts/ci.Dockerfile)，镜像准备在外部完成，实际检查无外网。测试只接受带专用标签、对应工作目录和 `--network none` 的容器。本机使用了独立依赖卷；脚本不要求访问系统 Node、账号或开发者身份。

```bash
set -euo pipefail
engine=(docker --context orbstack)
test "$("${engine[@]}" info --format '{{.Architecture}}')" = aarch64
pair=$("${engine[@]}" run --rm --init -d --platform linux/arm64 --network none \
  --label local.twinferry.pair=1 --env-file .github/scripts/isolated.env -w /tmp/pair \
  --add-host v4.pair.test:127.0.0.1 --add-host 'v6.pair.test:[::1]' \
  --cap-add NET_ADMIN --device /dev/net/tun:/dev/net/tun:rw \
  --sysctl net.ipv4.ip_forward=1 --sysctl net.ipv6.conf.all.forwarding=1 \
  twinferry-network sleep 420)
trap '"${engine[@]}" stop --time 2 "$pair" >/dev/null' EXIT
python3 -IBu tests/packaging/native-pair.py "$pair"
```

这项检查未使用 Mac 的真实虚拟接口、系统提供的应用元数据、用户的网络服务或生产账号。不能取代[真实接管和跨网清单](live-e2e.md)。
