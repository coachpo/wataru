# UU Transport 验收记录

2026-12-23。验收对象为 UU Transport 的 Provider 模式；四进程联调使用 simple-tunnel `ad665fc` 工作树。复核见[测试指南](testing.md)、[协议契约](transport-contract.md)和[接入边界](architecture.md#接入边界)。

**本地实现及隔离验证完成；真实 UU 接入受阻，尚未验证。** 测试使用真实 Rust 进程、TCP、ICE、DTLS、SCTP 和受控中继，身份签发及协调服务是合成的。不能依据它们连上网易设备，不能将自定义协议视为官方接口。

## 验收概览

| 项目 | 状态 | 证据及范围 |
| --- | --- | --- |
| 范围与依赖 | 已确认 | [传输依赖](architecture.md#传输依赖)与[接入边界](architecture.md#接入边界)分别说明网络组件和真实服务的验证条件。 |
| 工作空间 | 已完成 | 8 个 crate，Cargo.lock，双入口。Linux ARM64 与 Mac ARM64 通过格式、编译、Clippy 严格检查；另对两种 x86_64 目标执行 Clippy 和测试。Rustdoc 严格文档构建通过。 |
| 身份与信令 | 离线已完成；真实未完成、外部受阻 | [Provider 3 项](../crates/uu-identity/tests/provider.rs)及[信令 7 项](../crates/uu-signaling/tests/session.rs)。覆盖授权失效与再授权、票据及设备选择、WSS 信任和名称、重定向拒绝、取消、配对隔离和心跳。真实登记与授权由外部提供者承担；尚无获准实现。 |
| 纯数据 RTC | 离线已完成 | [Peer](../crates/uu-rtc/tests/peer.rs) 3 MiB 双端逐块回传、拒绝媒体及未绑定证书。[虚拟 NAT](../crates/uu-rtc/src/nat_tests.rs) 下不强制走中继，分别验证 STUN 直连和对称 NAT 下 TURN 选路。三种本地 TURN 传输见下表。 |
| 可靠映射 | 已完成 | 21 项映射行为测试，包含反向响应、双向 FIN、尾部额度、拒绝、慢读、单槽并发、拨号期间撤销、早到 RST、代际隔离。另有信令排空、SIGKILL 后恢复与跨进程验证。 |
| simple-tunnel | 离线已完成 | [Mac → Linux 四进程](#mac-到-linux-四进程联调)已核对实际响应、在途截断、重连和资源释放。Linux 容器内四进程另验错误凭据、目标限制及不同中继模式。 |
| 网络依赖 | 已完成 | 四个目标均不依赖媒体传输栈。详见[纯数据传输检查](#纯数据传输检查)。 |
| 平台 / 控制台 | 原生及隔离验证通过 | 两个系统各两种指令集，Mac 通用版签名检查通过。Swift 63/63、原生控制桥及应用构建通过。Mac 原生 Node 与 Rust 客户端已联合接入 Linux 容器内 Rust 主机和 Node 出口。 |
| 真实 UU 网络 | 外部受阻，未验证 | 未接入厂商账号、设备、实际信令、真实 P2P 或官方中继，无公网互操作结论。 |

## 纯数据传输检查

| 条件 | 复核结果 |
| --- | --- |
| N1 应用能力 | 生产源码及两个入口未引入远控、桌面升级、采集、输入、终端、文件传输、剪贴板或电源操作。映射通道只分派协议定义的流事件。 |
| N2 系统依赖 | [检查脚本](../tests/network-only.sh)使用各目标的 Cargo 依赖树、ELF/Mach-O 文件头和链接依赖。两种 Linux 架构的主机程序依赖 libc、libm、libgcc_s，x86_64 另列动态加载器。macOS 两个客户端切片只链接 libiconv 和 libSystem；无 X11、GTK、音视频框架。 |
| N3 无媒体协商 | 只生成和接受单一 application 段。实际 DTLS 连接在建立 SCTP 前检查未选择 SRTP；没有媒体轨及媒体收发器。 |
| N4 依赖树 | 四个目标均直接使用 ICE、DTLS、SCTP 和 DataChannel，依赖树不含 `webrtc`、`webrtc-media`、`rtp`、`rtcp`、`webrtc-srtp` 或 `interceptor`。DTLS 库可识别 SRTP 扩展，不实现 SRTP 传输。 |

## 工具与平台

Rust/Cargo 1.100.1，测试均在临时源码副本，使用 `--locked --offline`。Linux 使用 OrbStack 一次性 `node:24-bookworm` 容器，运行时 `--network none`。Mac 为 Apple Silicon、macOS 26.7.3，原生进程使用隔离状态。

| 目标 | 验证 |
| --- | --- |
| aarch64-unknown-linux-gnu | 43/43，原生 ARM64 Linux 容器；Release 直连、TURN UDP/TCP/TLS 均通过 Node 四进程。 |
| x86_64-unknown-linux-gnu | 43/43，交叉编译，OrbStack x86_64 兼容执行；Release 直连四进程通过。 |
| aarch64-apple-darwin | 43/43，原生；Release 直连、TURN UDP/TCP/TLS 双端 Rust 回环全部通过。 |
| x86_64-apple-darwin | 43/43，交叉编译并在同一 Mac 上运行 x86_64 切片；Release 直连双端 Rust 回环通过。未在独立 Intel 硬件实测。 |

每个目标的 43 项包括身份 3、信令 7、映射 21、RTC 及中继 6、运行层 4、映射编码 2。命令为 `cargo test --workspace --all-targets --locked --offline`，交叉目标增加 `--target`。检查另用 `cargo fmt --all -- --check`、`cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings`、`RUSTDOCFLAGS=-Dwarnings cargo doc --workspace --no-deps`。

simple-tunnel 的 `npm test` 在 Node 24.24.0 上 246/246，两个受支持下界 Node 24.22.1、26.12.1 的 fixed-forward 和 desktop-control/metrics/probe 各 36/36。Swift `bin/test-macos` 8 组、63/63，含固定目标实际业务回环、旧代理、计量和重开；`bin/build-macos`、签名与 plist 验证通过。未进行改动后的人工作业、系统偏好切换或真实睡眠/唤醒。

## Mac 到 Linux 四进程联调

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

## 其他端到端证据

以下是 Provider 模式 Release 的**隔离测试标识**，复验会生成新值。校验 HTTP 正文中的实例与路径，并确认目标记录恰好一次。停用映射的新请求失败且服务无对应记录。四进程测试还验证错误凭据不能得到业务响应，非法目标在 TCP 接入前拒绝。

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

测试容器按次销毁，专用工具与编译缓存卷、Mac 临时源码副本及工具缓存已清理。正式产物不包含测试证书、身份夹具、中继服务或用户配置。

## 未验证范围和复验条件

1. **设备身份**：取得确认允许真实接入的设备授权方式和测试提供者，按 [身份接口](../crates/uu-identity/README.md) 完成实际登记、可访问设备选择、续期和失效验证。当前只有外部接口及测试实现。
2. **真实网络**：需要确认真实服务接受双端纯数据协商和映射帧契约，或提供正式的兼容适配。获得专用沙箱、合成测试身份及明确的测试许可后，按[信令契约](../crates/uu-signaling/README.md)独立验证上线、P2P、实际中继、端口正反向对照、恢复和无头冷启动。不得将真实账号凭据提供给夹具。
3. Intel 物理设备、实际公网网络变化和网易官方客户端互操作未验证。本次 Mac 侧授权用于临时副本的四进程回环联调，不覆盖真实 UU 接入。
