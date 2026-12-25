# UU 独立端到端验收 · 2026-12-24

环境、权限和单项命令的工作目录见[测试准备](testing.md)。修改账号、信令、主控或流量边界时，按下列分组选择真实组件与合成服务的对应场景。涉及桌面管理器或内核时还需[跨单元互通](../../../docs/uu-e2e.md)。历史工作树结果按构件摘要识别，不补记为提交上的执行。

## 独立 WebRTC 端到端检查

### 主控接收主动应答 · 2026-12-25

在 OrbStack 原生 arm64 的 `--network none` 环境，使用 Rust 1.100.1 构建 [viewer-fixture](../crates/uu-rtc/examples/viewer-fixture.rs)。[Chromium 应答端](../tests/answerer.js)由 Playwright 1.65.0 镜像中的非 root 浏览器运行，使用回环 STUN。运行 `python3 -IB tests/answerer.py /path/to/target/debug --chromium "$CHROME"`。只在管道内交换合成描述，不输出原文。

- 基线 `a2967b0` 配同一测试夹具：Chromium 选择 `active`，主控在解析应答时返回 `Error: Description`。旧 Linux 主机和当前自建主机都回复 `passive`，因此仅测试这两者看不到此缺陷。
- 修复后工作树：浏览器实际完成 DTLS、SCTP、DCEP，观察到 CONTROL 和 FILE 是两条不同的奇数编号可靠有序通道，双向 DATA 内容一致。单独更换应答中的证书指纹，主控返回 DTLS 错误，浏览器未收到任何数据通道。MID 不符、额外媒体段、缺少或不确定的角色仍拒绝。
- `bin/test-uu` 通过（118 项，含格式、Clippy 及两端依赖核对）。新主控分别对当前主机及由原提交 `f0147e5` 独立构建的主机运行 `tests/client.py`，直连 credit / legacy 与 TURN/TLS traffic 均通过。没有部署远端，也不能把独立浏览器的应答等同于某一官方客户端版本的实际应答。

### 官方 macOS 被控端：会话阶段基线 · 2026-12-25

Mac 主控使用本地临时签名 arm64 1.0.0 工作树包（DMG SHA-256 `9e6db4b4ed215ff075991aa9870cc0959e58ed85bf0044f732be902ab49e9bd9`）。没有改变远端或采集真实 SDP。此前的错误在应答解析或候选处理阶段，无法仅凭旧错误确定对端具体字段。

- 释放官方主控的原映射后，修复版内置主控实际进入 `session=connected`，`generation=1`，选中 `relay`。这证明会话已建立，不代表目标 TCP 已打开。
- 通过原代理入口发起 HTTPS CONNECT，返回 HTTP 502。采样见 `target_state=timeout`、`opened=0`、`last_failure=timeout`。未确认收到可关联的映射成功应答，不能据此判定是远端拒绝、帧格式差异还是未及时收到应答。不要通过放宽证书校验或重放业务排障。
- 已自动停止内置 UU 入口、恢复原监听并关闭该入口的自动启动。用户重新启用官方映射后，HTTPS CONNECT 和 SOCKS5h 均实际返回 200，证书和页面内容通过。独立 Cloudflare 入口的监管者、监听进程及运行代次保持不变。**该版未通过接管**，后续结果见[官方 macOS 端口映射实测](official-macos.md)。

### 主机接收浏览器发起的会话

使用只有回环网络的临时容器（`--network none`）。复制源码默认构建的 `uu-host`、`examples/direct-fixture`、`examples/relay-fixture`、`tests` 目录和 `crates/uu-identity/assets`（保持相对路径）。运行用户须有可用的 Chromium 沙箱，可使用 Playwright 容器的 `pwuser` 与支持用户命名空间的 seccomp 配置。下例假设 `CHROME` 为 Chromium headless shell 的绝对路径；可安装 `zbar-tools` 并加 `--decode-qr` 独立解码合成二维码。

```sh
python3 -IB tests/acceptance.py /path/to/target/debug --chromium "$CHROME" --route direct --retry-card || exit 1
for route in udp tcp tls; do
  python3 -IB tests/acceptance.py /path/to/target/debug --chromium "$CHROME" --route "$route" || exit 1
done
```

- [合成账号服务](../tests/direct.py) 独立核对登记、请求签名、二维码确认、登录、设备列表和建房请求。只有完整二维码已到控制终端才确认。验证错误签名、无终端、503 重试、冷启动和过期后重新登录。
- 核对上传的 PNG 与仓库资源一致，文件服务只收到文件令牌。默认只上传一次；`--retry-card` 让首次上报返回 503，并将补传响应延迟到独立浏览器确认 TCP 回显之后。重启、重新建房、同账号重扫均不重复上传。
- [WSS 房间](../crates/uu-signaling/examples/direct-fixture.rs) 负责服务端确认、工具请求和信令路由。它只向本地浏览器开放一次性测试入口。浏览器侧的 [viewer.js](../tests/viewer.js) 独立生成 Offer、数据通道和 protobuf 映射请求，不调用主机编码器。使用本地 STUN；中继用例强制主机走本地 TURN。
- 测试包含增量候选、五路并发、128 KiB DATA、错误目标、错误通道、Echo、媒体段拒绝、错误指纹、同一设备重新上线。浏览器对接收数据逐字节比对，Linux 侧核对实际目标连接数和路由状态。

### 不带任何配置的固定源包

**不得用发行二进制跑上述登录测试。** 使用临时目录创建只指向回环的专用测试包；测试容器还需按相对路径提供 `crates/uu-identity/src/netease.json`：

```sh
python3 -IB tests/packaged.py /tmp/test-issuer
UU_TRANSPORT_APPLICATION=/tmp/test-issuer/application.json \
  cargo build --offline --locked --workspace --bins --examples --target-dir /tmp/fixed
# 将测试证书仅加入本次一次性测试容器的信任根，见下文。
python3 -IB tests/acceptance.py /tmp/fixed/debug --chromium "$CHROME" --issuer /tmp/test-issuer
```

这个场景使用无默认外网路由、独立的 Docker internal 网络，使标准 ICE 模式有可用的非回环接口。WSS 独立验证证书，运行前须将 `/tmp/test-issuer/server.pem` 安装为**仅此一次性容器**的受信测试证书（例如放在原本不存在的 `/etc/ssl/cert.pem`）。不得改宿主机信任。可在同一内部网络的另一容器提供 TCP echo 端口 18081，并加 `--lan <测试容器名>` 校验 Linux 侧解析和跨容器转发。结束后销毁测试凭据、容器和网络。

## uu-client 与主机互通

[client.py](../tests/client.py) 启动一对真实的 `uu-host` 和 `uu-client` 进程、[合成账号服务](../tests/direct.py)和用 Python 独立实现的 [WSS 房间](../tests/room.py)，只需要 Python 3.10+ 和 OpenSSL。被测主机由 `--host` 指定，**发布前必须使用[已核实的 v0.1.0 原提交](../../../docs/history-e2e.md#无标签克隆和原版主机)单独构建的主机，不含当前工作树的改动**，同一份源码构建的两端互通不能证明兼容已安装的主机。在 `--network none` 的一次性容器中将 `HOST` 设为该测试二进制绝对路径。下面的 `target/` 必须位于可写的临时源码副本，冻结用例还需本节所列的发送缓冲设置：

```sh
export CARGO_TARGET_DIR="$PWD/target"
cargo build --locked --release -p uu-client -p uu-host
cargo build --locked --release -p uu-rtc --example relay-fixture
run() { python3 -IB tests/client.py "$@" --host "$HOST" --client target/release/uu-client --relay target/release/examples/relay-fixture; }
run login && run expiry && run legacy && run faults && run far --route udp && run frozen --route tcp
for route in direct udp tcp tls; do run traffic --route "$route"; done
```

| 分组 | 覆盖 |
| --- | --- |
| `login` | 版本与能力、二维码只写入管道、取消与互斥、登录后自动连接、设备列表与离线设备、实例互斥、运行中授权失效、连接中更换登录、看不到设备的账号、退出登录、不重复登记、日志不含账号内容。加 `--decode-qr`（需 `zbar-tools`）独立解码二维码 |
| `expiry` | 主机授权有效时让主控端合成令牌 10 秒后过期，不注入撤销事件。检查在途连接失败、不会自动扫码、重新授权只恢复新请求 |
| `legacy` | 仅旧版主机。带可选上传流控提议的 SYN 只建立一次映射，回复普通 ACK，业务真实回显，协商计数为零 |
| `credit` | 仅新版主机。目标暂停读取 24 MiB 上传，确保此时另一路可以回显，再放行并核对完整字节数与 SHA-256、会话代次、协商及失败计数 |
| `traffic` | 实际路径报告、会话建立前接入的连接、并发双向大流量逐字节比对、应用先关闭写方向、慢读、大上传、数百条短连接、目标拒连与恢复、描述符和主机流回收 |
| `faults` | 主机被强制结束、只丢失一端信令、账号看不到设备、主机拒绝或不应答、恢复后只有新请求到达目标、正常结束后主机立即重新上线、停止后无监听 |
| `far` | 客户端到 TURN/UDP 服务器的往返为 150 毫秒时，首次协商即成功 |
| `frozen` | TURN/TCP 路径在大量上传时无声中断、写入被阻塞，客户端仍能发现并在新路径上恢复。容器需加 `--sysctl net.ipv4.tcp_wmem="4096 16384 65536"` |
| `soak` | 可选 Linux 长测，`run soak --seconds 1800 --route direct` 或 `--route tls`。保持一条连接，每秒校验一次双向载荷及另一次短连接，按相同活动连接数采样两端 CPU、常驻内存和描述符。每 30 次记录一次 1 MiB 双向回显吞吐。默认集成检查不含此组 |

## 真实 UU

上述验证不能代替官方客户端实测。仅在用户确认并参与的测试中，使用指定的 Mac、专用账号、一次性 Linux 主机和明确的 TCP 测试目标。不要读取原版客户端的账号文件、凭据或其他应用配置。不要保存二维码、真实设备标识、令牌、密钥、SDP 或 ICE 凭据。

1. 运行待交付的固定源包。首次扫码只在用户控制终端进行，账号文件应为 0600、默认目录 0700。无终端运行 `uu-host run` 时检查 `status` 的授权和房间上线状态。
2. 官方 Mac 客户端打开该设备的「端口映射」，在面板里分别映射 Linux 本机和另一台测试主机的 TCP 服务。保持面板打开，核对实际 HTTP 请求标识和响应，验证多路并发、双向大数据及转发字节计数。
3. 区分 `p2p` 和 `relay`，以实际候选对为准。若需模拟直连受限，须另行确认且只在临时 Linux 网络命名空间操作，不改变服务端下发的凭据；放行房间信令下发的 ICE 服务器端口（2026-12-24 观察到 UDP 2480 和 2580），否则中继也会失败。确认断开和再次上线能恢复新请求，不要求原 TCP 迁移。
4. 收尾只清理本次测试资源，账号内设备由用户自行处理，不自动解绑。验收记录只保留脱敏结论、路由、代次和计数。

### uu-client

同样需要用户确认并亲自扫码，使用从 [Mac 构建脚本](../scripts/package-macos.sh)得到的正式组件和单独的状态目录，不退出、不读取官方客户端。Linux 端使用原项目发布的 v0.1.0 主机，不更新、不改配置。

1. `login` 后核对授权文件 0600、目录 0700。`devices` 应列出目标主机，核对名称和在线状态与官方客户端一致。
2. `run` 后确认 `session=connected`，记录 `route`。经 `--target` 访问带实例标识的 HTTP 服务，核对响应与 Linux 侧日志。重启进程，确认无需扫码。
3. 停止再启动主机，确认进行中的请求明确失败，会话代次加一后新请求成功。官方客户端正在使用同一台主机时，确认显示 `device_unavailable`，关闭官方映射面板后自动连接。运行官方客户端的 Mac 正被远程控制时，它的「端口映射」按钮不可用（4.51.0，2026-12-24），需要先断开远控。
4. `logout` 后确认会话断开、官方客户端不受影响。账号中新增的设备由用户自行处理。

当前 TwinFerry 尚未在真实账号和对外网络上验收。此前独立项目的[原始记录](legacy-e2e.md)只用于辨认旧端条件。

## 构件依据

测试在 OrbStack 的独立原生 Linux arm64 容器（`--network none`）中运行。Rust 1.100.1，Node.js 26.15.1 LTS，Python 3.11.2；Chromium 独立检查用 Playwright 镜像中的 Python 3.12.3。源码来自 Git 归档及本次工作区的运行文件副本，设置隔离的 HOME、XDG 与 TUNNEL 状态目录。依赖按 Cargo.lock 校验后离线构建。使用回环应用描述、公开测试证书、每次新建的合成账号服务、WSS 房间及可选 TURN。没有读取用户账号或使用远端控制服务。

本次样本中的旧主机来自合仓时的本地标签 `legacy/uu-transport/v0.1.0`，独立检出提交 `f0147e55583e8eca0d2e586cca447f2c0a88c9b1` 的 Cargo 工作区。**新旧组件标称版本均为 0.1.0**，不能仅凭版本输出认定互通对象。下列 SHA-256 区分本次 Linux 回环验证构件，不是正式分发包的摘要。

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
- TwinFerry 的 [bin/test-uu](../../../bin/test-uu) 通过：118/118 项，无忽略；格式、Clippy、主程序和样例构建、两端 ELF 及依赖树通过。实际 ICE 选中地址、真实 WSS 对端地址和仅管道可见的外层路由提示经过验证。未在 Mac 上验证这些提示能否及时转换为系统排除路由。
- [上传流控](transport-contract.md#twinferry-可选的上传流控)仅在两端明确协商时启用。新主控端与原版主机 `client.py legacy` 只发送一次 SYN，未协商额度，真实数据往返。原版主控端与新主机 `traffic direct` 在常规缓冲下通过。新双端 `client.py credit` 在 64 KiB 发送缓冲上限下，先暂停 24 MiB 上传的目标读取，另一条流完成回显后再放行，校验字节数、SHA-256、会话代次、两端流数及错误数，最终复验 17.3 秒通过。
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

## 发送队列与同条件比较

只对未协商上传额度的主机使用基于传输层确认的突发控制，[设计和长 RTT 对照](legacy-upload-e2e.md)另列。它缓解普通上传的积压，不能替代目标 socket 的写入确认。额外令目标停读 1500 ms 时，更新后的主控端与旧主机仍出现过溢出。

回环短 RTT 对照保持同一旧主机不变，A 为异常帧修订版，B 增加了旧主机的自适应排队。每次新建会话，按 A、B、B、A 连续执行原 `client.py traffic`。每行对应相同的双核调度集合（常规缓冲 CPU 12–13，小缓冲 CPU 10–11）。12/12 项通过，包括 8 条并发流的双向共 64 MiB 比对、24 MiB 上传摘要、半关闭、慢读、短连接及回收。

| TCP 发送缓冲上限 / 路径 | 双向吞吐 MiB/s，A / B / B / A | 单向上传步骤秒数，A / B / B / A |
|---|---|---|
| 4 MiB / P2P | 23.5 / 59.8 / 44.7 / 35.9 | 0.4 / 0.7 / 0.5 / 0.4 |
| 64 KiB / P2P | 25.6 / 49.5 / 60.6 / 23.0 | 7.9 / 0.5 / 0.5 / 4.6 |
| 64 KiB / TURN/UDP | 24.2 / 48.3 / 53.5 / 26.9 | 10.6 / 0.7 / 0.6 / 6.4 |

上传步骤含载荷准备与调度。共享机器的负载会影响结果，例如历史 64 KiB 综合矩阵中，BDP 版主控端与旧主机的 P2P、TURN/UDP 双向吞吐仅为 6.3、4.9 MiB/s。以上不构成公网性能承诺。

## 原生 arm64 两端负载

使用同一主控端 `6d0b0d0…`，先测旧主机，再测新主机。保持小缓冲上限 64 KiB，CPU 0–9。下表来自各路径各一次的 `client.py traffic`，斜杠前为旧主机，后为新主机。双向吞吐按 8 路并发收发合计 64 MiB 计算；峰值为 Linux 主控端的 `VmHWM` 向下取整。各组均校验 24 MiB 上传摘要，另跑 3 轮各 100 条短连接，确认流和描述符回收。

| 路径 | 双向吞吐 MiB/s | 24 MiB 上传步骤 s | 主控端峰值 MiB |
|---|---|---|---|
| P2P | 57.6 / 34.5 | 0.5 / 10.5 | 15 / 21 |
| TURN/UDP | 53.4 / 21.9 | 0.6 / 8.1 | 21 / 40 |
| TURN/TCP | 49.7 / 34.8 | 8.0 / 8.0 | 21 / 21 |
| TURN/TLS | 49.2 / 58.8 | 8.1 / 7.9 | 14 / 24 |

### 单独复核 P2P 吞吐差异

固定主控端换主机，和从合并前主线同时升级两端，是不同的对照。下表仍执行原 `traffic`，每格依次是 A、B、B、A；4 MiB 限定 CPU 12–13，64 KiB 限定 CPU 10–11。固定最新版主控端时，A 为旧标签主机，B 为新主机。更换两端时，A 为合并前主线 `ce4c852` 两端，B 为最终双端。

| 比较 / TCP 发送缓冲上限 | 双向吞吐 MiB/s | 24 MiB 上传步骤 s |
|---|---|---|
| 固定主控端 / 4 MiB | 63.7 / 25.5 / 40.3 / 65.9 | 0.5 / 0.4 / 0.4 / 0.5 |
| 固定主控端 / 64 KiB | 67.7 / 17.9 / 23.1 / 63.9 | 0.5 / 10.6 / 6.9 / 8.1 |
| 更换两端 / 4 MiB | 38.1 / 18.2 / 22.7 / 25.4 | 0.4 / 0.4 / 0.4 / 1.4 |
| 更换两端 / 64 KiB | 未输出 / 13.5 / 41.2 / 24.0 | 失败 / 9.9 / 15.2 / 10.7 |

64 KiB 上限下合并前主线的首轮直接失败，没有打印尾部统计；未用重跑数据补齐。该对照不属于[跨单元集成矩阵的 40 项](../../../docs/uu-e2e.md#原生-arm64-集成复验)。

```text
AssertionError: upload: reply=b'', target=None, viewer={'active': 0, 'bytes_received': 65011717, 'bytes_sent': 53187357, 'connecting': 0, 'draining': 1, 'failed': 0, 'last_failure': None, 'opened': 12}, host={'active': 0, 'bytes_received': 52729947, 'bytes_sent': 65011717, 'connecting': 0, 'draining': 0, 'failed': 1, 'last_failure': 'overflow', 'opened': 12}
```

固定主控端时，旧主机触发自适应排队，新主机启用目标写入确认；在上述双核样本里，新主机的并发吞吐更低。为复核从原主线整体升级的影响，在集成矩阵结束后另用 CPU 0–9、4 MiB 常规上限，按 ABBA、BAAB 更换两端。八轮均通过。A 的双向吞吐为 41.8、23.1、13.1、25.5 MiB/s，中位 24.3；B 为 41.7、37.0、21.6、25.4 MiB/s，中位 31.2。单向上传步骤两版中位均为 0.4 秒。多核对照没有复现双核下的差距，但样本离散，不能据此承诺低核机器也无退化。

## Chromium 独立对端

- 运行 `python3 -IB tests/acceptance.py /lab/p1-build/debug --route ROUTE --chromium CHROME`，直连加 `--retry-card`。在 `mcr.microsoft.com/playwright:v1.65.0-noble` 使用非特权 pwuser、512 MiB 共享内存和 [CI 的用户命名空间规则](../../../.github/workflows/uu.yml)。独立 Chromium 与当前主机直连、TURN/UDP、TURN/TCP、TURN/TLS 共 4/4 通过；每条路径均实测五路并发共 20,971,520 字节、错误 DTLS 指纹拒绝、过期重登及重连。直连含设备卡片补传（共两次上传）；其余各一次。主控端未提出流控扩展，收到原版消息。
