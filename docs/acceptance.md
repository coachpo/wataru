# UU Transport 验收记录

2026-12-23。受测版本包含 UU Transport `e53f5d4c0558b949ece1fa78432d5e7316db9610` 对应的代码及当时的工作树改动，配套 simple-tunnel 为 `dbbd339`。合成应用和 Provider 基线是独立的历史测试，不代表正式包的实测结果。复核见[测试指南](testing.md)、[协议契约](transport-contract.md)和[接入边界](architecture.md#接入边界)。

**正式包在专用账号上完成真实 UU 设备登记、无配置扫码登录、房间上线、直连和中继四进程 HTTP 转发、同设备重扫及容器冷启动。** 范围是同一台 Mac 和其中的 OrbStack Linux ARM64 容器，不是两个独立公网环境。[真实联调](#真实-uu-联调)与[离线契约](evidence/official-contract.json)分别记录。项目不是网易官方客户端，与网易公司没有关联或授权。

## 验收概览

| 项目 | 状态 | 证据及范围 |
| --- | --- | --- |
| 范围与依赖 | 已确认 | [传输依赖](architecture.md#传输依赖)与[接入边界](architecture.md#接入边界)分别说明网络组件和真实服务的验证条件。 |
| 工作空间 | 已完成 | 8 个 crate，Cargo.lock，双入口。Linux ARM64 与 Mac ARM64 通过格式、编译、Clippy 严格检查；另对两种 x86_64 目标执行 Clippy 和测试。Rustdoc 严格文档构建通过。 |
| 身份与信令 | 真实登记、上线、1120 失效及重登通过 | [正式应用描述](../crates/uu-identity/src/netease.json)、[Direct 接口](../crates/uu-identity/src/api.rs)、[房间测试](../crates/uu-signaling/tests/room.rs)、[进程检查](../tests/direct.py)覆盖登记、签名、授权、上线和信令。另见[删除设备后的真实联调](#删除-linux-设备后的授权失效与恢复)。 |
| 纯数据 RTC | 离线及本次真实联调通过 | [Peer](../crates/uu-rtc/tests/peer.rs) 3 MiB 双端逐块回传、拒绝媒体及未绑定证书。[虚拟 NAT](../crates/uu-rtc/src/nat_tests.rs) 验证 STUN 直连和对称 NAT 下 TURN 选路。真实房间协商后，双端均已传输业务数据。 |
| 可靠映射 | 已完成 | 21 项映射行为测试，包含反向响应、双向 FIN、尾部额度、拒绝、慢读、单槽并发、拨号期间撤销、早到 RST、代际隔离。另有信令排空、SIGKILL 后恢复与跨进程验证。 |
| simple-tunnel | 离线及本次真实联调通过 | [真实四进程](#真实-uu-联调)核对 HTTP 与目标记录。[隔离四进程](#mac-到-linux-四进程联调)覆盖 Direct 和 Provider 两种模式、在途截断、重连与资源释放。Linux 容器内另验错误凭据、目标限制及不同中继模式。 |
| 网络依赖 | 已完成 | 四个目标均不依赖媒体传输栈。详见[纯数据传输检查](#纯数据传输检查)。 |
| 平台 / 控制台 | 原生及隔离验证通过 | 两个系统各两种指令集，Mac 通用版签名检查通过。Mac 原生 Node 与 Rust 客户端已联合接入 Linux 容器内 Rust 主机和 Node 出口。Swift 63/63、控制桥及应用构建属于 simple-tunnel 基线，此次未改动或重测 Swift。 |
| 真实 UU 网络 | 本次环境下直连、中继均通过 | [真实联调记录](evidence/uu-live.json)核对双端实际选路、四进程响应、Linux 目标记录、旧流截断及新代恢复。中继场景只在测试容器的网络命名空间限制直连。 |

## 设备卡片

### 离线验证

以 `c15251f` 为基线的本次卡片实现仅在断网的 OrbStack Linux ARM64 容器中复验，未重新连接真实 UU 服务。下节展示结果仅对应当时的发行包。

- [Direct 夹具](../tests/direct.py)验证签名、文件令牌隔离及 PNG 字节一致性。固定回环签发源下登录、运行和重新配对合计上传一次。源码默认回环包在 `--retry-card` 场景首次提交收到 503，建房后补传成功，共两次；等待文件服务响应时 HTTP 和二进制转发均通过。
- 独立检查确认摘要格式、旧记录更新、并发重扫时过期授权不能提交卡片，以及文件服务错误不撤销账号。Provider 直连回归和[网络依赖检查](../tests/network-only.sh)通过。

### 历史发行包展示验收

2026-12-23，使用正式应用描述构建的 macOS 通用版与 Linux ARM64、AMD64 包均通过 SHA-256 校验，macOS 两个切片通过临时签名检查。两份 Linux 二进制均包含[同一张 PNG](../crates/uu-identity/assets/port-mapping.png)，在隔离环境通过 `version`、`status` 和 `check-config`。

真实联调使用同一台 Mac 上的原生 ARM64 客户端与 OrbStack Linux ARM64 非 root 主机（受测主机包 SHA-256：`f8c6a42b4dd3eb5edc471fd992ed945379dcdbed977be70270bdd67425d35615`）。两端分别在新状态目录扫码。主机的同步记录与安装、设备、账号和 PNG 的联合摘要匹配。**用户在官方 UU 远程的设备列表中确认「该设备仅支持端口映射」完整清晰。** 未记录查看卡片的客户端平台或版本，也未测试远程桌面。

此次直接映射 TCP 到容器回环 HTTP 目标，不经过 simple-tunnel。主机重启前后双方均选中 `p2p`，两个不同的随机请求各返回一次 HTTP 200，响应实例和路径匹配，流排空且失败数为零。重启期间客户端收到两次 `account API rejected request (code 2001)` 后自动恢复，无需重扫；卡片摘要文件的修改时间未变。未强制中继。已清理临时进程、容器和本地授权，未删除账号内设备。

## 真实 UU 联调

使用专用账号和两端独立的空状态目录。Linux 主机为非 root 用户，通过容器内部回环 OpenSSH PTY 登录，未向宿主发布端口；Mac 客户端在本地终端登录。两端均用内置固定源，不提供账号配置、签名覆盖或本地身份提供者。两端状态为 `authorized`，私有目录 0700，账号及锁文件 0600。退出 SSH 后，无终端的主机仍可独立上线；客户端只连接与本次 Linux 登记匹配的在线设备。

首次联调发现，主机已在 `devices` 上线且可以配对，但等待期间本机仍显示 `pairing`。真实 `room_info` ACK 直接返回带 `room_id` 和 `publisher` 的对象，原夹具只返回带 `success` 的数组。[修复](../crates/uu-signaling/src/room.rs)仅对匹配请求确认上线，不以此放行控制或映射。[回归用例](../crates/uu-signaling/tests/room.rs)在修复前复现漏通知，修复后同时验证两类成功确认、无关确认和空对象。重建后实测首次上线、对端离开和容器冷启动均能在配对前报告 `signaling=online / session=waiting_peer`。

四进程接线为 Mac `127.0.0.1:18080` → `client.js` → 回环 `uu-client` ⇄ UU 信令协商的数据通道 ⇄ Linux `uu-host` → `server.js` → `127.0.0.1:8080`。内层使用一次性测试证书和认证值，出口仅允许此目标。[脱敏记录](evidence/uu-live.json)将首次构建与最终交付包分开。下表均为最终包，代次顺序为客户端、主机。每个完成的 HTTP 200 均匹配 Linux 目标生成的实例和随机请求路径，目标只记录一次，双端字节数增加且流排空。

| 场景 | 双端选路 | 代次 | 结果 |
| --- | --- | --- | --- |
| 自然选路 | `p2p` | 1、1 | 建房、加入、纯数据协商和 HTTP 转发通过。 |
| 同设备主动重扫 | `p2p` | 3、2 | 已开始的响应被截断，目标确认旧连接关闭。主机进程未重启，重扫后同一设备重新上线，新请求成功，旧业务未重放。 |
| 用户空间冷启动 | `p2p` | 1、1 | 销毁并重建 Linux 容器，保留专用状态卷，重启 Mac 进程。授权文件未重写，不重新登记或扫码，HTTP 通过。不是物理重启。 |
| 直连受限 | `relay` | 1、2 | 仅在本次 Linux 网络命名空间限制直连 UDP 检查，重新配对后双方均选中中继。使用房间下发的 ICE，未注入合成票据或第三方中继。临时规则已移除。 |

中继结果来自双端实际选中的候选对，不由地址猜测节点归属。首次测试中，过宽的 UDP 限制也会造成 `data session establishment timed out`；收窄至直连检查后验证了中继。重建期间观测到 `account API rejected request (code 2001)`，进程退避后恢复。未将其计作账号失效。

### 删除 Linux 设备后的授权失效与恢复

**实测收到 1120，保留原设备登记即可重扫恢复。** 本次使用新的隔离状态，手机端只删除 Linux 测试设备，未删除 Mac 设备。此项与上表的主动重扫是两次独立实验。Linux 使用临时诊断构建区分账号 API 返回码和信令事件，Mac 使用发行包；[脱敏记录](evidence/uu-live.json)见 `linux_device_deletion`，代次顺序为 Mac、Linux。

1. 删除前，Linux 设备列表接口返回 `HTTP 200 / code 0`。双端直连，首个四进程请求返回 HTTP 200。删除时第二个响应尚缺一个字节，连接中断，Linux 目标确认关闭。双端从第 1、1 代短暂重连到第 3、2 代，仍显示 `connected / p2p`。这不代表旧授权仍有效，也未验证该窗口内业务是否可用。
2. Mac 设备列表中已找不到原主机。Linux 诊断进程在删除前取得当时有效的授权，确认删除后才发送一次 `GET /api/v1/device/list`，实际返回 **`HTTP 400 / code 1120`**。未观察到信令直接推送 1120。Linux 本地授权变为 `expired`，主机进入 `waiting_login`，Mac 收回映射监听，离线请求未到达目标。随后 Mac 授权也变为 `expired` 并进入 `waiting_login`；未取得 Mac 端的原始拒绝码，不能断言也是 1120。
3. 不清空状态，先通过 SSH PTY 重扫 Linux。原主机进程恢复到 `online / waiting_peer`，设备列表接口恢复为 `HTTP 200 / code 0`。失效后和重扫后核对的 `client_id`、`system_id`、`machine_guid`、`device_id` 均与首次登记一致。两次登录兑换成功，登记接口只调用一次。
4. 此时 Mac 仍需单独重扫。确认后，原配置匹配同一在线设备，四个进程均未重启即恢复直连（第 5、3 代）。最后换用未加诊断的发行版 `uu-host`，沿用同一授权，无需扫码再次上线。两次恢复后的新请求均返回 HTTP 200，目标各记录一次，旧请求没有重放。

## 纯数据传输检查

| 条件 | 复核结果 |
| --- | --- |
| N1 应用能力 | 生产源码及两个入口未引入远控、桌面升级、采集、输入、远程终端、文件传输、剪贴板或电源操作。仅显式本地登录使用控制终端；映射通道只分派协议定义的流事件，不传输屏幕占位图。 |
| N2 系统依赖 | [检查脚本](../tests/network-only.sh)使用各目标的 Cargo 依赖树、ELF/Mach-O 文件头和链接依赖。两种 Linux 架构的主机程序依赖 libc、libm、libgcc_s，x86_64 另列动态加载器。macOS 两个客户端切片只链接 libiconv 和 libSystem；无 X11、GTK、音视频框架。 |
| N3 无媒体协商 | 只生成和接受单一 application 段。实际 DTLS 连接在建立 SCTP 前检查未选择 SRTP；没有媒体轨及媒体收发器。 |
| N4 依赖树 | 四个目标均直接使用 ICE、DTLS、SCTP 和 DataChannel，依赖树不含 `webrtc`、`webrtc-media`、`rtp`、`rtcp`、`webrtc-srtp` 或 `interceptor`。DTLS 库可识别 SRTP 扩展，不实现 SRTP 传输。 |

## 工具与平台

Rust/Cargo 1.100.1，临时源码副本，Cargo 锁定依赖且离线执行。Linux 离线检查使用 OrbStack 一次性 Debian 12 容器（基于 `node:24-bookworm`，`--network none`）。Mac 为 Apple Silicon、macOS 26.7.3，原生进程使用隔离状态。两端 Node 24.24.0。下表测试数对应源码默认构建，依赖检查对应正式产物。真实联调另用可联网的专用容器。

| 目标 | 验证 |
| --- | --- |
| aarch64-unknown-linux-gnu | 84/84，原生容器；Direct 和 Provider 模式四进程直连、TURN/UDP、TCP、TLS，另验 SSH 首登与跨容器冷启动。依赖检查 279 包。 |
| x86_64-unknown-linux-gnu | 84/84，Debian 12 交叉编译，OrbStack x86_64 兼容执行；Direct 模式四进程直连、TURN/TLS。依赖检查 280 包。 |
| aarch64-apple-darwin | 84/84，原生；Direct 模式双端 Rust 回环直连、TURN/TLS，另有跨系统四进程。依赖检查 278 包。 |
| x86_64-apple-darwin | 84/84，交叉编译并在同一 Mac 上运行 x86_64 切片；Direct 模式双端 Rust 回环直连、TURN/TLS。依赖检查 279 包。未在独立 Intel 硬件实测。 |

初始离线基线为每目标 83/83（信令 16 项）。增加真实房间确认格式的回归测试后，最终每个目标的 84 项包括身份 27（库 24、提供者 3）、信令 17、映射 21、RTC 及中继 10、运行层 6、映射编码 3。命令为 `cargo test --workspace --all-targets --locked --offline`，交叉目标增加 `--target`。四目标均通过 `cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo build --workspace --release --bins --examples`、`tests/network-only.sh`、两种模式的 `check-config`、帮助和版本检查。原生目标另通过 `cargo fmt --all -- --check`、`RUSTDOCFLAGS=-Dwarnings cargo doc --workspace --no-deps`。依赖计数含根包和构建依赖。

Linux AMD64 首轮 `uu-signaling/tests/room.rs` 的 5 个用例在读取 WSS 时出现 `UnexpectedEof`。未调整期限、代码或断言，单独串行复查 5/5，随后按原并发设置重跑工作空间 83/83。首次失败原因未确定。

此次未修改 simple-tunnel；四进程使用的两份 Node 入口与源码副本均逐文件核对过 `dbbd339`。以下为 simple-tunnel 的既有基线，未重复执行：`npm test` 在 Node 24.24.0 上 246/246，两个受支持下界 Node 24.22.1、26.12.1 的 fixed-forward 和 desktop-control/metrics/probe 各 36/36。Swift `bin/test-macos` 8 组、63/63，含固定目标实际业务回环、旧代理、计量和重开；`bin/build-macos`、签名与 plist 验证通过。未进行系统偏好切换或真实睡眠/唤醒。

## 账号与无头验收

### 正式应用参数离线验证

依据[正式应用描述](../crates/uu-identity/src/netease.json)及[房间测试](../crates/uu-signaling/tests/room.rs)，检查服务地址 `https://api.nrd.nie.163.com`、Windows PC 应用版本与 User-Agent、`POST /api/v1/device/windows/init` 登记字段、扫码状态票据和房间控制附件。签名材料按非空 `UU_SIGN_KEY` > 配置 `sign_key` > 包内默认值选择；HMAC-SHA256 覆盖方法、路径、排序后的 `x-param-*` 与原始正文。离线检查不证明服务端接受这些请求。

- `dist/` 发行构建通过 `UU_TRANSPORT_APPLICATION` 选用 `netease.json`。源码默认构建使用隔离回环应用。
- 登记请求包含 `name/client_id/system_id/machine_guid/os/base_board/cpu/video/mac/memory/screen`，Linux 读取系统摘要、macOS 使用 `sysctl`，无显示环境不初始化图形并固定标称 `1920x1080`。
- 优先使用 `status_query_ticket`，扫码请求期限 60 秒；状态轮询超时、暂时不可用或 1190 刷新挑战，不把未确认当授权。HTTPS、WSS 和 TURN/TLS 默认使用 WebPKI 及可读的系统 CA 文件。
- [离线记录](evidence/official-contract.json)区分正式包检查、派生回环测试和默认包回归。派生包只替换签发源，固定回环源另嵌入公开测试证书。测试前删除临时构建描述。模拟授权含 CSRF、不含 `exp`，建房只给 `signaling_server`，加入只给 `signaling_list`。测试还核对设备上线、503 退避、独立候选、房间重建及 1120 后监听和流的回收。
- Linux ARM64：显式源和无配置固定源均通过四进程直连与本地 TURN/TLS；独立 ZBar 解码通过。显式源另验证错误签名、覆盖优先级和 ICE 收集时撤销。固定源两容器 SSH 首登与冷启动通过：同用户离线状态正常，最小根目录无终端、零重新登录；撤销后显式重登，原主机恢复，fd 13 → 13，旧请求未重放。
- macOS ARM64：显式源和固定源均通过双端 Rust 直连，固定源首登无需配置；二维码只核对字符矩阵，未独立解码。跨系统四进程使用[显式回环源](#mac-到-linux-四进程联调)。上述测试没有向网易服务发送请求。

### 合成应用基线：无配置首登

[独立记录](evidence/configless-login.json)比较了固定源合成测试包与源码默认回环包。测试包内置合成签名默认值、固定回环 HTTPS 服务、应用参数及测试服务公开证书；在运行前移除构建描述文件。两种测试包均不是当前 `dist/`。

- Linux ARM64 Release：非 root 用户通过隔离 OpenSSH PTY 执行 `uu-host login`，不给 TOML、密钥、账号服务根文件或本地提供者。独立 ZBar 解码结果匹配当次挑战，再由测试服务确认。宽松 umask 下目录 0700、账号及锁文件 0600。同 UID 换工作目录、无终端运行 `status`，得到已授权且没有额外 HTTPS 请求。
- 更换容器：复制测试授权记录到新容器的私有路径，在最小根目录以 root 身份启动主机，没有重新登记或登录。主机和客户端默认记录相互隔离。授权撤销后用独立 CLI 重新扫码，原守护进程恢复，主机 fd 13 → 13。该步骤验证用户空间冷启动，不是同 UID 原地重启或物理重启。
- 两端无配置登录后，仍要求显式提供转发规则。Linux 四进程仅增量候选、TURN/TLS 测试的目标实例为 `5f1b007c95b97196b6e4e4e9f46f2e04`。首次与恢复后请求分别为 `/probe/bbd83db79607eea9c6981326d31cd8ab`、`/probe/9538d4cb18c509f864ad9bf9ad6064f5`。macOS ARM64 另用固定源临时构建验证双端裸命令与回环直连；该项只检查二维码矩阵，独立解码见 Linux。
- 源码默认回环包：不带配置执行 `login` 会提示这是隔离测试应用，不寻找其他客户端的密钥或账户。Mac → Linux 使用显式回环配置复验，目标实例 `fa1a6bf0c479affb5ce6dc53f27548de`，中断前后 4 进程 PID 和 fd 均未变化。此回归不是固定源免配置登录证明。
- 登记请求失败不会自动重放。单测验证再次显式登录时复用相同安装参数，成功取得设备 ID 后即使二维码生成失败也不丢失登记；未验证真实服务端的幂等语义。

### 合成应用基线：显式配置

| 条件 | 结果与可复核证据 |
| --- | --- |
| 不填密钥、不部署身份提供者 | 离线通过。两端均用内置合成值。另以不同的合成默认值和固定 HTTPS 源重新打包，删除构建输入、清除环境变量，配置中不写服务地址、应用参数或签名值，仍完成登录、建房与恢复。两组[冷启动记录](evidence/headless.json)以 `packaged_default` 区分。 |
| SSH 与终端二维码 | 通过。Linux 首次 `login` 经真实 OpenSSH 回环 PTY；ZBar 0.23.92 独立解码所得内容与当轮随机挑战相同才发送合成确认。非 TTY 拒绝且未发 HTTPS 请求。没有真人手机或网易扫码验证。 |
| 持久化、冷启动、上线 | 通过。第一容器销毁后在新容器使用持久化授权，模拟服务保留独立记录。主机在无图形库、无终端的最小根目录运行，零登记、零扫码。收到成功的 `room_info` ACK，报告 `online / waiting_peer`，客户端设备列表可见。 |
| 失效、重登与回收 | 通过。在途上传时服务端信令撤销主机，旧流关闭；另开本地 PTY 显式重登，原主机进程恢复，不重复登记、不重放旧上传。主机 fd 为 13 → 13。另测客户端收到 1120 时收回监听及流，阻塞 ICE 分配期间的账号失效在 5 秒内进入等待登录。 |
| 控制与映射 | 通过。[direct.py](../tests/direct.py) 验证 503 退避、独立候选早到和迟到、仅 trickle 建链、已配对会话离场后重新授权房间。Linux ARM64 四进程直连实例 `c16aef774fd6feb5cd3bf74aefb03fc6`，首次及恢复路径分别为 `/probe/deaad1fdbfc1354be15127689a4bb342`、`/probe/0363fec1003ab17c640ce80b7611e6ec`。 |
| 正式设备及网易服务 | 此处为合成基线。真实账号、上线、纯数据协商和转发见[真实联调记录](#真实-uu-联调)。 |

复验步骤：[账号、打包和 SSH](testing.md#账号与信令联调)。固定源测试通过显式配置提供测试根，运行 `--default-only --expect-packaged-default --decode-qr --trickle-only --mode tls --tunnel simple-tunnel`，独立签名及 QR 解码通过，目标实例 `3914bfdd965af801631711fb1655b9c5` 收到首次请求 `/probe/fb333ce7d55f584c6d8f557a23981c15` 和恢复请求 `/probe/9d8e5d361a7fd30a0a6e073f10da4d10`。服务端只提供本机命名 TCP 服务；登录命令中的终端不是远程终端功能。

## Mac 到 Linux 四进程联调

### 正式参数回环测试包

[四进程结果](evidence/official-contract.json)的 `macos_arm64_to_linux_arm64` 来自 `tests/mac_linux.py --tunnel … --direct-account --contract netease`。两端均用显式回环 HTTPS 源，校验应用签名、设备登记、控制附件和房间重建，不使用 Unix 提供者。Mac ARM64 客户端与 Linux ARM64 主机通过**本地** TURN/TLS 转发，不是正式包访问网易服务。

- 入口 `127.0.0.1:18080` → Mac 映射 `59291` → 测试中继 → Linux 出口 `39821` → 目标 `127.0.0.1:8080`。实例 `cce19ca570c826ea12cb9168fe9ae306` 首次及恢复后均返回 HTTP 200。
- 暂停中继后，在途响应仍缺一个字节时连接复位；中断期间的新请求未到达 Linux。恢复中继后 3.748 秒收到新响应，目标只记录了首次请求、被中断请求和恢复后的新请求，各一次。
- Mac 与 Linux 的会话代次分别从 1 到 2、2 到 3。四进程 PID 不变，排空后的 fd 数仍为 15、14、19、13，退出后端口和状态资源均回收。另用默认包复验 Direct 和 Provider 模式的四进程转发及纯 Rust 双端转发，均通过。

### 合成应用基线：Direct 模式

[Direct 测试结果](evidence/macos-linux-direct.json)与[Provider 回归](evidence/macos-linux-provider.json)分别由 `tests/mac_linux.py --tunnel … --direct-account` 和不加该标志的同一夹具输出。Mac 为通用客户端，Linux ARM64 为无外网一次性容器。跨系统 Direct 测试不创建 Provider socket；二维码只检查完整矩阵，独立解码证据见上面的 SSH 专项。

- Mac `127.0.0.1:18080` → 本地 `61028` → 测试 TURN/TLS → Linux `39821` → `127.0.0.1:8080`。实例 `8328aab79274e57878b5083e708f6227` 首次返回 HTTP 200，目标记录 `/probe/72be43df68105157ce24ad3a` 一次。
- 暂停隔离中继时，`/hold/ff3d4bc67a6e85eda01bf6c7` 响应尚缺一个字节；5.000 秒后明确复位。离线新请求在 Mac 失败，未到达 Linux。恢复中继后 3.670 秒获得同一实例的新 HTTP 200，`/probe/c999563f8ba866efbc80342a` 只出现一次。
- Mac 与 Linux Rust 代次分别 1 → 2、2 → 3（首次建房模拟一次 503）。四进程 PID 不变，文件描述符前后均为 15、14、19、13。前后采样的建链、活动及排空流均为 0，只有被打断的流计为失败。退出后重新绑定业务端口，检查状态接口、容器和临时目录均已释放。

### Provider 模式基线

2026-12-23，**隔离联调通过**。[机器可读结果](evidence/macos-linux-four.json)由[跨系统夹具](../tests/mac_linux.py)在四个进程停止、端口与状态文件检查、删除临时目录和容器后输出。[复验命令与断言](testing.md#mac-到-linux-的隔离检查)使用 `--tunnel`。两端 Node v24.24.0；Rust 使用 Provider 基线的 Mac 通用版和 Linux ARM64 Release。合成身份、一次性测试认证值与仓库公开测试证书，不读取真实配置。

```text
macOS 26.7.3 arm64   127.0.0.1:18080 client.js → 127.0.0.1:53423 uu-client
                                                  ⇅ 隔离 TURN/TLS
Linux ARM64          uu-host → 127.0.0.1:39821 server.js → 127.0.0.1:8080
```

应用入口和目标未使用测试旁路。Mac 上的中间端口在启动时选择，重连后仍使用相同端口；未接管已占用的示例端口 40512。Linux 为 OrbStack 的 `node:24-bookworm` 一次性容器，`--network none`、仅 lo、无发布端口。

| 阶段 | Mac 观察结果 | Linux 目标记录 |
| --- | --- | --- |
| 首次访问 | HTTP 200，实例 `982df5a0a9098de26edc2fca54cf6f98`，响应正文回显请求路径 | `/probe/ed7fb7bc9ae6750aa759e75a` 一次 |
| 在途断线 | 先读到响应前缀，按 Content-Length 尚缺 1 字节。仅暂停容器内测试中继，5.001 秒后 `ConnectionResetError`，未将截断当作完成 | `/hold/9dc4b41be103ed321254854d` 一次，目标观测到连接关闭 |
| 不可用窗口 | 仍能连接 18080；请求 `/offline/abc2e3e2b3ab12ad6134ee84` 收到 `ConnectionResetError` | 未收到该请求 |
| 恢复 | 中继共暂停 29.456 秒。发起恢复后 3.693 秒获得同一实例的新 HTTP 200，两个 Rust 端的会话代次均从 1 变为 2 | `/probe/45522b568bf877192ce98436` 一次，无旧请求重放 |

两端 Node 都以 `--max-connections 1`、`--heartbeat-timeout 5000` 运行。中继恢复只发 SIGCONT，未重启四个进程。下表为首个业务请求和恢复后请求分别排空后的采样，时间为本次观测，不是性能保证。

| 进程 | PID（前后一致） | 文件描述符：故障前 → 恢复后 |
| --- | ---: | ---: |
| Mac client.js | 43810 | 15 → 15 |
| Mac uu-client | 43781 | 14 → 14 |
| Linux server.js | 12 | 19 → 19 |
| Linux uu-host | 39 | 13 → 13 |

两端 Rust 在中断前均观察到 1 条活动流；断线排空时各累计打开 2 条、仅 1 条失败，恢复后各累计打开 3 条，失败数未增加。前后采样的 connecting / active / draining 均为 0。四个进程正常退出，18080、53423、39821、8080 可重新绑定并监听，两个状态 socket 和锁已消失。另模拟暂停回执丢失且控制管道关闭，Linux 夹具正常退出并清理临时目录。

## Provider 模式基线的其他端到端证据

以下是 Provider 基线 Release 的**隔离测试标识**，复验会生成新值。校验 HTTP 正文中的实例与路径，并确认目标记录恰好一次。停用映射的新请求失败且服务无对应记录。四进程测试还验证错误凭据不能得到业务响应，非法目标在 TCP 接入前拒绝。

| 场景 | 目标实例 | 请求标识（路径前缀 /probe/） |
| --- | --- | --- |
| Mac 通用客户端 → 本地 TURN/TLS → Linux ARM64 主机，18080 → 8080，仅 Rust | `72286fbbcbdc5344a928d4de307cfb74` | `753eda8a615ea0249a2596d3` |
| Linux ARM64 四进程直连 | `134521d14d8a11587072327c91bc8eec` | `b0bc675bde508852a87d0b6b7f6c3930` |
| Linux ARM64 四进程，TURN/UDP | `2859f965530b3e89abbf835d9682b1af` | `9dd4ce0fb0093ef6f7f67b91e7442371` |
| Linux ARM64 四进程，TURN/TCP | `4751a0c3401afcbacb5f2956d95d173b` | `d1ab298ac645b80d1d2502c2578601a9` |
| Linux ARM64 四进程，TURN/TLS | `a917e256b41dd25635c7a839c4beb7fe` | `e137568053f6a56c34ed68f1cf59429c` |

- [acceptance.py](../tests/acceptance.py) 的 `direct` 直连场景在主机强杀、重启和控制面断连后均恢复；原 TCP 不迁移，最后一轮代次为 3。另在 Linux ARM64 以 5 代、每代 1 条 HTTP 和 36 条并发批次二进制流验证，累计 185 条、零失败，排空后客户端 5 个采样点均为 15 个 fd、8 个 socket。这是采样而非无限期资源保证。
- [mac_linux.py](../tests/mac_linux.py) 不加 `--tunnel` 的单独检查只使用 Rust 双端。它与上述四进程联调独立，均未接入网易服务。
- Provider 基线的回归检查覆盖监听自指、取消后迟到的探测、探测成功时提前复位、无效终态、慢流半关闭期限、WSS 掉线后的空闲流排空、错误分类和状态 socket 崩溃恢复。Mac 拒连夹具在关闭监听后验证 `Refused`。

## 交付与清理

本地 `dist/` 不纳入 Git。三份产物均以 `UU_TRANSPORT_APPLICATION="$PWD/crates/uu-identity/src/netease.json"` 构建，`shasum -a 256 -c SHA256SUMS` 全部通过。

| 产物 | 复核 |
| --- | --- |
| `macos/uu-client` | `lipo` 合并 arm64 和 x86_64；两个切片的 `minos` 均为 14.0。临时签名通过 `codesign --verify --strict --all-architectures`。 |
| `linux-arm64/uu-host` | AArch64 GNU/Linux ELF，最高 glibc 符号版本 2.34。 |
| `linux-amd64/uu-host` | x86-64 GNU/Linux ELF，最高 glibc 符号版本 2.34。 |

逐个检查签名后的 Mach-O 切片和两个 ELF：正式描述与源文件逐字节匹配，未嵌入默认回环描述、固定回环签发地址或本次测试证书。隔离空状态下 `status` 返回 `login_required`；`check-config` 接受空 `[identity.direct]` 加角色路由和独立的提供者配置，拒绝覆盖固定源或照搬回环账号示例。没有将夹具、测试私钥或用户状态打入交付目录。未安装、发布或部署。

本次测试进程已停止，端口和状态接口已释放。临时网络规则、容器、卷、镜像、源码副本和本地测试授权已清理。账号内的测试设备由用户在手机端管理，本地清理不等同于服务端撤销。

## 验收边界

本次删除实验只证明该次 Linux 设备列表请求收到 1120，不保证删除会立即断开所有连接，或每次都使其他设备授权失效。独立 Intel 硬件、物理断电重启、跨运营商网络以及与网易官方客户端的映射协议互操作未验证。
