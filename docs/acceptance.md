# UU Transport 验收记录

2026-12-23。Direct 模式验收前的代码基线对应 UU Transport `a69012bc163b33594e77ce0eefa5f624ce90d2c8`，配套 simple-tunnel 基线为 `68a5b4c`。Provider 基线与 Direct 模式的结果分别记录。复核见[测试指南](testing.md)、[协议契约](transport-contract.md)和[接入边界](architecture.md#接入边界)。

**命令行、Direct 登录流程及隔离传输验收通过；真实 UU 无配置登录未完成。** Direct 模式不需要部署身份提供者。测试使用真实 Rust 进程、TCP、ICE、DTLS、SCTP 和受控中继，账号签发及协调由独立测试服务完成。测试包使用合成应用身份，未接入真实 UU。

## 验收概览

| 项目 | 状态 | 证据及范围 |
| --- | --- | --- |
| 范围与依赖 | 已确认 | [传输依赖](architecture.md#传输依赖)与[接入边界](architecture.md#接入边界)分别说明网络组件和真实服务的验证条件。 |
| 工作空间 | 已完成 | 8 个 crate，Cargo.lock，双入口。Linux ARM64 与 Mac ARM64 通过格式、编译、Clippy 严格检查；另对两种 x86_64 目标执行 Clippy 和测试。Rustdoc 严格文档构建通过。 |
| 身份与信令 | 内置实现及离线验证通过；真实接入受阻 | [Direct 接口](../crates/uu-identity/src/api.rs)、[房间测试](../crates/uu-signaling/tests/room.rs)、[进程检查](../tests/direct.py)覆盖登记、签名、确认、授权、角色化信令和过期。[Provider](../crates/uu-identity/tests/provider.rs)及[Provider 信令](../crates/uu-signaling/tests/session.rs)独立回归。 |
| 纯数据 RTC | 离线已完成 | [Peer](../crates/uu-rtc/tests/peer.rs) 3 MiB 双端逐块回传、拒绝媒体及未绑定证书。[虚拟 NAT](../crates/uu-rtc/src/nat_tests.rs) 下不强制走中继，分别验证 STUN 直连和对称 NAT 下 TURN 选路。三种本地 TURN 传输见下表。 |
| 可靠映射 | 已完成 | 21 项映射行为测试，包含反向响应、双向 FIN、尾部额度、拒绝、慢读、单槽并发、拨号期间撤销、早到 RST、代际隔离。另有信令排空、SIGKILL 后恢复与跨进程验证。 |
| simple-tunnel | 离线已完成 | [Mac → Linux 四进程](#mac-到-linux-四进程联调)在 Direct 和 Provider 模式下均核对实际响应、在途截断、重连和资源释放。Linux 容器内四进程另验错误凭据、目标限制及不同中继模式。 |
| 网络依赖 | 已完成 | 四个目标均不依赖媒体传输栈。详见[纯数据传输检查](#纯数据传输检查)。 |
| 平台 / 控制台 | 原生及隔离验证通过 | 两个系统各两种指令集，Mac 通用版签名检查通过。Swift 63/63、原生控制桥及应用构建通过。Mac 原生 Node 与 Rust 客户端已联合接入 Linux 容器内 Rust 主机和 Node 出口。 |
| 真实 UU 网络 | 外部受阻，未验证 | 未接入厂商账号、设备、实际信令、真实 P2P 或官方中继，无公网互操作结论。 |

## 纯数据传输检查

| 条件 | 复核结果 |
| --- | --- |
| N1 应用能力 | 生产源码及两个入口未引入远控、桌面升级、采集、输入、远程终端、文件传输、剪贴板或电源操作。仅显式本地登录使用控制终端；无屏幕占位图。映射通道只分派协议定义的流事件。 |
| N2 系统依赖 | [检查脚本](../tests/network-only.sh)使用各目标的 Cargo 依赖树、ELF/Mach-O 文件头和链接依赖。两种 Linux 架构的主机程序依赖 libc、libm、libgcc_s，x86_64 另列动态加载器。macOS 两个客户端切片只链接 libiconv 和 libSystem；无 X11、GTK、音视频框架。 |
| N3 无媒体协商 | 只生成和接受单一 application 段。实际 DTLS 连接在建立 SCTP 前检查未选择 SRTP；没有媒体轨及媒体收发器。 |
| N4 依赖树 | 四个目标均直接使用 ICE、DTLS、SCTP 和 DataChannel，依赖树不含 `webrtc`、`webrtc-media`、`rtp`、`rtcp`、`webrtc-srtp` 或 `interceptor`。DTLS 库可识别 SRTP 扩展，不实现 SRTP 传输。 |

## 工具与平台

Rust/Cargo 1.100.1，测试均在临时源码副本，使用 `--locked --offline`。Linux 使用 OrbStack 一次性 `node:24-bookworm` 容器，运行时 `--network none`。Mac 为 Apple Silicon、macOS 26.7.3，原生进程使用隔离状态。

| 目标 | 验证 |
| --- | --- |
| aarch64-unknown-linux-gnu | 78/78，原生 ARM64 Linux 容器；Direct 模式四进程直连、TURN UDP/TCP/TLS，SSH 首登及跨容器冷启动。依赖检查 279 包。 |
| x86_64-unknown-linux-gnu | 78/78，交叉编译，OrbStack x86_64 兼容执行；Direct 模式四进程直连、TURN/TLS。依赖检查 280 包。 |
| aarch64-apple-darwin | 78/78，原生；Direct 模式双端 Rust 回环直连、TURN/UDP、TURN/TLS，另有跨系统四进程。依赖检查 278 包。 |
| x86_64-apple-darwin | 78/78，交叉编译并在同一 Mac 上运行 x86_64 切片；Direct 模式双端 Rust 回环直连、TURN/TLS。依赖检查 279 包。未在独立 Intel 硬件实测。 |

每个目标的 78 项包括身份 22、信令 16、映射 21、RTC 及中继 10、运行层 6、映射编码 3。命令为 `cargo test --workspace --all-targets --locked --offline`，交叉目标增加 `--target`。四目标均通过 `cargo clippy --workspace --all-targets -- -D warnings`、`cargo build --workspace --release --bins --examples`、`tests/network-only.sh`、两种模式的 `check-config` 和帮助检查。原生目标另用 `cargo fmt --all -- --check`、`cargo check --workspace --all-targets`、`RUSTDOCFLAGS=-Dwarnings cargo doc --workspace --no-deps`。依赖计数含根包和构建依赖。

此次未修改 simple-tunnel 的 Node 与 Swift 源码。基线 `npm test` 在 Node 24.24.0 上 246/246，两个受支持下界 Node 24.22.1、26.12.1 的 fixed-forward 和 desktop-control/metrics/probe 各 36/36。Swift `bin/test-macos` 8 组、63/63，含固定目标实际业务回环、旧代理、计量和重开；`bin/build-macos`、签名与 plist 验证通过。未进行改动后的人工作业、系统偏好切换或真实睡眠/唤醒。

## 账号与无头验收

### 无配置首登专项

[独立记录](evidence/configless-login.json)将固定源合成测试包与交付的回环包分开。测试包内置合成签名默认值、固定回环 HTTPS 服务、应用参数及测试服务公开证书；在运行前移除构建描述文件。**这不是网易应用身份，也没有把该临时测试证书编入 dist。**

- Linux ARM64 Release：非 root 用户通过隔离 OpenSSH PTY 执行 `uu-host login`，不给 TOML、密钥、账号服务根文件或本地提供者。独立 ZBar 解码结果匹配当次挑战，再由测试服务确认。宽松 umask 下目录 0700、账号及锁文件 0600。同 UID 换工作目录、无终端运行 `status`，得到已授权且没有额外 HTTPS 请求。
- 更换容器：复制测试授权记录到新容器的私有路径，在最小根目录以 root 身份启动主机，没有重新登记或登录。主机和客户端默认记录相互隔离。授权撤销后用独立 CLI 重新扫码，原守护进程恢复，主机 fd 13 → 13。该步骤验证用户空间冷启动，不是同 UID 原地重启或物理重启。
- 两端无配置登录后，仍要求显式提供转发规则。Linux 四进程仅增量候选、TURN/TLS 测试的目标实例为 `5f1b007c95b97196b6e4e4e9f46f2e04`。首次与恢复后请求分别为 `/probe/bbd83db79607eea9c6981326d31cd8ab`、`/probe/9538d4cb18c509f864ad9bf9ad6064f5`。macOS ARM64 另用固定源临时构建验证双端裸命令与回环直连；该项只检查二维码矩阵，独立解码见 Linux。
- 交付回环包：不带配置执行 `login` 会提示这是隔离测试应用，不寻找其他客户端的密钥或账户。Mac → Linux 使用显式回环配置复验，目标实例 `fa1a6bf0c479affb5ce6dc53f27548de`，中断前后 4 进程 PID 和 fd 均未变化。此回归不是固定源免配置登录证明。
- 登记请求失败不会自动重放。单测验证再次显式登录时复用相同安装参数，成功取得设备 ID 后即使二维码生成失败也不丢失登记；未验证真实服务端的幂等语义。

### 显式配置和冷启动

| 条件 | 结果与可复核证据 |
| --- | --- |
| 不填密钥、不部署身份提供者 | 离线通过。两端均用内置合成值。另以不同的合成默认值和固定 HTTPS 源重新打包，删除构建输入、清除环境变量，配置中不写服务地址、应用参数或签名值，仍完成登录、建房与恢复。两组[冷启动记录](evidence/headless.json)以 `packaged_default` 区分。 |
| SSH 与终端二维码 | 通过。Linux 首次 `login` 经真实 OpenSSH 回环 PTY；ZBar 0.23.92 独立解码所得内容与当轮随机挑战相同才发送合成确认。非 TTY 拒绝且未发 HTTPS 请求。没有真人手机或网易扫码验证。 |
| 持久化、冷启动、上线 | 通过。第一容器销毁后在新容器使用持久化授权，模拟服务保留独立记录。主机在无图形库、无终端的最小根目录运行，零登记、零扫码。收到成功的 `room_info` ACK，报告 `online / waiting_peer`，客户端设备列表可见。 |
| 失效、重登与回收 | 通过。在途上传时服务端信令撤销主机，旧流关闭；另开本地 PTY 显式重登，原主机进程恢复，不重复登记、不重放旧上传。主机 fd 为 13 → 13。另测客户端收到 1120 时收回监听及流，阻塞 ICE 分配期间的账号失效在 5 秒内进入等待登录。 |
| 控制与映射 | 通过。[direct.py](../tests/direct.py) 验证 503 退避、独立候选早到和迟到、仅 trickle 建链、已配对会话离场后重新授权房间。Linux ARM64 四进程直连实例 `c16aef774fd6feb5cd3bf74aefb03fc6`，首次及恢复路径分别为 `/probe/deaad1fdbfc1354be15127689a4bb342`、`/probe/0363fec1003ab17c640ce80b7611e6ec`。 |
| 正式设备及网易服务 | 未完成。没有项目可分发的真实应用身份，未实测网易登记、扫码、上线、数据协商和中继；无实际硬件重启或与网易官方客户端互通结论。 |

复验步骤：[账号、打包和 SSH](testing.md#账号与信令联调)。固定源测试通过显式配置提供测试根，运行 `--default-only --expect-packaged-default --decode-qr --trickle-only --mode tls --tunnel simple-tunnel`，独立签名及 QR 解码通过，目标实例 `3914bfdd965af801631711fb1655b9c5` 收到首次请求 `/probe/fb333ce7d55f584c6d8f557a23981c15` 和恢复请求 `/probe/9d8e5d361a7fd30a0a6e073f10da4d10`。服务端只提供本机命名 TCP 服务；登录命令中的终端不是远程终端功能。

## Mac 到 Linux 四进程联调

### Direct 模式

[Direct 测试结果](evidence/macos-linux-direct.json)与[Provider 回归](evidence/macos-linux-provider.json)分别由 `tests/mac_linux.py --tunnel … --direct-account` 和不加该标志的同一夹具输出。Mac 为通用客户端，Linux ARM64 为无外网一次性容器。跨系统 Direct 测试不创建 Provider socket；二维码只检查完整矩阵，独立解码证据见上面的 SSH 专项。

- Mac `127.0.0.1:18080` → 本地 `61028` → 测试 TURN/TLS → Linux `39821` → `127.0.0.1:8080`。实例 `8328aab79274e57878b5083e708f6227` 首次返回 HTTP 200，目标记录 `/probe/72be43df68105157ce24ad3a` 一次。
- 暂停隔离中继时，`/hold/ff3d4bc67a6e85eda01bf6c7` 响应尚缺一个字节；5.000 秒后明确复位。离线新请求在 Mac 失败，未到达 Linux。恢复中继后 3.670 秒获得同一实例的新 HTTP 200，`/probe/c999563f8ba866efbc80342a` 只出现一次。
- Mac 与 Linux Rust 代次分别 1 → 2、2 → 3（首次建房模拟一次 503）。四进程 PID 不变，文件描述符前后均为 15、14、19、13。前后采样的建链、活动及排空流均为 0，只有被打断的流计为失败。退出后重新绑定业务端口，检查状态接口、容器和临时目录均已释放。

### Provider 模式基线

2026-12-23，**隔离联调通过**。[机器可读结果](evidence/macos-linux-four.json)由[跨系统夹具](../tests/mac_linux.py)在四个进程停止、端口与状态文件检查、删除临时目录和容器后输出。[复验命令与断言](testing.md#mac-到-linux-的隔离检查)使用 `--tunnel`。两端 Node v24.24.0；Rust 使用本地交付的 Mac 通用版和 Linux ARM64 Release。合成身份、一次性测试认证值与仓库公开测试证书，不读取真实配置。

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

本地 `dist/SHA256SUMS` 对三份产物校验通过。通用 macOS 客户端的两个切片均执行过配置检查，临时签名通过 `codesign --verify --strict --all-architectures`。Linux 两个程序为 GNU/Linux ELF，引用的最高 glibc 符号版本均为 2.34。Swift 控制台另在 simple-tunnel 的 `apps/macos/.build/Simple Tunnel.app`，未安装、未注册系统服务。

测试容器按次销毁，专用工具与编译缓存卷、Mac 临时源码副本及工具缓存已清理。交付包带有回环专用的公开应用描述和合成默认签名值，不包含测试证书、身份服务、信令服务器、中继服务或用户配置。

## 未验证范围和复验条件

1. **设备身份**：内置账号流程已实现，缺少的是适用于本项目的真实应用身份、服务地址、平台与登记字段约定。当前包不能直接扫码登录网易。获准材料到位后，先对照[应用配置与身份绑定](../crates/uu-identity/src/application.rs)及[登记体](../crates/uu-identity/src/enrollment.rs)，再以专用测试账号验证真实签发、设备上线、重启和失效，不要求再部署提供者。
2. **真实网络**：需要确认真实服务接受双端纯数据协商和映射帧契约，或提供正式的兼容适配。获得专用沙箱、合成测试身份及明确的测试许可后，按[信令契约](../crates/uu-signaling/README.md)独立验证上线、P2P、实际中继、端口正反向对照、恢复和无头冷启动。不得将真实账号凭据提供给夹具。
3. Intel 物理设备、实际公网网络变化和网易官方客户端互操作未验证。本次 Mac 侧授权用于临时副本的四进程回环联调，不覆盖真实 UU 接入。
