# 规则订阅、策略映射与推荐方案

> **读取时机**：改动本地 TUN 的规则订阅、Clash / Mihomo 导入、下载与更新授权、策略映射、推荐方案或规则匹配顺序之前
> **适用路径**：`networking/rule-import/**`、`networking/rule-sources/**`、`networking/local-tun/src/engine/subscriptions.rs`、`networking/local-tun/src/engine/matcher.rs`、`networking/local-tun/src/engine/recommended.rs`、`networking/local-tun/src/engine/decider.rs`、`networking/policy/src/source.rs`、`core/crates/fetch/**`、`apps/macos/Sources/Wataru/Subscriptions/**`、`apps/macos/Sources/Wataru/Recommended/**`、`apps/macos/Sources/Wataru/Model/EntryCollection.swift`、`apps/macos/Sources/Wataru/LocalTun/LocalTunSettings.swift`、`apps/macos/Sources/Wataru/LocalTun/RuntimePlan.swift`、`apps/macos/Sources/Wataru/LocalTun/Runtime.swift`、`networking/local-tun/src/engine/tests/subscriptions.rs`、`networking/local-tun/src/engine/tests/recommended.rs`、`apps/macos/Tests/WataruTests/SubscriptionStoreTests.swift`、`apps/macos/Tests/WataruTests/RecommendedTests.swift`

[本地 TUN](local-tun.md)在普通用户进程中处理规则，不是第三方代理内核。来源只决定规则，不能开启接管、替换入口、修改线路锁定、配置 DNS、安装服务或执行脚本。入口的 JSON 规则由[入口分流编辑器](policy.md)管理。

## 启用推荐方案

在「本地 TUN → 推荐方案」查看内置快照，开启「智能分流（推荐）」并确认。推荐的常用域名是可修改的初始接管范围，不是规则库全部域名，也不是全机默认路由。未保存范围前不要启动。用户选择全局代理或全局直连时，暂停本层规则匹配。

- 推荐方案与[入口分流](policy.md#数据来源和更新)共用分类库。直连域名、代理域名和 GeoIP 来自 [v2ray-rules-dat](https://github.com/Loyalsoldier/v2ray-rules-dat) 的同一版发行件。其他项目的额外集合、重写和脚本不作为默认输入。
- [推荐模板](../networking/local-tun/src/engine/recommended.rs)在本地覆盖和用户订阅之后使用。内网、私有目标和已识别的大陆目标倾向直连，已知境外和未分类目标使用推荐代理。AI 站点使用稳定出口，可指定固定入口；开发及媒体服务使用选定代理策略；只对明确的 Apple 大陆域名应用相应例外。常见广告域名拒绝默认关闭，不是完整去广告数据库。
- [默认组](../apps/macos/Sources/Wataru/Recommended/RecommendedPlan.swift)按已核实的运行入口生成。推荐方案默认自动选择；故障转移先按用户指定顺序，其余按 UU 远程、Cloudflare、通用 TCP 排列，同类沿用入口顺序。稳定组优先 Cloudflare，负载均衡逐连接轮转。复用映射的入口按通用 TCP 排序，不从名称或端口推断来源。只有一个成员时照常使用，没有代理时要求用户补齐。固定入口、直连和拒绝是独立动作。用户可在未启用推荐订阅时显式选用内置组，不用把组名变成运行参数。
- 首次可离线加载。推荐更新默认每 24 小时检查，允许改为 1–168 小时、关闭或「检查更新」。只通过核实的代理入口访问固定的 HTTPS 发行来源，比较同版资源及摘要后原子发布。损坏、断网或缺少入口时保留原版本，不变更系统接管范围。
- 「恢复推荐默认值…」会提示范围，恢复推荐偏好、顺序和离线快照。保留推荐开关、已配置的接管范围、本地规则、自建组、用户订阅和所有入口。不会恢复系统网络或重置登录。

## 添加和更新用户来源

1. 「本地 TUN → 规则订阅 → 添加规则源…」。选择本地文件或标准 HTTPS 地址，设置名称、格式和周期。含 `rules` 的 YAML 用「完整配置」，独立列表按下表选用途。可改为仅手动。URL 不能带用户信息或片段；有访问参数时也不要在诊断和截图中公开。
2. 点「读取并预览」。关联资源逐项确认；文件引用须自己选文件，嵌套 URL 须确认实际地址，不能按远端给出的路径读取本机。首次映射其他策略名到具体的入口、已保存组、推荐组、直连或拒绝。内置 `DIRECT` 和 `REJECT` 不可被同名策略改写。组名来自外部时只供映射，不采用节点列表。核实变更及顺序后明确保存。
3. 可调整来源顺序、停用、改名、更新频率或删除。「检查更新」可先看差异；「全部更新」对启用的来源分别处理，不要求整批共同回滚。新来源默认 24 小时，可设 15–43200 分钟或仅手动。只在控制台进程存在时检查到期状态；支持条件请求和失败退避。主配置未变化时仍要检查它引用的资源。
4. 选用现有代理下载时，须另行确认通过该入口使用 Cloudflare 的 [HTTPS DNS](https://developers.cloudflare.com/1.1.1.1/encryption/dns-over-https/make-api-requests/dns-json/) 检查订阅主机名。只向解析器提供所需名称，订阅下载仍校验原 HTTPS 服务器身份，只信任内核自带的[公共根](security.md)，没有放宽或另行指定 CA 的选项。来源的服务器须支持 TLS 1.3，或 TLS 1.2 的 ECDHE 密钥交换加 AES-GCM / ChaCha20-Poly1305；只提供更旧套件的来源改用本地文件。解析、代理或证书失败不会切换成直连。接管期间不允许直接下载。
5. 完整校验后新连接才使用新版。[订阅资料](../apps/macos/Sources/Wataru/Subscriptions/SubscriptionArchive.swift)与[生效快照](../networking/local-tun/src/engine/subscriptions.rs)分开，运行快照不包含下载 URL、令牌或文件路径。更新沿用已确认映射；新增策略、地址和未注册目标需要重新核对。上版可从该来源菜单恢复。核实失败原因后再重试；不要为处理错误把未映射的策略改成直连。

## Clash 与 Mihomo 兼容矩阵

参考[规则](https://wiki.metacubex.one/config/rules/)、[规则集合](https://wiki.metacubex.one/config/rule-providers/)及[内容格式](https://wiki.metacubex.one/config/rule-providers/content/)。最终支持范围由[解析器](../networking/rule-import/src/)和[匹配语义](../networking/local-tun/src/engine/matcher.rs)共同决定。有效输入也要通过当前能力及映射检查。

| 输入或条件 | 适用范围 |
|---|---|
| 完整 YAML | 有序 `rules`、`rule-providers`、`RULE-SET`、`proxy-groups` 名称映射。仅处理路由部分，绝不导入第三方节点。 |
| 独立集合 | YAML 的 `payload` 或 text 支持 domain、ipcidr、classical。MRS v1 只支持 domain 与 ipcidr；不支持 classical MRS。 |
| 域名 | `DOMAIN`、`DOMAIN-SUFFIX`、`DOMAIN-KEYWORD`、`DOMAIN-WILDCARD`。domain 集合的 `+.` 含本身和后代，起始点号只含后代，星号按标签匹配；不要与规则中的字符通配混用。 |
| 地址和分类 | `IP-CIDR`、`IP-CIDR6`、`GEOIP`、`GEOSITE`。地域仅已有的 `cn` 与 `foreign` 两组，其他分类不自动替代。 |
| 来源和端口 | `PROCESS-NAME`、`PROCESS-NAME-WILDCARD`、`DST-PORT`、`SRC-PORT`，支持斜杠分隔及范围。原生 Bundle ID 规则使用本地覆盖。来源缺失时不能绕过限制。 |
| 其他 | `NETWORK`、`MATCH`、`DIRECT`、`REJECT`。即使配置能表达 UDP，当前数据面也不代理普通 UDP。 |
| 解析 | `no-resolve` 表示该条件不额外发起解析；不抹掉同次判定已有的地址。未授权 IP 分类时，对可能产生新查询的条件提示调整，不默许 DNS 泄漏。 |
| 拒绝或不导入 | 未支持的动作、逻辑组合、递归规则集、正则、进程路径、危险 YAML 标签、别名展开、重复名称、未解析引用及无法映射的目标。不会跳过一个不支持的前置规则后继续执行宽泛规则。 |

远程资源大小、重定向、解析和展开分别受限。[下载器](../networking/rule-sources/src/subscription.rs)核查公网地址、每一跳及响应完整性，拒绝跨站跳转和内网目标。单源最多 8 MiB、10 万条；MRS 另有限制解压、结构和区间展开。来源上限 50，单来源最多引用 32 个集合；联合快照受 48 MiB、总计 50 万条及匹配复杂度限制。达到限制时拆分或简化输入，不能削减校验后直接启用。
