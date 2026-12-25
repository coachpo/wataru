# 本地 TUN、分流规则与连接中心验收 · 2026-12-25

按[任务矩阵 H](product-acceptance.md#h--本地-tun-与连接管理)记录。**通过的是隔离数据面、图形交互、进程间认证和本地成品检查。**没有在开发机安装或注册特权服务、创建真实 macOS utun、改系统 DNS 或路由，也没有用在用代理或真实用户业务验证新功能。实机项目仍在[独立设备清单](live-e2e.md#本地-tun-系统服务)。

## 受验范围和构件

以 `602a5f12f1e7ed81c378d33bd249c913a75fbd05` 为基线的未提交工作树；基线不是功能通过提交。只用原生 arm64，macOS 26.7.3、Linux aarch64、Node.js 26.15.1、Rust 1.100.1。DMG 为 1.0.0 本机临时签名版，非正式分发、公证或 Intel 结果。普通构件含服务描述，但检查不登录。

| 构件 | SHA-256 |
|---|---|
| `TwinFerry-local-v1.0.0-macos-arm64.dmg` | `0cc873e84a097ad9a4198375f8cc80043d814907539b97f438f3b206cfd1dfc7` |
| `TwinFerry-Loopback-v1.0.0-macos-arm64.dmg` | `ec5f0f76c6a0ead5bc7a064f5996a7b1d43b0d027d084237978f23cc6c49e4b9` |
| [应用内离线库](../rules/database.json) | `83b7cadf4d7cac2fd6578fc6b5e86ed629516d518de4177a5d41d2744a10f2ad` |

离线库版本 `202612232203`，规范化后 135,058 个域名条目和 90,777 个合并地址区间，共 225,835 项。与[内置推荐](rule-sources.md#启用推荐方案)的 42 个初始分域后缀是不同口径。前者提供分类，不向系统写入 22 万条路由。普通与 Loopback 成品均从空缓存取得该版，未访问真实订阅。

## 如何复验

按[贡献指南](../CONTRIBUTING.md#本地-tun-与订阅)选择场景。Linux 使用一次性隔离源码、临时卷和 `--network none`；先准备依赖和当前架构锁文件，测试阶段禁止联网。Node 临时目录须允许执行合成助手。不得在用户环境里运行故障注入。

```bash
# 在已准备的临时 Linux 容器内，从源码副本根目录执行
npm --prefix core test
bin/test-policy
bin/test-dns
node --test "tests/local-tun/*.test.js"
for crate in networking/local-tun/stack networking/rule-import; do
  cargo fmt --manifest-path "$crate/Cargo.toml" --all -- --check
  cargo test --manifest-path "$crate/Cargo.toml" --locked --offline
  cargo clippy --manifest-path "$crate/Cargo.toml" --locked --offline --all-targets -- -D warnings
  cargo build --manifest-path "$crate/Cargo.toml" --locked --offline
done
stack="$CARGO_TARGET_DIR/debug/local-tun-stack"
python3 -IB networking/local-tun/stack/tests/utun.py "$stack" "$(command -v node)"
python3 -IB networking/local-tun/stack/tests/streams.py "$stack" "$(command -v node)"
```

[直连对照](../tests/local-tun/isolated-direct.py)仅用于另一个只有回环网卡的一次性 Linux 容器。明确使用 `--network none --cap-add NET_ADMIN -e TWINFERRY_ISOLATED_TUN=1`，绝不共享宿主网络；带入上面构建的独立程序，运行 `python3 -IB tests/local-tun/isolated-direct.py "$stack" "$(command -v node)"`。脚本只在该空间增加测试地址，容器退出即释放。

原生 Mac 仅在明确授权的隔离源码、临时用户态、公开测试证书和合成配置下执行。监控及归属测试只用自建进程或测试替身。以[原生流程](../apps/macos/CONTRIBUTING.md#验证边界)准备运行时；下列普通包测试中的栈来自本次构建，不取已经安装的应用。

```bash
bin/build-macos --dmg
bin/test-macos --with-local-tun -j 8
bash tests/packaging/macos.sh --service apps/macos/.build/TwinFerry.app
bin/build-macos --loopback --dmg
bash tests/packaging/macos.sh "apps/macos/.build/TwinFerry Loopback.app"
```

## 验证结果

| 层级与选择依据 | 实际结果 |
|---|---|
| 入口监管、计量、DNS 和规则 | Node 内核 423、原策略 20、DNS 29、本地分流及订阅 67 项通过。含归属、短流回执、Fake-IP、更新失败保留、组选择、未知应用拒绝和不重放。 |
| 两个 Rust 组件 | 栈 8 项；导入器 6 项 MRS 和 5 项命令行测试。格式、Clippy 严格检查及测试均通过。 |
| 用户态协议栈 | [模拟接口](../networking/local-tun/stack/tests/utun.py)以真实 IP 帧通过私有数据报套接字交给正式栈，双栈、DNS、两套动态 SOCKS、并发、慢读、健康切换、端口重绑、拒绝及租约取消通过。代理 A、代理 B、绑定接口直连、拒绝和入口撤销对同一目标逐次验证，只有期望路径收到请求。 |
| 应用协议和压力 | [持续传输](../networking/local-tun/stack/tests/streams.py)：HTTP、验证测试证书的 HTTPS、WSS 约 50 秒、双向各 8 MiB SHA-256、慢读写、半关闭、复位、取消及约 46 秒 SOCKS 超时通过。限定这次样本，不推断长期吞吐。 |
| Swift 和控制台 | 完整原生测试 35 组、417 项通过，包括旧模式、入口锁定、离屏窗口、明暗色窄窗、键盘、短连接、PID/端口复用、热更新、故障清理。实栈集成见下文；未安装服务。 |
| 签名和安装路径 | 普通包与 Loopback 移包测试均通过；分别检查主程序、扩展和 7 个助手的架构、依赖、签名和最低版本。两份镜像 `hdiutil verify`、只读挂载内容比对和 `codesign --verify --deep --strict` 通过。系统服务为 ad-hoc，无 Team ID。 |
| UU 与旧出口回归 | `bin/test-uu` 120 项及依赖、ELF 检查通过。`bin/test-integration --binaries /work/bin-test` 共 40 项，原提交 `f0147e55583e8eca0d2e586cca447f2c0a88c9b1` 与当前主机分别独立构建，各 20 项。未附加可选 QUIC/TUN 参数。 |
| 远端 IP 语义及网络故障 | 分别运行 `bin/test-network tcp`、`packet`、`weak`、`outage`。受损 TCP、Linux 独立网络空间真实 TUN、双栈转发、QUIC、断连恢复和超时释放通过。未重跑长期 soak 或专门性能基准。此处 Linux 接口不是本地 Mac 接管。 |

上述最终通过的命令均退出 0。不同阶段的定向检查与整套检查可能覆盖同一用例，不相加作唯一测试数。

## 交接和异常判据

- [工作区与真实协议栈](../apps/macos/Tests/TwinFerryTests/LocalTunRuntimeTests.swift)：Swift 用测试租约向真实 Rust 进程交付 socketpair，动态代理只接收自己的流；热切换 A → B → 拒绝，YAML 重新排序后新流落点变化，无效更新保留上版，本地规则覆盖不更改订阅。测试还覆盖未确认服务、接管冲突、网络切换、租约故障、睡眠与退出。测试数据包的应用身份为替身。
- [来源归属](../apps/macos/Tests/LocalTunOwnerTests/)使用临时签名嵌套应用、限定测试 PID 的双栈并发套接字及退出和复用场景。[成品核验](../tests/packaging/local-tun-proof.py)经真实包内签名栈、Node 和身份工具验证指定模拟 worker；旧 PID 或错误启动时间只收到 SOCKS 问候，目标和正文均未交付。不等于系统浏览器或受保护应用已验证。
- [独立 XPC 检查](../tests/packaging/local-tun-ipc.sh)验证双向签名、错误 UID 拒绝、描述符传递、断连回收、安装记录与受限管理命令的语法；只使用匿名 XPC 和假资源，没有执行管理员命令。真实系统授权、跨权限进程和 DNS 生效均待核。
- MRS 采用上游 Mihomo v1.19.36 转换器在断网容器中生成的合成 domain 和 ipcidr 样本，8 个域名和 9 条双栈 CIDR 与反向导出一致；不依赖该程序运行产品。HTTPS 订阅与 DoH 通过隔离代理和服务器替身检查，不代表公网上游长期有效。

## 暴露的问题和修复

- 协议栈在 SYN 后过早拒绝可能丢掉结束通知，SOCKS 协商中应用复位可能留下等待连接。按四元组协调握手和取消后重测，覆盖拒绝突发、界面停读和服务端复位。旧监听退出后仅看端口也不可靠，故在目标交付前增加反向套接字及签名验证。
- 初次完整界面测试发现窄窗最后一列超出可视区，另有离屏编辑关闭和键盘交互测试进程异常。修正布局、由父界面关闭编辑器并改用真实方向键事件，保留列宽、焦点和交互断言。
- 开发中订阅请求类型及测试 actor 隔离曾不匹配。测试还暴露过把禁止接管的本地域名当正例、缺少显式代理目标、缓存文件名不符等夹具错误。已更正并复测，没有放宽来源、目标或路径限制。
