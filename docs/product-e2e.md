# TwinFerry 1.0.0 本地候选 · 验收索引

[最终产品验收矩阵](product-acceptance.md)按用户任务判定，这里汇总现行内核的实际检查结果。

旧内核时期的现场记录另见[官方 macOS 被控端实测](../transports/uu/docs/official-macos.md)和[身份迁移与实机切换](entry-switch-e2e.md)。本地 TUN、分域 DNS、订阅、实时连接及特权边界见[专项验收](local-tun-e2e.md)。真实 Linux TUN、旧版 Packet Tunnel 和本地模拟网卡不是同一执行层。

**范围：只做获准的隔离验收。** 这是开发与验收记录，不是发布公告。单元行为、合成控制面、真实离线组件、安装包、Apple 系统实际接管和跨网业务不是同一层证据。尚未完成的现场项目集中在[真机与跨网清单](live-e2e.md)。[两个旧项目均不能退役](retirement.md)。

- **受验提交**：`af58a9ad05adc5241d2f2c5fe67d0d81a79b5e5a`。检查从该提交的独立克隆运行，不使用未提交的文件。
- **环境**：2026-12-25 UTC，Apple 芯片 Mac 上的 Colima 虚拟机（4 核、6 GiB，原生 Linux arm64，内核 `6.8.0-117-generic`）。Rust 1.100.1，Python 3.11.2。每项检查在独立的一次性容器中断网执行。
- **结论**：Linux arm64 上的内核、协议互通、组件离线互通和出口软件包通过。**使用现行内核的 Mac 应用尚未构建和验收**，缺少在 Mac 宿主机上构建与测试的授权。macOS x64 与 GNU amd64 交由各自的原生 CI，尚未执行。

## 证据的适用范围

- 变更入口、认证或协议：核对[协议](protocol-e2e.md)、[DNS](dns-e2e.md)和[真实落点](routing-e2e.md)。变更 UU 或组件监管：追加[独立 UU](../transports/uu/docs/transport-e2e.md)、[四进程与双线路](uu-e2e.md)。
- 变更数据面、网络扩展或打包：按路径选择[受控网络](network-e2e.md)、[Linux TUN](linux-tun-e2e.md)、[扩展与本机桥](extensions-e2e.md)、[Mac](macos-e2e.md)、[Linux](linux-e2e.md)和[跨包](native-pair-e2e.md)。
- 现场操作仅按[真机清单](live-e2e.md)另行确认。选择及记录规则见[端到端验收](../CONTRIBUTING.md#端到端验收)。

## 检查结果

| 检查入口 | 环境 | 实际结果 |
|---|---|---|
| `bin/test-core` | 断网容器 | 格式、静态检查通过；607 项测试通过，1 项忽略（对照外部出口的互通用例，另行执行）；与独立 Python 实现双向互通通过 |
| `bin/test-policy` | 同上 | 42 项通过，1 项忽略（只做测量） |
| `bin/test-dns` | 同上 | 24 项通过 |
| `bin/test-uu` | 同上 | 118 项通过；上游 WebRTC 组件的必需用例、格式、静态检查和依赖核对通过 |
| `bin/test-integration --binaries … --tun-helper … --quic` | 合成账号、信令和中继，真实 UU 传输和 Linux TUN | 40/40，退出 0：旧主机与当前主机各 20 组 |
| `bin/test-network` | Linux TUN、aioquic 1.10.0 | `tcp`、`bridge`、`packet`、`weak`、`outage`、`performance` 全部退出 0，见[受控网络](network-e2e.md) |
| `bin/test-network soak 1800`、`soak-udp 1800`、`packet 1800` | 同上，各用独立容器 | 四项全部退出 0：TCP 两种模型、UDP 和 IP 各 30 分钟，见[受控网络](network-e2e.md#30-分钟持续采样)与 [Linux IP 出口](linux-tun-e2e.md#三十分钟持续采样) |
| [cloudflare.py](../tests/integration/cloudflare.py)、[dual.py](../transports/uu/tests/dual.py) | 官方 cloudflared 与合成边缘 | 单独经 cloudflared 通过；与 UU 同时运行 2/2（当前主机 P2P、旧主机 TURN/TLS） |
| `tests/packaging/{runtime,linux,linux-ip}.py` | 不含 Node.js、Rust 的容器 | 锁定组件、安装、身份、故障恢复、升级回退、前台监管、普通用户管理和真实 TUN 全部通过，见 [Linux 成品](linux-e2e.md) |
| 1.0.0 旧包与新包之间升级、退回 | 同上 | 通过，见[升级与退回](linux-e2e.md#升级与退回) |
| 与原版 5.0.0 和 1.0.0 旧内核互通 | 历史程序在带 Node.js 的一次性容器中运行 | 两个方向都通过，见[双向兼容](protocol-e2e.md#双向兼容) |
| `bin/test-macos`、`bin/build-macos`、`tests/packaging/macos.sh`、跨包检查 | 需要 Mac | 未执行 |

规则库版本 `202612232203` 随内核编译，内容与上一候选相同（文件 SHA-256 `83b7cadf4d7cac2fd6578fc6b5e86ed629516d518de4177a5d41d2744a10f2ad`），没有重新下载。生成工具改为 `twinferry-core rules`，它的压缩字节与旧工具不同，比较时应比较解压后的正文。

## 构件与完整性

| 文件 | 字节 | SHA-256 |
|---|---:|---|
| `twinferry-v1.0.0-linux-arm64.tar.gz` | 32,209,616 | `a0fc03e0ac3a26680c7b857b949fe40a5cf68964eff1e01a40a6ccd69a7ae4cb` |

该包只供本地验证，未发布，不提交到 Git。版本号与携带 Node.js 的旧包相同，以[包内结构](linux.md#从-100-旧版升级与退回)区分。没有现行内核的 Mac 镜像。

## 对照工程计划

| 里程碑 | 现行内核的实际验证 | 尚未证明 |
|---|---|---|
| P0、P1 | [原始提交和克隆](history-e2e.md)、[与原 v6 双方向互通](protocol-e2e.md)和[旧主机](uu-e2e.md) | 远程内容未发布或归档 |
| P2 | GNU arm64 包、身份创建与更新、管理命令、[与旧包之间升级和退回](linux-e2e.md#升级与退回) | Mac 应用、干净系统安装、原生 Intel / amd64 机器、完整系统启动 |
| P3 | [UU 与历史主机](uu-e2e.md)、官方 cloudflared 经[本机合成 WSS](network-e2e.md#cloudflare-离线互通)，组件崩溃、退出、登录取消、诊断和环境隔离 | 真实扫码、Access 浏览器和公网 Tunnel、官方 UU 客户端 |
| P4 | [规则和真实出口落点](routing-e2e.md)、[DNS 双栈和缓存](dns-e2e.md)、规则库构建与失败保留 | 应用自有加密 DNS 和未知来源不能据此判定 |
| P5 | [独立实现的扩展经本机桥](protocol-e2e.md#本机通道与出口隔离)按应用选路 | [原生扩展与现行内核互通](extensions-e2e.md)、系统代理、扩展安装和系统实际提供的身份 |
| P6 | [v7 与主动取消](protocol-e2e.md)、[真实 Linux TUN、分片和 NAT](linux-tun-e2e.md)、[双栈 TCP、UDP、QUIC](network-e2e.md) | [Mac 与 Linux 成品互通](native-pair-e2e.md)，用 Packet Tunnel 接管真实 Mac 的包 |
| P7 | [双向切线、故障分类、临时学习、锁定和新网络代次](routing-e2e.md)，不重放已提交请求 | 真实 Wi-Fi、热点、休眠和唤醒 |
| P8 | 控制适配器的全部请求经[整机用例](../core/crates/app/tests/console.rs)核对 | 原生界面、合成旧配置导入、真实用户数据迁移、登录项注册 |
| P9 | 分项回归、独立复核、持续采样、CI 定义与打包准备、中文指南 | 远程 CI、正式签名/公证、真实部署、发布和退役 |

## 旧内核的记录

内核改用 Rust 之前，1.0.0 候选以 Node.js 26.15.1 运行，提交为 `a2967b002e53291d14c48794756001b870fa0ee6`。当时的 Mac 镜像、双入口、扩展互通、跨包和性能记录保存在该提交的同名文件中，用 `git show a2967b0:docs/<文件>` 查看。它们说明这些场景曾经怎样通过，不计入现行内核的结论，也不能替代上表中未执行的检查。

## 如何复查

[贡献指南](../CONTRIBUTING.md#验证命令)说明镜像准备和命令入口，[CI](ci.md)说明隔离程度及依赖。

- 与历史程序的对照见[协议复现](protocol-e2e.md#复现)和[网络复现](network-e2e.md#复现)。这些历史程序不属于本仓库的工具链；CI 只在单独的容器里用原版 5.0.0 充当对端。
- [旧 UU 主机](../transports/uu/docs/legacy-upload-e2e.md)在小缓冲且目标停读时仍可能 `overflow`，须按协商能力区分新旧主机。
- 真实部署是否可用只应在[现场验证](live-e2e.md)后判断。
