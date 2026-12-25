# 受控网络验收

调整排空、取消或重连时核对受损与断网恢复；变更包边界、投影或数据面时另核对双栈流和资源采样。

- **最近通过提交**：`af58a9ad05adc5241d2f2c5fe67d0d81a79b5e5a`。2026-12-25 UTC，Colima 虚拟机（4 核、6 GiB，原生 Linux arm64，内核 `6.8.0-117-generic`），Python 3.11，aioquic 1.10.0。
- 每个载荷实验均在一次性 `--network none` 容器内，只损伤容器内的回环链路，使用公开测试身份。结果是本地样本，不是公网速率，也不证明 Apple 扩展、真实运营商链路或线上账号可用。

## 双栈、数据面和恢复

[bin/test-network](../bin/test-network) 依次运行 `tcp`、`bridge`、`packet`、`weak`、`outage`、`performance`，全部退出 0。入口和出口是发行构建的内核，对端与故障由 [twinferry-lab](../tests/lab/) 提供。

- **v6 TCP**：[netem](../tests/lab/src/tcp.rs) 分别经过两个独立 TCP 转发点（A）或一个映射端口（B）。单程延迟 120 ± 25 ms、随机丢包 2%、8 → 2 → 8 Mbit/s，期间全丢包 1.2 秒。两种模型期间分别丢弃 8、13 个包，重传 24、23 次。SOCKS5 和 CONNECT 恢复后逐字节回传，HTTP 目标只收到预定的请求次数。
- **v7 UDP**：[四会话双栈](../tests/lab/src/weak.rs)同时传输 8,192 个 1,200 字节数据报，核对每包序号和随机正文。未损伤时单向 9,830,400 字节，36 ms，折合 2,168 Mbit/s；64 字节回显 p50 / p95 为 112 / 122 µs，出口活动期 RSS 7,552 KiB。只阻断 IPv4 目标 UDP 时 IPv6 仍可用，解除后没有重发已丢失的数据报。全丢包中断 500 ms、带宽下降、连续三次超过短存活期的断线及重连均通过，出口 FD 回到初值。
- **长时间断网**：[outage](../tests/lab/src/outage.rs) 期间 v6、v7 UDP 和 IP 会话分别在 90.0 / 90.0 / 90.0 秒释放，恢复后重新建链并完成双栈业务。
- **IP 与 NAT**：见 [Linux IP 出口](linux-tun-e2e.md)。

[QUIC 进程](../tests/network/quic.py)使用 [aioquic](https://aioquic.readthedocs.io/en/latest/asyncio.html) 的真实客户端和服务端，验证测试 CA 及服务器名称。每项通过一次 QUIC 握手、4 条并发流的完整随机回显和 ping；未声称 HTTP/3 应用兼容。IP 模式额外通过 4 条并发 Linux TCP 连接。每组单向业务共 262,150 字节，表内为从建立业务连接到检查完本组的毫秒数；不含 v7 建链。

| 外层 TCP 条件 | v7 模式 | 地址族 | TCP ms | QUIC ms | 出口结束 RSS KiB |
|---|---|---|---:|---:|---:|
| 无额外损伤 | UDP | IPv4 | — | 223 | 7,160 |
| 无额外损伤 | UDP | IPv6 | — | 175 | 7,384 |
| 无额外损伤 | IP | IPv4 | 5 | 173 | 7,692 |
| 无额外损伤 | IP | IPv6 | 4 | 174 | 7,912 |
| 弱网 | UDP | IPv4 | — | 4,131 | 7,920 |
| 弱网 | UDP | IPv6 | — | 3,689 | 7,944 |
| 弱网 | IP | IPv4 | 1,405 | 3,192 | 7,968 |
| 弱网 | IP | IPv6 | 1,364 | 4,432 | 8,156 |

弱网条件为单程 60 ± 12 ms、随机丢包 1%、带宽 8 Mbit/s。损伤同时施加，无法据此拆分某一个因素的贡献，也不能仅凭一次耗时判断哪种封装更快。

IP 测试在一个独立命名空间中创建入口和出口两个 TUN；分别统计每个方向、协议及地址族的数据量，验证没有本地短路。另向出口接口 UDP/53 发送合成域名的 A 和 AAAA 查询，核对源地址及完整应答。这里只证明 IP 承载 DNS；解析器选择和缓存另见 [DNS 验收](dns-e2e.md)。

## 与旧内核的同环境对照

[压测](../tests/lab/src/performance.rs)在同一个容器里交替运行现行内核和 1.0.0 旧内核（提交 `a2967b0`，Node.js 26.15.1），各 4 轮，期间没有其他负载。测试工具、目标、转发段和工作集完全相同，只替换入口与出口的启动命令。每轮建链 50 次，做 200 次 64 字节往返，再跑 3 批各 4 条并发流（SOCKS5 和 CONNECT 各半）的回显，每批单向 128 MiB，逐字节核对。启用策略时，入口加载[智能分流与一条域名规则](../tests/network/performance-policy.json)，目标名称只能由出口解析。

延迟是各轮 p50、p95 的中位数。吞吐只计单向应用字节，给出中位数和范围。CPU 按收发合计每 GiB 折算，RSS 取自 `/proc`，后三列的顺序都是入口 / 出口，不含转发段和压测器。

| 内核 | 模型 | 分流策略 | 建链 p50 / p95 µs | 往返 p50 / p95 µs | Mbit/s（范围） | CPU ms/GiB | 空闲 RSS MiB | 峰值 RSS MiB |
|---|---|---|---:|---:|---:|---:|---:|---:|
| 旧 | A | 无 | 1,840 / 2,042 | 208 / 238 | 2,578（2,345–2,647） | 1,560 / 1,580 | 60.5 / 58.3 | 130.2 / 128.9 |
| 现行 | A | 无 | 1,212 / 1,252 | 176 / 185 | 4,944（4,876–5,020） | 960 / 960 | 7.6 / 7.5 | 9.5 / 9.1 |
| 旧 | B | 无 | 1,787 / 2,013 | 198 / 229 | 2,603（2,292–2,727） | 1,620 / 1,600 | 60.6 / 58.4 | 128.5 / 130.1 |
| 现行 | B | 无 | 1,172 / 1,204 | 170 / 177 | 5,192（5,107–5,252） | 960 / 960 | 7.6 / 7.4 | 9.5 / 9.4 |
| 旧 | A | 启用 | 1,843 / 2,142 | 209 / 240 | 2,460（2,201–2,576） | 1,820 / 1,560 | 67.2 / 58.5 | 149.1 / 129.5 |
| 现行 | A | 启用 | 1,222 / 1,252 | 177 / 184 | 4,968（4,914–5,005） | 960 / 960 | 9.6 / 7.4 | 11.4 / 9.3 |
| 旧 | B | 启用 | 1,806 / 2,063 | 197 / 227 | 2,498（2,228–2,631） | 1,860 / 1,620 | 67.4 / 58.6 | 149.0 / 130.9 |
| 现行 | B | 启用 | 1,182 / 1,227 | 170 / 176 | 5,219（5,144–5,323） | 960 / 960 | 9.6 / 7.5 | 11.4 / 9.4 |

UDP 数据报批量回显各 3 轮：现行内核 2,144–2,158 Mbit/s，旧内核 980–1,006 Mbit/s；出口 CPU 分别为 40 ms 和 100 ms。

各轮结束后，两个角色的描述符都回到初值。这些是单机回环链路上的结果，只说明内核自身的开销，不能推断跨网吞吐，也不代表 macOS。

## 规则索引

`bin/test-network performance rules` 加载随包数据库 `202612232203`，只判定目标，不实际访问网站。以下为 3 次的中位数，括号内是旧内核在同一环境的结果。四个分组在首次用到时才解压：大陆 GeoSite 12.6 ms（35.1）、境外 GeoSite 3.4 ms（8.9）、大陆 GeoIP 0.4 ms（1.3）、境外 GeoIP 12.0 ms（29.4）。加载全部分组并完成判定后，RSS 为 19 MiB（131）。七种输入（含双栈和未知目标）各查 10,000 次并逐次核对结果，均值 0.17 µs（1.19）。热查询不能代表首次访问成本。

| 策略 | 包含 / 排除前缀数 | 现行 ms | 旧内核 ms |
|---|---:|---:|---:|
| 智能 | 2 / 5440 | 1.1 | 5.3 |
| 智能 + 两条 DNS 代理例外 + 境外 GeoIP 直连 | 2 / 149036 | 38.1 | 116.7 |
| 自定义默认直连 + 境外 GeoIP 代理 | 146786 / 0 | 30.4 | 90.1 |

第二组若不显式指定高优先级 DNS 代理例外，会按预期拒绝冲突规则（`ERR_POLICY_DNS_ROUTE`）。投影结果均在 [Swift 读取器](../apps/macos/Extensions/BridgeProtocol.swift) 4 MiB 行长范围内。大批量前缀对 Network Extension 设置生效时间及资源占用的影响仍需真实签名和获准的系统扩展验收。

## 30 分钟持续采样

`soak 1800` 的两种模型、`soak-udp 1800` 和 `packet 1800` 各在独立容器中同时运行，全部退出 0。运行期间另有集成测试占用 CPU，因此不记录延迟。

[TCP 长测](../tests/lab/src/soak.rs)保持一条活动流和一条空闲流，轮换 SOCKS5、CONNECT 和 HTTP，最后阶段反复切断转发段再恢复。每次切断时，在途业务必须明确失败且目标没有收到重复请求，这些预期失败单独计数。入口和出口的描述符在暖机后与结束时相同，最终没有活动 TCP。RSS 是约第 5、15、30 分钟的读数。

| 模型 | 成功业务 | 故障循环 | 预期失败 | 单向校验字节 | 入口 RSS KiB | 出口 RSS KiB |
|---|---:|---:|---:|---:|---|---|
| A | 6,342 | 538 | 2,152 | 309,690,368 | 10,172 → 10,268 → 10,372 | 9,284 → 9,384 → 9,440 |
| B | 6,342 | 538 | 2,152 | 309,690,368 | 10,148 → 10,300 → 10,356 | 9,220 → 9,368 → 9,412 |

[UDP 长测](../tests/lab/src/soak_udp.rs)保持 IPv4、IPv6 各一条授权会话，按约 500 ms 的节拍各发一个 1,200 字节数据报并核对回显，另以独立连接反复做能力探测。共 3,577 轮、8,584,800 字节单向载荷，358 次探测全部成功。这是限速负载，不是饱和吞吐。活动期入口、出口的描述符始终是 16 和 14，结束后没有活动 TCP。约第 5、15、30 分钟，入口 RSS 为 7,176 → 7,224 → 7,252 KiB，出口为 7,492 → 7,524 → 7,536 KiB。

不能据此推断更长运行的内存上界。独立 IP 会话采样见 [Linux IP 出口验收](linux-tun-e2e.md)。

## Cloudflare 离线互通

[cloudflare.py](../tests/integration/cloudflare.py) 使用锁定的官方 cloudflared 2026.12.2 连接回环域名 `edge.twinferry.test` 上的[合成 HTTPS/WSS 对端](../tests/support/edge.py)，经真实内核出口验证：外层接通不等于通过出口认证，错误凭据被拒绝；能力探测；TCP 半关闭后仍收回全部数据；双栈 UDP 保持报文边界；切网期间连接不受影响；QUIC 分别经过 UDP 会话和真实 TUN 上的 IP 会话。每组 262,150 字节，IPv4 / IPv6 单次耗时：QUIC 经 UDP 会话 220 / 217 ms，经 IP 会话 258 / 234 ms，IP 内层 TCP 7 / 10 ms。共经过 13 条 WSS 连接，结束时全部回收。

不是线上 Connector、Access 账号或包管理器启停的验收。

## 复现

在仓库根执行。先准备 [CI Dockerfile](../.github/scripts/ci.Dockerfile) 的 `connector` 阶段镜像，它在 `network` 阶段之上附带锁定的 cloudflared。使用 OrbStack 时显式指定 context，不切换默认环境。不可给共享或宿主网络施加损伤。

```bash
set -euo pipefail
engine=(docker)
if [[ -d /Applications/OrbStack.app ]]; then engine+=(--context orbstack); fi
bin/source-tar | "${engine[@]}" build --target connector -t twinferry-network -f .github/scripts/ci.Dockerfile -
"${engine[@]}" volume create twinferry-lab
# 源码放在同一位置：测试工具按编译时的路径读取公开夹具。
isolated=(-i --rm --init --network none --env-file .github/scripts/isolated.env -w /work)
bin/source-tar | "${engine[@]}" run "${isolated[@]}" -v twinferry-lab:/out twinferry-network bash -ec '
  tar -xf -
  cargo build --locked --release --manifest-path core/Cargo.toml -p twinferry-app -p twinferry-lab
  install /build/release/twinferry-{core,lab} /out/'
bin/source-tar | "${engine[@]}" run "${isolated[@]}" -v twinferry-lab:/bin-test:ro --cap-add NET_ADMIN \
  --device /dev/net/tun:/dev/net/tun:rw --sysctl net.ipv4.ip_forward=1 \
  --sysctl net.ipv6.conf.all.forwarding=1 twinferry-network bash -ec '
  tar -xf -
  bin/test-network --binaries /bin-test'
```

把最后一条命令改为 `bin/test-network --binaries /bin-test packet 1800`、`soak 1800` 或 `soak-udp 1800` 进行长测。每项长测都可在独立容器运行，TCP 和 UDP 长测不需要管理网络的权限。Cloudflare 步骤的完整参数见 [networking.yml](../.github/workflows/networking.yml)。结束后删除 `twinferry-lab` 卷。

对照旧内核时，在带 Node.js 26.15.1 的一次性容器里取出提交 `a2967b0` 的 `core` 与 `networking`，用环境变量替换两端的启动命令，其余工具、工作集和断言完全相同：

```bash
TWINFERRY_LAB_CLIENT="$node /old/core/client.js" TWINFERRY_LAB_SERVER="$node /old/core/server.js" \
  bin/test-network --binaries /bin-test performance
```
