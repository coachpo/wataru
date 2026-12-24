# UU 传输与四进程验收 · 2026-12-24

## 环境和样本

测试在 OrbStack 的独立原生 Linux arm64 容器（`--network none`）中运行。Rust 1.100.1，Node.js 26.15.1 LTS，Python 3.11.2；Chromium 独立检查用 Playwright 镜像中的 Python 3.12.3。源码来自 Git 归档及本次工作区的运行文件副本，设置隔离的 HOME、XDG 与 TUNNEL 状态目录。依赖按 Cargo.lock 校验后离线构建。使用回环应用描述、公开测试证书、每次新建的合成账号服务、WSS 房间及可选 TURN。没有读取用户账号或使用远端控制服务。

四进程与双线路复验使用 `/opt/node26/bin/node`（`v26.15.1 Lithium arm64`，SHA-256 `62ef2e996f2243b00e542354359321a1fad6325906847ae49f6df1db3c2b5f5b`）。旧运行时上的开发记录单列，不计入现行内核验收；Rust 组件的单项检查和长测不启动 Node.js。

旧主机来自 TwinFerry 仓库标签 `legacy/uu-transport/v0.1.0`，独立检出提交 `f0147e55583e8eca0d2e586cca447f2c0a88c9b1` 的 Cargo 工作区。**新旧组件标称版本均为 0.1.0**，不能仅凭版本输出认定互通对象。下列 SHA-256 区分本次 Linux 回环验证构件，不是正式分发包的摘要。

| 构件 | SHA-256 |
|---|---|
| 合并前主线 ce4c852 主控端 release | `117b1e98ae0e79c1577fc748d13e571bcd48a53db58ff87423e3b62ab1c4ffdd` |
| 合并前主线 ce4c852 主机 release | `310a01437fe75341e95288d868a8fe50662cfc6998165d794e05282f8123c66e` |
| 旧主机 release | `18198d4fa16a9d9d70fc562e214142b8367948671a4932b10e16219106017709` |
| 首轮集成矩阵主控端 | `18fa6b0dc34263106676de91d19723493f33c58db4abe1994c3236436c52a412` |
| 首轮集成矩阵主机 | `36657612686178cd29f24db0c7883b1c0a4e3d0b69bd06c7893d3bcc9c26b289` |
| 增补异常帧回收后的主控端 | `2916941d6b6486e6254c6aa7cea1720849433d4142dfde13233ddb7a165b4168` |
| 增补异常帧回收后的主机 | `8ba6a439ae0b4b2f243f92453159d03d6e8986160360076f7e0246826f956718` |
| 增补旧主机发送队列控制后的主控端 | `6d0b0d0ee7caf59c38b43792591fd4c5ae453838fae0ead1104e5b01851945cf` |
| 增补旧主机发送队列控制后的主机 | `49d6076f14210e4f92ada7a28cde0c403c2ef1cf74fd271ae55d0b975df003ea` |
| 最终矩阵使用的 relay-fixture | `841eed2b42308091b1b2f3bb4b9ebf93487c12b9abc8d551034bffebae33d37a` |
| 独立 Chromium 对接的主机 debug（最终队列控制版） | `2f560bbaec23b423832d466fefc5f5b89081e08fcd883e761857dbd36c40de8f` |

## 基线与协议

- 合并前以原主线 `ce4c852` 执行格式、Clippy（`-D warnings`）、所有 crate 全目标测试及两个 ELF 依赖检查，107/107 项通过。同一版主控端分别与主线、v0.1.0 主机运行 `client.py traffic` 和原 `a55fe83` 内核的四进程 `proxy`、`recovery` 直连组，均通过。这不是新应用的结果。
- TwinFerry 的 [bin/test-uu](../../bin/test-uu) 通过：118/118 项，无忽略；格式、Clippy、主程序和样例构建、两端 ELF 及依赖树通过。实际 ICE 选中地址、真实 WSS 对端地址和仅管道可见的外层路由提示经过验证。未在 Mac 上验证这些提示能否及时转换为系统排除路由。
- [上传流控](../../transports/uu/docs/transport-contract.md#twinferry-可选的上传流控)仅在两端明确协商时启用。新主控端与原版主机 `client.py legacy` 只发送一次 SYN，未协商额度，真实数据往返。原版主控端与新主机 `traffic direct` 在常规缓冲下通过。新双端 `client.py credit` 在 64 KiB 发送缓冲上限下，先暂停 24 MiB 上传的目标读取，另一条流完成回显后再放行，校验字节数、SHA-256、会话代次、两端流数及错误数，最终复验 17.3 秒通过。
- 协商目标失败、无应答截断、违反信用额度、已结束的目标与无效帧分开验证。损坏的成功应答、进度帧、终止帧或重置帧必须使本机连接失败并向可能存活的目标发 FIN。明确拒绝不重复取消。目标已回包并正常结束时，不把与之交叉的 TLS 尾部写入冒充目标已收；单列未确认字节，业务完整性由内层验证。
- 合成授权默认 600 秒。首次尝试长测时，直连与 TURN/TLS 都在授权到期后收到 `ConnectionResetError: [Errno 104] Connection reset by peer`，未算作长测通过。另行运行 `client.py expiry`，仅将合成主控端令牌有效期设为 10 秒，不注入撤销事件。新旧主机两组均观察到本机状态变为 `expired`、在途连接复位、没有自动登录、重新授权后新请求成功且原请求未重放。稳定性检查使用独立、覆盖完整负载期的合成凭据；不修改产品过期判定。

## 两端持续运行与对照（Rust 传输组件）

用异常帧回收版两端（主控端 `2916941…`、主机 `8ba6a43…`，尚未加入旧主机发送队列调整）分别运行 `client.py soak --seconds 1800` 的 `direct` 和 `tls`。每秒在长连接上回显 64 字节，再建立一次短连接回显 4096 字节，首轮及其后每 30 轮改为 1 MiB。两组均保留长连接的最后一字节，每方向各 70,156,801 字节；每组 1,801 个请求无重放或遗漏，两端失败数均为零，未重建会话。不是桌面端、旧主机或跨网长测。

| 路径 | 长连接 RTT 中位 / P95，ms | 1 MiB 回显最小 / 中位 / 最大，MiB/s | 累计 CPU 主控 / 主机，ms | FD 主控 / 主机 |
|---|---|---|---|---|
| P2P | 0.895 / 2.334 | 1.90 / 45.46 / 73.37 | 7,610 / 6,640 | 15 / 14 |
| TURN/TLS | 1.179 / 2.647 | 5.22 / 44.345 / 82.43 | 8,080 / 6,980 | 15 / 14 |

| RSS（KiB），约第 5 / 15 / 30 分钟 | 主控端 | 主机 |
|---|---|---|
| P2P | 10,884 / 12,096 / 13,068 | 11,680 / 12,196 / 12,740 |
| TURN/TLS | 11,352 / 12,468 / 13,376 | 11,780 / 12,248 / 13,576 |

每组 60 个大回显样本按双向 2 MiB 除以含建连的耗时计算，不是全时段吞吐。61 次资源取样均等到仅剩长连接且没有排空中的流；FD 数不变。CPU 取最后一次 `/proc` 采样，不含 Python 和 TURN 服务。RSS 在上述三个时间点上升，不能据此断言已达稳定上限。

短对照限定在 CPU 0–5，按合并前主线（A）、异常帧回收版（B）、B、A 的顺序运行相同 P2P 负载各 180 秒。四组均收全每方向 7,015,681 字节。大回显吞吐中位数依次为 50.645 / 50.20 / 47.79 / 42.005 MiB/s，长连接 RTT 中位数 0.742 / 0.774 / 0.802 / 0.799 ms，P95 为 1.712 / 1.651 / 1.440 / 3.643 ms。同版本组间也有波动。

## 旧主机的小缓冲限制

原 CI 为冻结 TURN/TCP 发送端，给整个测试容器设置 `--sysctl net.ipv4.tcp_wmem="4096 16384 65536"`。未修改此条件、上传量、超时或成功标准。旧主机默认每流最多缓存 4 MiB 待写数据，无法对该流返还额度，溢出与正常目标结束均为同一种 FIN。SCTP 已确认收包不能证明目标 TCP 已接收。

1. 在相同旧主机上，原版主控端与仅增加路由提示的主控端，按预定交错顺序各运行 6 轮 `traffic direct`。各有 5 轮成功、1 轮在 24 MiB 上传期间触发主机 `last_failure=overflow`。常规缓冲上限 4 MiB 的两组对照各 2/2 通过。样本不代表实网故障率。
2. 单独让目标延后 1500 ms 再读，两版主控端对应旧主机分别接收约 4.38 MB、4.37 MB 后溢出，均返回空响应。协商额度的新双方相同实验收全 25,165,824 字节；正式验证还用事件门控确保另一条流同时可用。
3. 即使新主控端支持流控，旧主机也不会自动获得该能力。旧站点可继续使用；要消除这项限制，需同时使用支持扩展的主机与主控端。增加旧机的缓存预算不构成可靠流控。

历史开发记录（Node.js v24.24.0）：首轮完整 `bin/test-integration --tun-helper /tmp/twinferry-tun --quic` 从历史标签独立编译旧主机，**37/38**。新主机 19/19 通过，旧主机 18/19，唯一失败是 TURN/UDP 通路上的 TCP 业务上传。增补异常帧回收、令牌过期和截断响应验证后，用 `--binaries` 重跑，**39/40**，同一项失败。两次脚本均返回非零，未跳过其余检查。增加旧主机发送队列控制后，同样条件下复测 **40/40**。首轮实际失败输出：

```text
AssertionError: upload: reply=b'', target=None, viewer={'active': 0, 'bytes_received': 65011717, 'bytes_sent': 44071162, 'connecting': 0, 'credited': 0, 'draining': 1, 'failed': 0, 'last_failure': None, 'opened': 12, 'unconfirmed_bytes': 0}, host={'active': 0, 'bytes_received': 43567354, 'bytes_sent': 65011717, 'connecting': 0, 'draining': 0, 'failed': 1, 'last_failure': 'overflow', 'opened': 12}
FAILED /lab/final-build/legacy/release/uu-host: client traffic --route udp
```

## 发送队列与同条件比较

只对未协商上传额度的主机使用基于传输层确认的突发控制，[设计和长 RTT 对照](legacy-upload.md)另列。它缓解普通上传的积压，不能替代目标 socket 的写入确认。额外令目标停读 1500 ms 时，更新后的主控端与旧主机仍出现过溢出。

回环短 RTT 对照保持同一旧主机不变，A 为异常帧修订版，B 增加了旧主机的自适应排队。每次新建会话，按 A、B、B、A 连续执行原 `client.py traffic`。每行对应相同的双核调度集合（常规缓冲 CPU 12–13，小缓冲 CPU 10–11）。12/12 项通过，包括 8 条并发流的双向共 64 MiB 比对、24 MiB 上传摘要、半关闭、慢读、短连接及回收。

| TCP 发送缓冲上限 / 路径 | 双向吞吐 MiB/s，A / B / B / A | 单向上传步骤秒数，A / B / B / A |
|---|---|---|
| 4 MiB / P2P | 23.5 / 59.8 / 44.7 / 35.9 | 0.4 / 0.7 / 0.5 / 0.4 |
| 64 KiB / P2P | 25.6 / 49.5 / 60.6 / 23.0 | 7.9 / 0.5 / 0.5 / 4.6 |
| 64 KiB / TURN/UDP | 24.2 / 48.3 / 53.5 / 26.9 | 10.6 / 0.7 / 0.6 / 6.4 |

上传步骤含载荷准备与调度。共享机器的负载会影响结果，例如历史 64 KiB 综合矩阵中，BDP 版主控端与旧主机的 P2P、TURN/UDP 双向吞吐仅为 6.3、4.9 MiB/s。以上不构成公网性能承诺。

## 原生 arm64 集成复验

执行 [bin/test-integration](../../bin/test-integration) `--binaries /lab/test-bdp --tun-helper ./twinferry-tun --quic`，**40/40 通过，退出状态 0**。旧主机、新主机各 20/20。每台包含 10 组 Rust 双端场景（登录、过期、相应的协商验证、四种路径的传输、远程时延、故障、冻结）和 10 组四进程场景（一次受管线路和三种路径各跑代理、恢复、数据包）。20 次四进程运行均报告 `/opt/node26/bin/node v26.15.1`。之后仅收窄内核允许的运行时范围，再次运行新主机 `managed`，10.1 秒通过。编译所用的 Cargo 清单、锁文件与全部 crate 对照最终源码一致。

使用同一主控端 `6d0b0d0…`，先测旧主机，再测新主机。保持小缓冲上限 64 KiB，CPU 0–9。下表来自各路径各一次的 `client.py traffic`，斜杠前为旧主机，后为新主机。双向吞吐按 8 路并发收发合计 64 MiB 计算；峰值为 Linux 主控端的 `VmHWM` 向下取整。各组均校验 24 MiB 上传摘要，另跑 3 轮各 100 条短连接，确认流和描述符回收。

| 路径 | 双向吞吐 MiB/s | 24 MiB 上传步骤 s | 主控端峰值 MiB |
|---|---|---|---|
| P2P | 57.6 / 34.5 | 0.5 / 10.5 | 15 / 21 |
| TURN/UDP | 53.4 / 21.9 | 0.6 / 8.1 | 21 / 40 |
| TURN/TCP | 49.7 / 34.8 | 8.0 / 8.0 | 21 / 21 |
| TURN/TLS | 49.2 / 58.8 | 8.1 / 7.9 | 14 / 24 |

六组 `packets` 合计 24 组 QUIC、12 组 TCP-over-IP。每格是 P2P、TURN/UDP、TURN/TLS 各跑 IPv4 和 IPv6 得出的 6 个样本范围。CPU 为 `quic.js` 这一 Node 进程的累计时间；IP 模式包含同一次调用中的 TCP 与 QUIC，不含 Python、UU、出口或 TUN helper。

| 主机 | UDP 中的 QUIC ms | IP 中的 QUIC ms | IP 中的 TCP ms | 客户端 CPU（UDP / IP）ms |
|---|---|---|---|---|
| 旧 | 183–257 | 174–261 | 22–57 | 11–26 / 12–36 |
| 新 | 162–184 | 157–179 | 16–18 | 9–14 / 10–17 |

### 单独复核 P2P 吞吐差异

固定主控端换主机，和从合并前主线同时升级两端，是不同的对照。下表仍执行原 `traffic`，每格依次是 A、B、B、A；4 MiB 限定 CPU 12–13，64 KiB 限定 CPU 10–11。固定最新版主控端时，A 为旧标签主机，B 为新主机。更换两端时，A 为合并前主线 `ce4c852` 两端，B 为最终双端。

| 比较 / TCP 发送缓冲上限 | 双向吞吐 MiB/s | 24 MiB 上传步骤 s |
|---|---|---|
| 固定主控端 / 4 MiB | 63.7 / 25.5 / 40.3 / 65.9 | 0.5 / 0.4 / 0.4 / 0.5 |
| 固定主控端 / 64 KiB | 67.7 / 17.9 / 23.1 / 63.9 | 0.5 / 10.6 / 6.9 / 8.1 |
| 更换两端 / 4 MiB | 38.1 / 18.2 / 22.7 / 25.4 | 0.4 / 0.4 / 0.4 / 1.4 |
| 更换两端 / 64 KiB | 未输出 / 13.5 / 41.2 / 24.0 | 失败 / 9.9 / 15.2 / 10.7 |

64 KiB 上限下合并前主线的首轮直接失败，没有打印尾部统计；未用重跑数据补齐。该对照不属于上面的 40 项。

```text
AssertionError: upload: reply=b'', target=None, viewer={'active': 0, 'bytes_received': 65011717, 'bytes_sent': 53187357, 'connecting': 0, 'draining': 1, 'failed': 0, 'last_failure': None, 'opened': 12}, host={'active': 0, 'bytes_received': 52729947, 'bytes_sent': 65011717, 'connecting': 0, 'draining': 0, 'failed': 1, 'last_failure': 'overflow', 'opened': 12}
```

固定主控端时，旧主机触发自适应排队，新主机启用目标写入确认；在上述双核样本里，新主机的并发吞吐更低。为复核从原主线整体升级的影响，在集成矩阵结束后另用 CPU 0–9、4 MiB 常规上限，按 ABBA、BAAB 更换两端。八轮均通过。A 的双向吞吐为 41.8、23.1、13.1、25.5 MiB/s，中位 24.3；B 为 41.7、37.0、21.6、25.4 MiB/s，中位 31.2。单向上传步骤两版中位均为 0.4 秒。多核对照没有复现双核下的差距，但样本离散，不能据此承诺低核机器也无退化。

## 独立对端与受管线路

- 运行 `python3 -IB tests/acceptance.py /lab/p1-build/debug --route ROUTE --chromium CHROME`，直连加 `--retry-card`。在 `mcr.microsoft.com/playwright:v1.65.0-noble` 使用非特权 pwuser、512 MiB 共享内存和 [CI 的用户命名空间规则](../../.github/workflows/uu.yml)。独立 Chromium 与当前主机直连、TURN/UDP、TURN/TCP、TURN/TLS 共 4/4 通过；每条路径均实测五路并发共 20,971,520 字节、错误 DTLS 指纹拒绝、过期重登及重连。直连含设备卡片补传（共两次上传）；其余各一次。主控端未提出流控扩展，收到原版消息。
- 受管线路 `four_process.py managed` 在当前、旧版主机上分别通过。两个名称指向同一 IPv6 回环地址；用 `/proc/net/tcp6` 与实际进程持有的 socket 对照，确认强制直连由本地入口拨号，强制代理由指定的 Linux 出口进程拨号。HTTP 503 不改线，已收到部分响应时由目标提前关闭会复位应用连接、记录 `ERR_INCOMPLETE_RESPONSE` 且不重放。
- 主机退出后新请求走同一 TLS 身份的备用 TCP；主机恢复后首选 UU。强制结束 `uu-client` 后本地端口与 runID 不变，替换期间备用 TCP 继续服务。锁定失效的 UU 不回落直连或备用。注入网络标识变化后重选线路策略；全局直连下的固定 TCP 回环目标仍由 Linux 出口拨号。备用 TCP 不是 Cloudflare 服务。
- 双栈 UDP 从零长度到 32,769 字节，真实 Linux TUN 的 ICMPv4/ICMPv6 各满 MTU 1280 字节，验证双向回包、会话有序结束、取消及设备释放。真实 aioquic 在同一映射上校验每个协议和地址族 262,150 字节的双向载荷，检查 UU 自身字节增量。IP 路径使用两端真实 Linux TUN，并另跑内层 TCP；与 [Linux 数据面](linux-tun.md)及[受控网络](network.md)的检查互补。

## 真实双组件、离线双线路

[双线路检查](../../transports/uu/tests/dual.py)在原生 Linux arm64、Node.js 26.15.1 上复验 **2/2 通过**。当前主机 P2P、旧主机 TURN/TLS 分别观察到 7、9 次本地 WSS 升级。重新离线构建的两版主机、主控端与 relay-fixture 均与上文最终矩阵的 SHA-256 一致。另从校验过的 Linux arm64 统一出口包提取官方 cloudflared 2026.12.2（SHA-256 `4dcab96c353485a9b7f3919c2762f2875560553469460c821a696b6f16e2d947`）和 twinferry-tun（`f23e272d74b836fc5b685520178253afc53c76e5c3ac1ea16e59033a763d109a`）。合成边缘只在独立容器的 `edge.twinferry.test:443` 监听，测试证书不进入宿主信任。

- TCP：UU 主机退出后新连接命中 Cloudflare；仅中断 WSS 边缘、保留 cloudflared 监听时，新连接命中 UU。两条正在传输的请求都明确失败，目标仅各收到一次。双线路不可用时拒绝强制代理；仅 Cloudflare 可用时，锁定离线 UU 仍然拒绝。恢复后按策略选路。控制台所报线路与实际目标 socket 的进程归属相符，切换期间入口运行代次、PID、监听端口和两辅助程序 PID 未变。
- 本地控制桥：[测试客户端](../../core/test/fixtures/bridge.js)要求 TLS 1.3、ALPN `twinferry/local-2` 和 `TLS_CHACHA20_POLY1305_SHA256`。通过证书验证并逐字节比对本代叶证书后，发送 32 字节令牌，收到成功应答才发 IP 请求。检查事件记录不包含桥证书或令牌。
- IP：经控制桥建立的三条会话依次走 UU、Cloudflare、UU。核对实际持有 TUN 的 helper 是对应出口进程的子进程。每次故障确认旧连接、helper 及独占 Linux TUN 释放才重建。UU 恢复不强迁现有 Cloudflare 会话。每组分别收发 12,800 字节，含 5 轮 IPv4/IPv6 各 1280 字节的 ICMP 校验。每次建立会话时观察到 5,440 个排除前缀，含回环地址；网络标识变化后仍可收发。停止后辅助程序及 WSS 连接释放。
- 此检查的包源为脚本，不安装 Mac 路由。云端 WSS 边缘和连接器由测试程序代替，不代表真实 Access 账号、Cloudflare 网络或公网 UU 控制面验证。
- 单独复验 [cloudflare-edge.js](../../core/test/fixtures/cloudflare-edge.js) 原入口，9 条会话完成并释放。TCP 262,144 字节；双栈 UDP 长度分别覆盖 0、1、1,200、16,384、32,000 字节。QUIC 和内层 TCP 每组各用四条并发流，每方向合计 262,150 字节。IPv4 / IPv6 单次耗时：QUIC 经 UDP 198 / 235 ms，经 IP 246 / 277 ms，TCP 经 IP 25 / 16 ms。

## 复现及边界

按[离线实验说明](../../transports/uu/docs/testing.md)准备锁文件依赖、回环应用、临时卷和独立网络空间。仓库根执行：

```sh
bin/test-uu
cc -std=c11 -O2 -Wall -Wextra -Werror networking/packet/linux/tun.c -o /tmp/twinferry-tun
bin/test-integration --tun-helper /tmp/twinferry-tun --quic
```

实测属于真实组件离线互通，不是跨地区 UU 或 Cloudflare、Apple Packet Tunnel、官方 Mac 客户端、新签名安装包验收。真实 UU 扫码、设备占用、运营商路径和跨网络恢复仍需单独授权与用户参与；[合仓前记录](../../transports/uu/docs/acceptance.md)仅用于追溯。
