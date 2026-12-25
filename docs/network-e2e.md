# 受控网络验收 · 2026-12-24

调整排空、取消或重连时核对受损与断网恢复；变更包边界、投影或数据面时另核对双栈流和资源采样。 这是工作树或构件记录，未标记为整库提交通过。

在 OrbStack 原生 Linux arm64 7.2.12、Node.js v26.15.1 LTS、Python 3.11、aioquic 1.10.0 上运行。每个载荷实验均在一次性 Docker `--network none` 容器内，使用源码副本和公开测试身份。仅损伤容器内的回环链路。结果是本地样本，不是公网速率，也不证明 Apple 扩展、真实运营商链路或线上账号可用。

本轮于 15:12 UTC 开始，历史对照与当前代码均使用相同的 Node.js。每个容器启动时验证 `process.version + process.arch` 为 `v26.15.1arm64` 且内核为 `aarch64`；当前代码中 `core/src/packet/client.js`、`core/src/tunnel/framed-socket.js` 的文件 SHA-256 前缀分别为 `09110757c8bd`、`473340b4f86b`。采样数值不外推至后续修订或分发构建。

## 最终源码复验

15:51 UTC 从 Git 暂存树归档独立副本，在同一原生 arm64 隔离环境再次完整执行 `bin/test-network`，退出 0。该轮使用 [`twinferry/local-2`](control.md#系统扩展)，依次完成两种受损 TCP 模型、真实 TUN、双栈 UDP 与 QUIC、90 秒断网恢复和性能检查。归档中的 Git 目录对象前缀为 `core:6757fb116029`、`networking:66a48e272d9c`、`tests:bbf5e76a167c`，可用 `git rev-parse HEAD:core HEAD:networking HEAD:tests` 比对。

模型 A 三轮单向 128 MiB 吞吐为 160 / 169 / 167 Mbit/s，建链和回显 p95 分别 1879 / 120 µs；模型 B 为 153 / 160 / 153 Mbit/s，p95 为 1852 / 205 µs。两组入口、出口 FD 均为 20 → 28 → 20。该轮没有限定 CPU 集合，不与下文的配对压测直接比较。受管 IP 长测见 [Linux IP 出口](linux-tun-e2e.md)，独立 Swift 进程的双栈互通见[跨包记录](native-pair-e2e.md)。

## 双栈、数据面和恢复

15:12 UTC 开始的首轮完整 [bin/test-network](../bin/test-network) 退出 0。以下分项数据及 QUIC 表来自该轮，包含 [Linux TUN 验证](../tests/network/linux-tun.py)。**该次受管入口使用调整前的 TLS PSK 本机控制桥**。现行[本机桥](../apps/macos/docs/extensions.md)使用 TLS 1.3 固定当次叶证书并独立校验令牌，本次数据不能作为新桥实测。该差异不涉及网络两端的 v6 / v7 协议。

- **v6 TCP**：[netem](../core/test/netem.js) 分别经过两个独立 TCP 转发点（A）或一个映射端口（B）。单程延迟 120 ± 25 ms、随机丢包 2%、8 → 2 → 8 Mbit/s，期间全丢包 1.2 秒。A/B 分别观测 10、8 个丢包；内核重传计数均增加。SOCKS5 和 CONNECT 恢复后逐字节回传，HTTP 目标分别只收到了预定的 4 次请求。
- **v7 UDP**：[四会话双栈](../tests/network/weak.js) 同时传输 8,192 个 1,200 字节数据报，核对每包序号和随机正文。单向有效载荷 9,830,400 字节，201 ms，392 Mbit/s。另测 100 次 64 字节回显，p50 / p95 为 114 / 292 µs。批量期客户端（含合成目标和压测器）/ 出口 CPU 160 / 130 ms，末次活动采样 RSS 80,316 / 74,636 KiB，FD 29 / 28。只阻断 IPv4 目标 UDP 时 IPv6 仍可用，解除后没有重发已丢失的数据报。全丢包中断 500 ms、带宽下降、连续三次超过短存活期的断线及重连均通过，出口 FD 回到初始 20。
- **队头阻塞**：在第一条 UDP 的外层 TCP 数据段已经被丢弃后放行第二条，暂缓反向 ACK。Linux `TcpExt.TCPOFOQueue` 增加了 2，业务目标仍未收到任一数据报。缺口被修复后两条均只交付一次，从发送第二条至完成两条回显耗时 215 ms。这个实测表明外层可靠有序字节流会拖延后续数据报，不是原生 UDP 链路。
- **Linux 内核**：普通用户经具备 `CAP_NET_ADMIN` 的 helper 创建真实非持久 TUN，检查就绪后降权、9000 MTU、大帧背压、取消和强杀回收。直接客户端及 [受管控制桥](../tests/network/managed-tun.js) 两种入口均通过 v7 双栈 1280 字节 ICMP、逆序分片重组、经第二个 TUN 的 UDP 正反向 NAT；退出后检查路由及 nftables 表释放。受管测试使用真实 Node 进程，测试脚本代替 Apple 的 packetFlow 提交 IP 包；验证网络配置变化后撤销不再满足锁定规则的 IP 会话。
- **长时断网**：[默认存活期限实验](../tests/network/weak-outage.js) 连续 100% 丢包，v6 TCP、v7 UDP 和 IP 各自于 90,025 / 90,026 / 90,026 ms 收到 `ETIMEDOUT`。确认旧 TUN 和目标连接释放，出口 FD 20 → 20，断网中的新探测失败；恢复后只用新会话，重验 TCP、UDP 以及 IPv6 TUN 内的 TCP 和 QUIC。

### QUIC 与 TCP-over-TCP

[QUIC 进程](../tests/network/quic.py)使用 [aioquic](https://aioquic.readthedocs.io/en/latest/asyncio.html) 的真实客户端和服务端，验证测试 CA 及服务器名称。每项通过一次 QUIC 握手、4 条并发流的完整随机回显和 ping；未声称 HTTP/3 应用兼容。IP 模式额外通过 4 条并发 Linux TCP 连接。每组单向业务共 262,150 字节，表内为从建立业务连接到检查完本组的毫秒数；不含 v7 建链。CPU 是承载一次实验的 Node 客户端 / 出口增量，IP 行含 DNS、TCP 和 QUIC；不含 Python 和 C helper。

| 外层 TCP 条件 | v7 模式 | 地址族 | TCP ms | QUIC ms | CPU ms | 出口结束 RSS KiB |
|---|---|---|---:|---:|---:|---:|
| 无额外损伤 | UDP | IPv4 | — | 220 | 20 / 30 | 63,532 |
| 无额外损伤 | UDP | IPv6 | — | 227 | 17 / 30 | 65,780 |
| 无额外损伤 | IP | IPv4 | 19 | 206 | 22 / 20 | 68,328 |
| 无额外损伤 | IP | IPv6 | 13 | 211 | 16 / 30 | 68,536 |
| 弱网 | UDP | IPv4 | — | 4,599 | 28 / 30 | 68,600 |
| 弱网 | UDP | IPv6 | — | 3,181 | 37 / 40 | 73,236 |
| 弱网 | IP | IPv4 | 1,117 | 3,745 | 56 / 50 | 71,988 |
| 弱网 | IP | IPv6 | 1,179 | 3,317 | 70 / 60 | 72,172 |

弱网条件为单程 60 ± 12 ms、随机丢包 1%、带宽 8 Mbit/s；整组观测 21 次丢包。每项结束时出口 FD 均恢复为 20。延迟与丢包对两种路径都有显著影响；损伤同时施加，无法据此拆分某一个因素的贡献，也不能仅凭一次耗时判断哪种封装更快。

IP 测试在一个独立命名空间中创建入口和出口两个 TUN；本机生成、发往对端虚拟地址的包优先使用各自的 TUN 表，从接口注入的包仍由内核递送。分别统计每个方向、协议及地址族的数据量，验证没有本地短路。另向出口接口 UDP/53 发送合成域名的 A 和 AAAA 查询，核对源地址及完整应答。普通和弱网下，IPv4 入口 / 回程分别是 114 / 158 个 IP 字节，IPv6 为 154 / 198。这里只证明 IP 承载 DNS；解析器选择和缓存另见 [DNS 验收](dns-e2e.md)。

## 同环境比较 TCP 路径

[压测](../tests/network/performance.js) 在同一个容器中限定可调度 CPU 为 0–5，按旧版、当前、启用策略、启用策略、当前、旧版顺序运行。旧版是合仓提交 `7c3c611` 中未经功能修改的内核，与原 `a55fe83` 的代码相同。策略样本为单线智能分流并以[域名覆盖规则](../tests/network/performance-policy.json)指定代理。夹具要求入口 DNS 解析次数为零，且出口确实解析了目标。

每组运行两次。每次先独立建链 50 次，再以持久连接做 100 次 64 字节回显。表中延迟为两次的 p95 范围，单位 µs。批量阶段每次 3 轮，每轮 4 条并发流（SOCKS5 和 CONNECT 各半），各有 256 个 128 KiB 的带序号随机块。每行共校验 768 MiB 单向载荷及其完整回显。吞吐按单向应用字节除以批量阶段合计时间，不重复计回程；CPU 为该阶段 6 轮累计，峰值取各轮末 `/proc` 的 VmHWM 最大值，顺序均为入口 / 出口，不含转发器和压测器。

| 版本 | 模型 | 建链 p95 | 回显 p95 | Mbit/s | CPU ms | 峰值 KiB |
|---|---|---:|---:|---:|---:|---:|
| 旧版 | A | 2934–3712 | 200–283 | 168.6 | 3890 / 3810 | 134292 / 134580 |
| 当前 | A | 2610–5300 | 238–328 | 178.0 | 3320 / 3220 | 134524 / 134820 |
| 启用策略 | A | 5387–6607 | 312–537 | 182.2 | 4180 / 3280 | 152948 / 134648 |
| 旧版 | B | 2533–5707 | 120–628 | 164.7 | 4300 / 3980 | 135772 / 134112 |
| 当前 | B | 2198–6205 | 121–471 | 174.0 | 3370 / 3230 | 137536 / 134544 |
| 启用策略 | B | 2686–4550 | 206–431 | 169.7 | 4740 / 3800 | 152916 / 135640 |

所有角色 FD 都是 20 → 28 → 20。空闲读数在转发点、目标和两角色 TCP 资源同时回到空闲状态后采集，要求 FD 等于初值。两种模型的当前样本均未出现低于旧版的吞吐；与不开策略相比，启用策略后入口 CPU 和内存更高，且部分尾延迟增加。CPU 不是独占资源，不能据此把差值全部归因于特定代码，也不能推断跨网吞吐。

## 规则索引

`bin/test-network performance rules` 加载随包数据库 `202612232203`，只判定目标，不实际访问网站。初始化 1.26 ms；依次首次触发大陆 GeoSite、境外 GeoSite、大陆 GeoIP、境外 GeoIP 的冷查询分别为 41.91、9.75、1.17、26.33 ms。加载全部分组后 RSS 118,660 KiB，堆 25,846 KiB。七种输入（含双栈和未知目标）各查 10,000 次并逐次核对结果，计时均值 0.99 µs、p50 / p95 均约 1 µs；整轮含断言 CPU 101.3 ms。热查询不能代表首次访问成本。

对同一份热索引调用实际 `routesFor`，MTU 1280、IPv4 和 IPv6 DNS 各一项、拨号端点为回环地址。计时包含生成和序列化控制桥响应，不含系统应用配置：

| 策略 | 包含 / 排除前缀数 | JSON 字节（含换行） | 耗时 ms |
|---|---:|---:|---:|
| 智能 | 2 / 5440 | 98,357 | 5.65 |
| 智能 + 两条 DNS 代理例外 + 境外 GeoIP 直连 | 2 / 149036 | 2,879,613 | 115.52 |
| 自定义默认直连 + 境外 GeoIP 代理 | 146786 / 0 | 2,838,402 | 78.10 |

第二组若不显式指定高优先级 DNS 代理例外，会按预期拒绝冲突规则（`ERR_POLICY_DNS_ROUTE`）。三组响应均在 [Swift 读取器](../apps/macos/Extensions/BridgeProtocol.swift) 4 MiB 行长范围内。大批量前缀对 Network Extension 设置生效时间及资源占用的影响仍需真实签名和获准的系统扩展验收，不以 Linux 端序列化成功替代。

## 30 分钟持续采样

使用同一原生 Linux arm64 环境和 Node.js v26.15.1，在五个独立容器中分别运行，全部退出 0，无跳过。旧版来自合仓提交中的原始内核，当前版本与上面的完整网络检查同时复制。下述长测不使用本机扩展桥。

[TCP 长测](../core/test/soak.js)分别执行 `node test/soak.js A 1800`、`node test/soak.js B 1800`，保持一条活动流和一条空闲流，轮换 SOCKS5、CONNECT 和 HTTP，最后九分钟反复中止转发点并恢复。每种组合都完成 538 次故障循环，2,152 次预期断流或拒绝，与成功数分开统计。入口和出口 FD 在暖机 / 双长连接 / 最终均为 21 / 25 / 21，最终没有活动 TCP 或计时器。这里 FD 从角色内部读取，包含打开的采样目录，与外部压测读数相差 1。下表 RSS 是约第 5、15、30 分钟的 KiB。

| 版本 | 模型 | 成功数 | 校验单向字节 | 入口 RSS | 出口 RSS |
|---|---|---:|---:|---|---|
| 旧版 | A | 6341 | 309511168 | 86804 → 58380 → 60136 | 78084 → 53388 → 54560 |
| 旧版 | B | 6338 | 309330944 | 84604 → 56320 → 59212 | 80228 → 54380 → 54940 |
| TwinFerry | A | 6341 | 309511168 | 89208 → 60648 → 61392 | 81304 → 54156 → 55224 |
| TwinFerry | B | 6338 | 309330944 | 88180 → 59636 → 59640 | 81104 → 53716 → 51344 |

`bin/test-network soak-udp 1800` 的 [UDP 长测](../tests/network/performance-udp.js)保持 IPv4、IPv6 各一条授权会话，按约 500 ms 节拍各发 1,200 字节，同时每十轮额外建立一次能力探测。3,571 轮共校验 8,570,400 字节单向载荷，358 次独立探测成功；这是限速负载，不是饱和吞吐。30 个窗口的回显 p50 为 603–1,502 µs，p95 为 1,394–3,605 µs。客户端 / 出口进程 CPU 累计 4,700 / 3,150 ms，FD 从活动期 27 / 24 回到 25 / 20。约第 5、15、30 分钟客户端 RSS 为 74,520 → 52,148 → 56,024 KiB，出口为 66,228 → 46,960 → 47,252 KiB。

稳定工作集下未观测到 FD 累积，RSS 有明显波动；不能据此推断更长运行的内存上界。会话取消另见[协议验收](protocol-e2e.md)，独立 IP 会话采样见 [Linux IP 出口验收](linux-tun-e2e.md)。

## Cloudflare 离线互通

在原生 Linux arm64、Node.js v26.15.1 下，使用官方 cloudflared 连接回环域名 `edge.twinferry.test` 上的合成 HTTPS/WSS 对端。[cloudflare-edge.js](../core/test/fixtures/cloudflare-edge.js) 验证错误凭据被拒绝、能力探测、TCP 262,144 字节和两族 UDP 的 0 / 1 / 1200 / 16384 / 32000 字节报文。两族 UDP 和 IP 中的 QUIC 及 IP 内的 TCP 各自回显 262,150 字节，9 条 WSS 全部回收。三次完成的检查均通过，表中耗时按 IPv4 / IPv6 列出，单位 ms。

| 组件来源 | UDP 模式 QUIC | IP 模式 QUIC | IP 内层 TCP |
|---|---:|---:|---:|
| 复用已有 cloudflared，独立运行时 | 198 / 235 | 246 / 277 | 25 / 16 |
| Node 26 候选内置运行时、cloudflared 与 TUN helper | 228 / 202 | 216 / 274 | 17 / 16 |
| 最终 Linux 包（本机桥版本固定为 local-2） | 245 / 225 | 265 / 344 | 23 / 13 |

新包复验使用 `twinferry/lib/native-node core/test/fixtures/cloudflare-edge.js "$PWD/twinferry/bin/cloudflared" "$PWD/twinferry/bin/twinferry-tun"`。包内 cloudflared SHA-256 为 `4dcab96c353485a9b7f3919c2762f2875560553469460c821a696b6f16e2d947`，与[固定清单](../packaging/runtime/lock.json)一致。初次实验因 `ip` 未找到测试工具库 `libbpf.so.1` 失败；只在一次性实验容器执行 `ldconfig /labtools` 后通过。核对 `server.js` 和 `core/src` 与成品一致，但用例仍走源码入口，不是包管理器启停或线上 Connector、Access 账号验收。

## 复现

在仓库根执行。下列示例假定已在一次性构建环境中准备 [CI Dockerfile](../.github/scripts/ci.Dockerfile) 的 `network` 阶段镜像 `twinferry-network`，具备 `ip`、`tc`、`nft`、`setcap`、C 编译器和[锁定的 QUIC 测试依赖](../tests/network/quic-requirements.txt)。本地使用 Debian Bookworm arm64 基础环境，临时只读卷挂载 Node.js 到整个 `/usr/local`，并单独提供工具和 Python 虚拟环境。下面直接使用固定版本镜像。使用 OrbStack 时显式指定 context，不切换默认环境。不可给共享或宿主网络施加损伤。

```bash
set -euo pipefail
engine=(docker --context orbstack)
[[ $("${engine[@]}" info --format '{{.Architecture}}') == aarch64 ]] || exit 1
isolated=(--rm --init -i --platform=linux/arm64 --entrypoint /bin/bash
          --network none --env-file .github/scripts/isolated.env -w /tmp/project)
source_copy() {
  COPYFILE_DISABLE=1 tar --format=ustar -cf - bin/test-network core/*.js core/package.json \
    core/src core/test/{netem,soak}.js core/test/fixtures/{bridge,path,path-role,tls}.js \
    core/test/fixtures/tls-*.pem networking rules tests/network tests/dns/messages.js
}
source_copy | "${engine[@]}" run "${isolated[@]}" --cap-add NET_ADMIN \
  --device /dev/net/tun:/dev/net/tun:rw --sysctl net.ipv4.ip_forward=1 \
  --sysctl net.ipv6.conf.all.forwarding=1 twinferry-network \
  -ec '[[ $(node -p process.version+process.arch) == v26.15.1arm64 ]]
       tar xf -
       bin/test-network'
```

完整入口依次运行 `tcp`、`packet`、`weak`、`outage`、`performance`；把最后的 `bin/test-network` 改为 `bin/test-network packet 1800` 可另外进行 IP 长测。要复核旧版、现版和策略成本，使用仓库自身的历史对象，不依赖旧目录。下面的 CPU 集合需在容器引擎可用范围内。

```bash
{
  git archive --prefix=legacy/ 7c3c6115b328812a8994e56ede928c0fe803b576 -- \
    core/src core/client.js core/server.js core/test core/package.json
  source_copy
} | "${engine[@]}" run "${isolated[@]}" --cpuset-cpus=0-5 node:26.15.1-bookworm -ec '
  [[ $(node -p process.version+process.arch) == v26.15.1arm64 ]]
  tar ixf -
  for variant in legacy new policy policy new legacy; do
    case "$variant" in
      legacy) node tests/network/performance.js legacy/core ;;
      new) bin/test-network performance ;;
      policy) bin/test-network performance policy ;;
    esac
  done
  bin/test-network performance rules'
```

每项长测都可在独立容器运行，不需要管理网络的权限。以下示例顺序执行原始和当前内核的两种 TCP 拓扑（每种 1800 秒），再单独测量当前版本的 UDP。

```bash
for variant in legacy new; do
  for model in A B; do
    if [[ $variant == legacy ]]; then
      git archive 7c3c6115b328812a8994e56ede928c0fe803b576 -- \
        core/src core/client.js core/server.js core/test core/package.json
    else
      source_copy
    fi | "${engine[@]}" run "${isolated[@]}" node:26.15.1-bookworm -ec '
      [[ $(node -p process.version+process.arch) == v26.15.1arm64 ]]
      tar xf -
      cd core
      node test/soak.js "$1" 1800' -- "$model"
  done
done
source_copy | "${engine[@]}" run "${isolated[@]}" node:26.15.1-bookworm -ec '
  [[ $(node -p process.version+process.arch) == v26.15.1arm64 ]]
  tar xf -
  bin/test-network soak-udp 1800'
```
