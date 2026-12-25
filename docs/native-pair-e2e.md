# Mac 与 Linux 离线成品互通

本机握手、跨平台封装、入口或包布局变化时复验。入口和出口须来自独立成品，不能用同一侧的回环服务自证远端路径。

**状态：待验，没有通过提交。** 使用 Rust 内核的应用还没有在 Mac 上构建，[旧内核的记录](product-e2e.md#旧内核的记录)不适用于现在的包。Linux 成品自身的收发见 [GNU 软件包验收](linux-e2e.md)，入口、出口与真实 TUN 的组合见[受控网络](network-e2e.md)。

## 数据实际经过哪里

[脚本](../tests/packaging/native-pair.py)使用 Mac Loopback 应用和 GNU Linux 包，双方都不从源码树加载程序。Mac 测试进程另从部署目标的源码副本编译[通道客户端](../tests/packaging/PacketPeer.swift)，它使用实际的 `Channel`、`BridgeTLS`、`PacketSettings` 和 `IPDatagram`，以测试输入代替系统交付的流、应用标识和 `packetFlow`。不安装路由或 DNS 设置。

1. Linux 包管理器 `twinferry setup --udp --tun --mtu 1280` 生成全新的实验身份，启动出口，`doctor` 执行能力探测。只将这次新建的公开 CA 和客户端令牌交给临时 Mac 环境。
2. Mac 端从独立复制的应用启动内核的控制适配器，经过预检、监管与入口进程。通用 TCP 线路连接一个临时的 IPv4 回环端口；该转发器仅用 `docker exec -i` 传递 TLS 字节，不终止内层握手。容器不发布端口，初始和停止后均只有 `lo`。这里不使用 UU、Cloudflare 账号或真实公网。
3. **固定映射**：策略设为全局直连，固定目标为 `127.0.0.1:8080`。Mac 上传后先发 FIN；[Linux 回环目标](../tests/packaging/paired-targets.py)等到 FIN 才返回本轮 16 字节随机标记和完整正文。Mac 逐字节比对，Linux 核对接收次数，证实没有把目标改为 Mac 本机。
4. **透明流和分流 DNS**：为一个合成应用标识明确指定代理线路，其他默认直连。通过 `twinferry/local-2` 和真实 v6 隧道完成 TCP 半关闭回显；对同一 A/AAAA 问题，直连应用得到本地决定（不查询真实 Mac 解析器），代理应用得到 Linux 合成解析器返回的完整应答。目标端检查两次 TCP 正文和两个 DNS 事务，严格按预期各收到一次。双栈透明 UDP 另外检查活动记录中的应用、命中规则、动作和被锁定线路。
5. **IP 会话**：Mac 请求 MTU 1500，协商为 1280。检查两族包含路由、指定解析器、路由订阅及 Linux 设备实际 MTU。[流量发生器](../tests/network/quic.py)把专用 Linux 入口 TUN 的包通过标准流交给独立 Swift 客户端，进 Mac 内核后经 v7 发回 Linux 出口，注入第二个真实 TUN。回程反向通过相同路径。实验路由仅在该容器内生效；两个地址族分别验证 DNS、TCP 和 QUIC，每项四条并发流，每方向 262,150 字节随机正文。Mac 的代理计量须等于两个地址族的 IP 字节之和，直连计量为零。每组结束后检查真实出口接口释放，再建下一会话。

## 复现

仅在明确获准的 Apple 芯片 Mac 上执行。先准备 `apps/macos/.build/TwinFerry Loopback.app`、`dist/` 的 arm64 GNU 包和配套 `.sha256`。使用[网络实验](network-e2e.md#复现)同样的 `network` 阶段镜像，镜像准备在外部完成，实际检查无外网。测试只接受带专用标签、对应工作目录和 `--network none` 的容器。脚本不访问账号或开发者身份。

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
