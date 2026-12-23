# macOS 入口验收记录

[使用说明](macos.md) · [本地接口](desktop-control.md) · [复验方法](../CONTRIBUTING.md#原生控制台)

## 固定 TCP 入口验收

基于 `ad665fc` 工作树，2026-12-23。运行环境和测试身份均与真实用户状态隔离。

| 验证 | 结果与边界 |
| --- | --- |
| OrbStack 一次性容器、无外网、Node 24.24.0：`npm test` | 246 项通过，0 失败、0 跳过。新增入口、出口限制、同端口自指、取消、检查与排空行为。 |
| Node 24.22.1 和 26.12.1：`node --test test/fixed-forward.test.js test/desktop-{control,metrics,probe}.test.js` | 两个受支持系列的最低版本各 36 项通过，覆盖检查源端口预登记。 |
| Apple Silicon、macOS 26.7.3、Swift 6.3.3：`bin/test-macos` | 8 组、63 项通过。含配置和探测状态、旧代理、固定 TCP 端到端原生回环、目标 HTTP 响应标记、流量统计及重开。 |
| 源码副本：`bin/build-macos`、`codesign --verify --strict`、`plutil -lint` | 本地 Release 应用构建、临时签名及 Info.plist 通过。未注册登录项、未安装，未进行本轮交互式 UI 复验。 |

测试使用 [Swift 回环联调](../apps/macos/Tests/SimpleTunnelTests/NativeIntegrationTests.swift) 和 [Node 夹具](../test/fixtures/desktop-native.js)。其中 `.uu` 表示外部 TCP 映射类型，不代表实际网易会话。固定目标检查只到 OPEN/RESULT；真正的 HTTP 应用响应由独立业务请求验证。

### Mac 到 Linux 四进程联调

2026-12-23，在临时源码副本与独立状态下运行 Apple Silicon Mac 的 client.js 和 uu-client，以及无外网 OrbStack Linux ARM64 容器中的 uu-host 和 server.js。两端 Node v24.24.0，仅用合成身份与公开 TLS 测试材料。独立工程 uu-transport 的 `tests/mac_linux.py --tunnel` 模式通过，详见该工程 `docs/acceptance.md` 和 `docs/evidence/macos-linux-four.json`。本项不依赖 SwiftUI，不代表真实 UU 网络互通。

同日追加 `tests/mac_linux.py --tunnel … --direct-account`，两端 Rust 在独立终端使用合成 HTTPS 账户，不启动身份提供者。Mac 的 18080 从 Linux 的 8080 取得实例 `8328aab79274e57878b5083e708f6227` 的 HTTP 200；暂停隔离 TURN/TLS 后，在途响应明确中断，离线新请求未到达 Linux。恢复后新请求成功，四进程 PID 不变，文件描述符计数前后均为 15、14、19、13。原提供者模式亦复验通过。逐请求记录见 uu-transport 的 `docs/evidence/macos-linux-direct.json` 和 `docs/evidence/macos-linux-provider.json`。

以下为首次提供者模式的记录，与上述账号模式是独立运行：

- Mac `127.0.0.1:18080` → 原 Rust 中间端口 `53423` → 隔离 TURN/TLS → Linux `127.0.0.1:39821` → `127.0.0.1:8080`。故障前后 HTTP 200 均来自实例 `982df5a0a9098de26edc2fca54cf6f98`，两次随机请求各只到达一次。
- 在响应尚差一个字节时暂停容器内测试中继，在途请求被复位。中断期间 18080 仍接受连接，但新请求失败且未到达 Linux 目标。恢复后约 3.693 秒收到新的实际响应，无旧请求重放。
- 两端连接上限设为 1，四个进程 PID 不变，Rust 会话代次均为 1 → 2。两端流表排空，四个进程的文件描述符回到原值；退出后重新绑定四个端口成功，临时状态和容器均已清理。

## 原始控制台验收

以下记录基于 `dc21310c` 的工作树。设计包的 `Index.md`、`States.md`、`Contracts.md` 分别定义画面编号、状态编号、C1–C6。以下记录区分自动化、实机操作、离屏实绘和未执行项。运行不依赖设计包路径、截图或示例数据。

## 实测范围

| 环境与命令 | 结果 | 证明范围 |
|---|---|---|
| OrbStack，`docker --context orbstack`，一次性无外网 `node:24-bookworm`，Node v24.24.0，`npm test` | 230 通过，0 失败、0 跳过 | 原有内核与 CLI 回归，入口监管、检查、事件、关联与计量。不是外部转发厂商集成测试。 |
| Apple Silicon，macOS 26.7.3，独立 Command Line Tools，Swift 6.3.3，`bin/test-macos` | 8 组、54 项通过 | Swift Testing 含真实控制桥和回环集成，覆盖缺少 Node 时有无监管记录的两种行为。源码、用户目录、公开测试材料、状态与产物位于本次临时目录。 |
| 同一 Mac 的源码副本，`bin/build-macos`；`codesign --verify --strict`、`plutil -lint` | Release 构建、本机签名与 Info.plist 检查通过 | arm64 应用包，包含图标及资源包。未作分发签名、公证或安装。 |
| 原生窗口与离屏抽样 | 见下文 | 窗口使用真实控件；离屏数据为模拟数据，不作为连通性证明。 |

## 设计 → 实现 → 验收

图号对应同一设计包的浅深色及状态变体，不要求每个变体独立一份代码。Swift 源码位于 [SimpleTunnel](../apps/macos/Sources/SimpleTunnel/)，测试位于 [SimpleTunnelTests](../apps/macos/Tests/SimpleTunnelTests/)。

| 图号 / 状态 | 界面和接口 | 验收条件与证据 |
|---|---|---|
| 13–16、22 · F1–F6 | Forms/Setup、Model/Wizard；C1–C3 | 空目标保存不访问目标；校验失败保留输入；改目标、实例或配置不能复用旧成功。FormsSetupTests、LifecycleTests、NativeIntegrationTests。 |
| 01、17–19、21、30、36 · P1–P9 | Presentation/OverviewView、ServiceHeader，Model/Monitoring、Service；C1、C4、C5 | 刷新只读，首轮失败不报退避，动态端口按回执，启动取消回收迟到监听，退避与重启期间禁止重复启动，停止核对代次。LifecycleTests、[监管测试](../test/desktop-supervision.test.js)。休眠与真实网络变化另行复验。 |
| 03、08–10、29、31、32、34、35、37 · R1–R7、R10 | Forms/RoutesView、Editors、Model/Changes；C1、C2 | 删除仅移动焦点而不替换实际选择；同名操作仍显示出口和拨号地址；检查文件和自指；切线前再次预检，停止失败不启动，恢复不覆盖无关改动。ConfigurationTests、FormsNavigationTests、LifecycleTests、[控制桥测试](../test/desktop-control.test.js)。 |
| 11、12、40、41 · R8–R10 | Forms/SettingsView、Configuration；C2、C6 | 显示秒、无损换算毫秒；监听 0、转发端口范围、IPv6、非回环警告与草稿保护。ConfigurationTests、LifecycleTests、实机端口编辑。 |
| 04、19、20、22、25、26、38 · D1–D8 | Diagnostics、Model/ProbeActions；C3、C5 | 逐项有效响应、失败后未知步骤不冒充成功；自动复检限显式开启的临时故障；仅重试新检查，不恢复旧请求。ProbeTests、[检查测试](../test/desktop-probe.test.js)、NativeIntegrationTests。 |
| 05 · O1–O3 | Activity/ConnectionsView、ActivityStore；C4 | 业务每条独立计数，排空前不丢活动行；排除检查与协议控制字节；断档不补速率；暂停不停止业务。ActivityTests、[指标测试](../test/desktop-metrics.test.js)、NativeIntegrationTests。 |
| 07 · O4–O6 | Activity/LogsView、RawLogView；C5 | 筛选交集、原始日志末尾预览、缺口可见、分项定位、脱敏输出。ActivityTests、[事件测试](../test/desktop-supervision.test.js)、实机暂停与搜索。 |
| 02、23–28、42 · M1–M4 | Presentation/TunnelMenu、MenuBranch，Platform/Clipboard；C1–C3、C6 | 共用主窗口动作；地址与转发端口分离，动态地址未分配不可复制。AssetTests、LifecycleTests、离屏面板。系统浮层交互不由离屏检查证明。 |
| 06、33、39 · M5–M8 | Platform/SimpleTunnelApp、Preferences，Presentation/ConfirmationView；C1、C6 | 退出保留或等待停机，已运行不重复启动，用户停止不误触异常通知，菜单系统回写同值不反复保存。LifecycleTests、实机保留退出和重开；系统授权不由模拟触发证明。 |
| 全部 · 公共视觉组件 | Presentation/Style、Artwork、Resources | 七张插画按可见框对齐；模板使用单色 1×/2×，独立于彩色品牌图。AssetTests、实绘及当前 SDK 的符号可用性抽查。 |

### 分层验证

- [原生回环集成](../apps/macos/Tests/SimpleTunnelTests/NativeIntegrationTests.swift) 实际穿过 Swift → 匿名管道 → Node 适配器 → 监管者 → 客户端 → TLS 出口 → 测试目标。使用[公开夹具](../test/fixtures/desktop-native.js)，目标 HTTPS 只在测试进程中附加测试 CA，不关闭证书校验。检查三种协议、完整检查部分失败、关联日志、取消、业务计数、切换释放旧连接、凭据拒绝、重开与停止。
- **实机操作**：在临时应用中检查环境识别、空字段禁用、稍后配置、⌘,、无效端口、⌘W 放弃提示与 Esc 保留、监听端口 0 禁用未分配地址复制、⌘F、检查选项未保存提示。另一组本地测试配置验证动态监听、切线确认不被裸回车触发、切换后实际地址变化、仅退出后重开接回同一端口、停止及事件跳转、日志暂停和无匹配提示。未用真实转发器或代理数据。
- **离屏检查**：NSHostingView 加载同一组 SwiftUI 视图和临时模拟状态。抽查浅深色、默认宽、760 × 520、折叠与手动展开侧栏、长主机名、IPv6、菜单、确认和行内错误；另以 17 pt 环境字号模拟约 130% 正文。该模拟不等于系统全局字号缩放；已验证重新排版后端口与凭据错误滚入可见区。
- **复核裁定**：C5 分项包含 probeID 和 caseID，汇总不带 caseID；0x04 只表示目标主机不可达；自动复检与后台重启分开；未认证身份不画已认证盾牌。相同路径换证书或凭据要显式重载；启动与查询并发不会用旧回执覆盖新实例；恢复上次配置不恢复已删除的无关线路。

## 未执行或需人工确认

下列复验不得擅自使用真实用户状态或更改系统设置。确认前不将其记为通过。

1. **系统交互**：实际菜单栏图标在刘海及多显示器上的位置、二级菜单贴边与键盘避让、实际写入剪贴板、真实文件选择器、隐藏菜单后从 Dock 重进；预期同一窗口、无第二个监管实例。
2. **偏好与辅助功能**：获授权后分别验证登录项和通知的允许、拒绝及系统设置变动，核对通知点击、VoiceOver 播报、增强对比度、降低透明度和减少动态效果；不在当前测试中注册或切换系统偏好。
3. **环境**：睡眠/唤醒与真实网络切换应清除过期检查、断开速率曲线，不补发请求。未在 macOS 14/15、Intel、Node 26 或真实 Cloudflare / UU 上运行，不能由当前环境推断其实际表现。
