# TwinFerry 1.0.0 本地候选 · 验收索引

[最终产品验收矩阵](product-acceptance.md)按用户任务判定。下方保留原候选证据；后续构件分别见[多入口与换机验收](entries-e2e.md)、[内置主控与官方 macOS 被控端实测](../transports/uu/docs/official-macos.md)和[身份迁移与实机切换](entry-switch-e2e.md)，不沿用旧包摘要或把真实结果归到原隔离候选。

本地 TUN、分域 DNS、订阅、实时连接及特权边界见[独立工作树验收](local-tun-e2e.md)。下表中的真实 Linux TUN、旧版 Packet Tunnel 和本地模拟网卡不是同一执行层。

[双入口逐路恢复](entry-switch-e2e.md#双入口逐路恢复)使用本地 TUN 专项的普通版 DMG，未开启本地 TUN。线路简化的[提交前隔离回归](entries-e2e.md#线路简化后的隔离回归)与[提交后同机升级实测](entry-switch-e2e.md#官方映射升级为通用-tcp)分别记录。

**下方原候选的范围：只做获准的隔离验收。** 这是开发与验收记录，不是发布公告。旧项目的测试、合成控制面、真实离线组件、安装包、Apple 系统实际接管和跨网业务不是同一层证据。尚未完成的现场项目集中在[真机与跨网清单](live-e2e.md)。[两个旧项目均不能退役](retirement.md)。

本轮候选使用 [Node.js 26.15.1 LTS](https://nodejs.org/en/blog/release/v26.15.1)。只交付原生 arm64。旧候选、旧运行时和转译样本不计入现行验收；macOS x64 与 GNU amd64 交由各自的原生 CI，尚未执行。

## 证据的适用范围

以下功能、成品与压力数据来自实施时的独立工作树、暂存树或构件，按各页的时间、版本、命令、摘要和退出结果辨认。原始记录未给出实际受验提交的场景，不把文档入库提交倒填为通过提交，也不标为已评估至新版。[独立克隆与无标签基线](history-e2e.md)及[官方映射升级](entry-switch-e2e.md#官方映射升级为通用-tcp)按各自的实际受验提交判定。旧工作树的失败样本、对照数据和未解决的边界保留，不能用后续通过覆盖失败。

- 变更入口、认证或协议：核对[协议](protocol-e2e.md)、[DNS](dns-e2e.md)和[真实落点](routing-e2e.md)。变更 UU 或组件监管：追加[独立 UU](../transports/uu/docs/transport-e2e.md)、[四进程与双线路](uu-e2e.md)。
- 变更数据面、网络扩展或打包：按路径选择[受控网络](network-e2e.md)、[Linux TUN](linux-tun-e2e.md)、[扩展与本机桥](extensions-e2e.md)、[Mac](macos-e2e.md)、[Linux](linux-e2e.md)和[跨包](native-pair-e2e.md)。
- 单元行为、合成服务、真实组件离线、成品、现场授权分层判定。现场操作仅按[真机清单](live-e2e.md)另行确认。选择及记录规则见[端到端验收](../CONTRIBUTING.md#端到端验收)。

## 对照工程计划

| 里程碑 | 交付与本轮实际验证 | 尚未由本轮证明 |
|---|---|---|
| P0 | [原始提交和基线](history-e2e.md)、Apple 平台限制、Linux 内核接口与双栈可行性、受控字节流和资源基线 | 真实设备策略限制与跨网质量 |
| P1 | 双父合并、旧注释标签、单仓源码/脚本/CI、[原 v6 双方向](protocol-e2e.md)和[旧主机](uu-e2e.md) | 远程内容未发布或归档 |
| P2 | Mac 内置运行时和独立 Loopback；GNU arm64 包、身份创建与更新、管理命令、可选 systemd | 干净 Mac 安装、原生 Intel / amd64 机器、完整系统启动 |
| P3 | [UU 与历史主机](uu-e2e.md)、官方 cloudflared 经[本机合成 WSS](network-e2e.md#cloudflare-离线互通)，通用 TCP；组件崩溃、退出、登录取消、诊断和环境隔离 | 真实扫码、Access 浏览器和公网 Tunnel、官方 UU 客户端 |
| P4 | [规则和真实出口落点](routing-e2e.md)、[DNS 双栈和缓存](dns-e2e.md)、规则库构建、在线数据核验及失败保留 | 应用自有加密 DNS 和未知来源不能据此判定 |
| P5 | [扩展编译和本机桥](extensions-e2e.md)、应用标识输入改变真实目标路径、按网络服务代理组归属和恢复事务 | 系统代理仅使用测试存储，未实际写入；NE 未安装，系统实际提供的流与身份未验 |
| P6 | [v7 与主动取消](protocol-e2e.md)、[真实 Linux TUN、分片和 NAT](linux-tun-e2e.md)、[双栈 TCP、UDP、QUIC](network-e2e.md)、[Mac 与 Linux 成品互通](native-pair-e2e.md)、真实 UU 和 cloudflared 的离线载荷 | 没有用 Packet Tunnel 接管真实 Mac 的包；路由大表只到构造和投影，不是系统安装 |
| P7 | [双向切线、故障分类、临时学习、锁定和新网络代次](routing-e2e.md)、拥塞和失联恢复；不重放已提交请求 | 真实 Wi-Fi、热点、休眠和唤醒 |
| P8 | SwiftUI 导航、引导、规则、连接、流量、菜单与迁移；合成旧配置不接管 PID、旧路径或账号 | 真实用户数据迁移、登录项注册和实际系统升级 |
| P9 | 分项回归、独立审查、持续采样、CI 定义与打包准备、中文指南 | 远程 CI、正式签名/公证、真实部署、发布和退役均未执行 |

## 本地结果 · 1.0.0 候选快照

| 检查入口 | 环境 | 实际结果 |
|---|---|---|
| `bin/test-core` | Node.js 26.15.1，Linux arm64 | 420/420，0 跳过、0 取消 |
| `bin/test-policy` | 同上 | 20/20，含回环 HTTPS、重定向、错误 CA、正文取消和旧数据保持 |
| `bin/test-dns` | 同上 | 29/29，含真实 v6 出口解析、规则重载和切网 |
| `bin/test-uu` | Rust 1.100.1，GNU arm64 | 118/118，格式、Clippy 和 ELF 检查通过 |
| `bin/test-integration --binaries … --tun-helper … --quic` | 合成账号、信令和中继，真实 UU 传输和 Linux TUN | 40/40，新旧主机各 20/20；另有 Chromium 4/4、双组件切换 2/2 |
| `bin/test-network` | Linux TUN、aioquic 1.10.0 | [最终源码全入口](network-e2e.md#最终源码复验)通过；含受损链路、真实 TCP、UDP、QUIC、双栈与断网恢复 |
| `bin/test-network packet 1800` | 本机桥 `twinferry/local-2`、v7、真实 Linux TUN | 30 分钟核对 232,848 包、单向载荷 279,417,600 字节；四个进程 FD 无累积，见[逐项采样](linux-tun-e2e.md) |
| `bin/test-macos` | Apple 芯片，macOS 26.5 SDK，临时源码副本 | 284 项、15 套，24.613 秒；另有扩展 Release 严格编译和定向 25/25 |
| `python3 -IB tests/packaging/macos-profiles.py` | 合成描述文件、公开叶证书 | 5/5，仅验证配置约束 |
| `bash tests/packaging/macos.sh` | 独立临时应用，包内 Node 和独立 Swift 进程 | 普通版、Loopback 各 2/2，含本机证书、令牌、固定入口与后台恢复 |
| `tests/packaging/linux.py`、`linux-ip.py` | 不预装 Node 或 libatomic 的 Ubuntu 26.04 | 身份、升级回退、故障恢复、普通用户管理、实际 TUN 双栈收发和回收通过 |
| [跨包验收](native-pair-e2e.md) | Mac Loopback 与 GNU Linux 成品，独立 Swift 进程、Docker 私有网络 | 固定 TCP、透明流测试输入、分流 DNS、双栈 UDP/IP 内的真实 QUIC；不安装 Apple 扩展 |

规则库版本 `202612232203`：在原生 arm64 的 Node 26.15.1 运行 `node rules/build.js /tmp/public.json`，获取并核对同版发行元数据、三个公开文件的长度及 SHA-256。用时 139.962 秒，`cmp` 与随包库逐字节相同，数据库 SHA-256 为 `83b7cadf4d7cac2fd6578fc6b5e86ed629516d518de4177a5d41d2744a10f2ad`。下载及更新失败保留旧库，不能用这次公开资料下载推断真实代理路径。

## 构件与完整性

此候选的 `dist/` 只含下列三件原生 arm64 产物、逐件 `.sha256` 和汇总 `SHA256SUMS`，不提交到 Git。两个 [Mac](macos-e2e.md) 镜像通过 `hdiutil verify`，两个应用的独立副本通过 `codesign --verify --deep --strict`。[GNU Linux](linux-e2e.md) 包由原生 arm64 工具链构建。对最终交付目录执行 GNU `sha256sum --strict -c SHA256SUMS` 及逐件校验，全部 OK。

| 文件 | 字节 | SHA-256 |
|---|---:|---|
| `TwinFerry-local-v1.0.0-macos-arm64.dmg` | 92694201 | `34ad93b49ede93141ce30b59f64ded5c42c8b89d9282b52e4a6d45c83cddc21a` |
| `TwinFerry-Loopback-v1.0.0-macos-arm64.dmg` | 92693852 | `384fd485a477e4538f56058330ad0b2ea889f9358ce3cc339ce8c91769bd0553` |
| `twinferry-v1.0.0-linux-arm64.tar.gz` | 75568994 | `f0baa53b45789cb100613c1b2bc8e84a67e258112edff324a7e15343ea11ee81` |

Mac 普通版包含正式 UU 服务描述，但只运行了公开夹具和离线包检查。Loopback 的 UU 应用描述不连接真实服务。正式分发前应重新构建、签名和公证，再生成与最终文件相符的新摘要。

## 如何复查

- 对 Git 暂存树独立归档：检查 127 个 JS/CJS、20 个 Python 和 22 个 Shell 文件语法；核对 55 份 Markdown 的相对链接、锚点和 Shell 示例。七份工作流经 actionlint 1.7.12、ShellCheck、YAML 与路径检查，未触发 GitHub Actions。
- 逐字节比对两个应用各 58 个运行文件、10 个 PNG 和 UU 许可证与暂存源码。GNU 包共 47 个普通文件，入口与运行脚本、内核、示例和说明与源码相符；二进制另验实际运行、架构和来源。三个包的文件名与摘要均与上表相符。

[贡献指南](../CONTRIBUTING.md)说明容器副本、临时运行时和命令入口；[CI](ci.md)说明隔离程度及依赖。测试使用公开证书、每次新建的合成身份、独立网络空间。当时 Docker Hub 请求返回 `Bad Gateway`，未直接使用 CI 镜像。容器使用已有的 Debian Bookworm 基础环境，Node.js 26.15.1 官方发行目录经校验后只读覆盖 `/usr/local`，启动前核对 `v26.15.1arm64`；UU 等独立实验明确指定相同版本的已校验绝对路径。Swift 仅在临时源码副本及临时用户目录测试。

- `bin/test-core` 等价于 `npm --prefix core test`，`bin/test-policy`、`bin/test-dns` 分别检查规则和解析。DNS 包含旧内核的 8 个 DNS 用例，各入口通过数不可直接相加当作唯一用例数。
- `node --test tests/integration/compatibility.js` 在 Node.js 26.15.1 为 2/2；`node tests/dns/compatibility.js legacy` 和 `node tests/dns/compatibility.js core` 各 2/2。历史源从本仓库的 `a55fe83` 解包，两个方向运行真实进程。
- `bin/test-uu` 包含 fmt、Clippy `-D warnings`、Rust workspace 全目标、应用与样例、ELF 依赖。组合测试 `bin/test-integration --tun-helper … --quic` 的各组、历史主机限制和真实失败见 [UU 记录](uu-e2e.md)。
- `bin/test-network` 覆盖两种 TCP 转发模型、真实 TUN、故障注入、长断网恢复和性能。三类 1800 秒实验的快照、实际时间、字节和资源趋势见[网络实验](network-e2e.md)和[IP 实验](linux-tun-e2e.md)。
- `bin/test-macos` 包含 SwiftUI、控制器、Swift ↔ Node、扩展与设置对象测试。AppKit 多个套件共享 NSApp，首次并发运行遇到 `Expectation failed: done()`，串行调度测试用例后通过，保留了原期限和用例内部并发。临时签名检查不验证正式身份。
- [Mac 包检查](../apps/macos/CONTRIBUTING.md#验证边界)和 [Linux 包验收](linux-e2e.md)分别描述两个平台。Linux 生成并校验新身份、错误 CA 不替换旧配置；升级回退是两个独立安装副本之间切换，不等于已经验过未来版本的 schema 迁移。

## 独立审查与回归

八个未直接承担对应模块实现的审查任务分别核对兼容、协议与生命周期、路由/DNS、TUN、传输、原生交互与恢复、打包和证据。复现后处理了以下影响验收的缺陷：

| 发现 | 修复与检查 |
|---|---|
| 切网期间旧候选可突破新锁定、活跃 IP 仍使用已禁止线路 | 取消在途代次，关闭与新锁定冲突的 IP / UDP 会话；测试等待、建链、迟到交接与真实 Linux 接口 |
| 探测挤占唯一出口名额或用尽备选时间；目标时限被截短 | 同身份探测串行，业务有界等待，AUTH 后取消候选时间片。无响应的首选端口曾使 POST 返回 `504`，现只在备用站点收到一次 |
| 代理 DNS 被无关线路抖动取消、同名引导覆盖已知业务应用、TUN 重连依赖旧 DNS | 独立引导解析、按可靠来源处理、TUN 组件命名端点要求选择独立 DNS；全局直连无代理路由时拒绝空 TUN |
| 取消时吞 FIN、Linux 输出半帧、代理桥停读 | 证书隧道提前关闭通知、v7 CANCEL、扩展 READY 前撤销、排空期限与 helper 部分写回归 |
| 守卫中止遗留 cloudflared，切网瞬间丢失外层地址，备用线路故障记到默认线路 | 独立进程组回收、原子替换外层地址、按实际线路与组件代次归因；双助手故障与真实 WSS 验证 |
| 从可用系统代理切换到无法激活的扩展先停旧；异步停机过早清账；局部他改导致其他服务保留失效端口 | 静态能力预检、等待断开、逐组恢复、配置损坏时独立恢复。授权操作由替身验证，不读取真实设置 |
| 身份替换未按客户端验证，正式描述文件验证不完整 | 临时回环 TLS 检查身份、拒绝错误 CA；合成描述文件检查有效期、类型、证书归属和能力 |
| SwiftPM 测试宿主支持的 TLS 1.3 PSK 在独立程序中拒绝握手 | 本机通道改为 TLS 1.3、逐代叶证书、32 字节令牌与独立确认；两包增加独立 Swift 进程探测和[跨包复验](native-pair-e2e.md) |
| 旧测试只覆盖 DNS 应用拒绝，不能证明 TCP/UDP 业务改变路径 | 增加[同名同端口应用路径测试](../core/test/bridge.test.js)和指定非默认线路故障反证 |

[旧 UU 主机](../transports/uu/docs/legacy-upload-e2e.md)在小缓冲且目标停读时仍可能 `overflow`。新旧主机标称版本均为 0.1.0，须按协商能力区分；要获得可靠的逐流上传背压，需要同时升级主控和主机。其他失败样本、性能差异与恢复条件保留在对应记录。真实部署是否可用只应在[现场验证](live-e2e.md)后判断。
