# 桌面控制与扩展接口

Swift 的 LaunchConfig 与 `core/desktop.js` 使用同版本的 JSON。保留[基础监管协议](../core/docs/desktop-control.md)的所有权、取消及配置版本语义。以下用 `?` 表示可选字段，数组按输入顺序存储。所有时间戳为带时区 ISO 8601 字符串，所有 ID 为字符串。

## 配置

[LaunchConfig](../apps/macos/Sources/TwinFerry/Configuration/Configuration.swift) 的基础字段是监听、期限、凭据和选中线路的 dialHost/dialPort 或 uu。使用内置 Cloudflare 时改传 cloudflare:{hostname,helper?,stateDir?}。另有以下字段：

- selectedRouteID、endpointID、routePolicy: "automatic" | "preferUU" | "preferCloudflare" | "locked"（锁定 selectedRouteID）。routePolicies? 是 wifi、wired、metered、other 到线路策略的映射；主锁定优先。
- routes: [{id,endpointID,kind:"tcp"|"uu"|"cloudflare",dialHost?,dialPort?,uu?,cloudflare?,serverName,tokenFile,caFile?}]。包含选中线路；uu 与 cloudflare 同顶层格式，组件路径由 NodeControl 发送时注入。只激活同身份可选线路和被规则明确指定的其他身份；每个 UU 状态目录一次运行一个设备。
- policy: {mode:"smart"|"proxy"|"auto"|"custom"|"direct",defaultAction:"direct"|"proxy"|"auto",unknownAction:"auto"|"direct"|"proxy",rules:[{id,enabled,type:"app"|"domain"|"suffix"|"ip"|"cidr"|"geosite"|"geoip",value,action:"proxy"|"direct",endpointID?,routeID?}]}。内置组 cn、foreign。
- capture: {mode:"manual"|"system"|"transparent"|"tun",serviceIDs:[String],dnsProxy:Bool,mtu:Int}；dnsServers?: [String] 是出口 DNS IP 列表，绕行基础设施使用 bypass?: [String]（IP 或 CIDR）；这两个数组与 capture 同级。networkID?: String 由类别与本次网络代次组成，切换时不复用临时学习。
- preflight 回执保留 fixedTarget 和 uu，新增 cloudflare?:{hostname}、selectedRouteID?。固定 TCP 和显式诊断不走业务分流。

## 状态和请求

[ServiceSnapshot](../apps/macos/Sources/TwinFerry/Control/Protocol.swift) 包含 bridge?:{bridgePort:Int,token:String,certificate:String}（私有会话能力，不进事件/日志），metrics 包含：

- routes?: [{id,endpointID,kind,state,generation?:Int,access?,code?,stage?,checkedAt?,latencyMs?:Int,healthy?:Bool,path?,udp?:Bool,ip?:Bool}]。state 是本地组件 starting/ready/backoff/failed/stopped；独立显示 stage 和 healthy，不把 ready 当成可用出口。path 为可确认的 p2p 或 relay。
- learned?: [{host,port:Int,app?,action,networkID,expiresAt}]、databaseVersion?:String、networkID?:String、activeRouteID?:String。最后一项表示最近成功的代理路径，不是所有连接都在使用的线路。
- directUpBytes?, directDownBytes?, proxyUpBytes?, proxyDownBytes? 为累计整数。tunnels 每行新增 app?,capture?,action?,reason?,ruleID?,endpointID?,routeID?（字符串）；不可得的信息不填。

扩展 action（请求与旧协议同级，均带 requestID）：

| action | 字段 | 成功的 data |
|---|---|---|
| policyPreview | policy，host?:String，app?:String，port?:Int | {version,conflicts:[String],decision?:{action,reason,ruleID?,endpointID?,routeID?}} |
| updateRules | 无 | {version}；活跃客户端自动重载 |
| clearLearning | expected | {} |
| networkChanged | expected, networkID | {}，清除 DNS、线路和学习缓存 |
| cloudflareLogin | cloudflare:{hostname,helper,stateDir} | {}，浏览器完成 Access 后返回 |

## 系统扩展

[三个 Provider](extensions.md) 只主动连接监管者发布的 `127.0.0.1:bridgePort`。本机握手与 Linux 出口分别认证，不共用身份或协议：

1. [监管者](../core/daemon.js)仅为需要扩展的会话生成[独立临时身份](../core/src/client/bridge-identity.js)。`certificate` 是完整叶证书 DER、`token` 是另行随机生成的 32 字节，均用标准 Base64 写入私有快照与 Provider 配置。P-256 私钥只在监管者与受管入口的内存中，经父子 IPC 交接；不在用户配置、恢复记录、控制快照或线路助手中。
2. 连接只允许 TLS 1.3、`TLS_CHACHA20_POLY1305_SHA256`、ALPN `twinferry/local-2`。扩展[禁用会话恢复并核对本代证书](../apps/macos/Extensions/BridgeTLS.swift)，只在这次验证中指定信任锚，验证服务器身份 `127.0.0.1`，不得从网络获取证书或改动系统信任。有效期从生成前一天至生成后 365 天；长期连续运行到期须停止并重新启动服务以建立新身份。
3. TLS 校验通过后，扩展单独发送 32 个原始令牌字节。入口只在令牌正确且未夹带请求时应答单字节 `00`。无效令牌或同批提前请求得到 `01` 后关闭，令牌截断则直接关闭。只允许在收到单独的 `00` 后发送目标、应用标识或 DNS 查询。不要把令牌放进业务 JSON、日志或连接事件。

认证后每条连接以一行 UTF-8 JSON + LF 开始。请求为 `{kind,host?,port?,domain?,app?,protocol?,query?}`，其中 host 是目标端点，domain 是该流可靠的目标名称。应答为 `{ok:true,...}` 或 `{ok:false,code}` 加 LF。扩展在成功前不发送后续数据，撤销则关闭通道。

| kind | 成功后的方向和边界 |
|---|---|
| probe | 只检查本机桥能否认证和应答，不证明已到达出口 |
| tcp | 一条 TCP 流。沿用[DATA/END](../core/docs/architecture.md#帧与应用字节流)，类型 0/1，uint16BE 长度，DATA 至多 16384 字节，END 必须为空。各方向独立结束，不依赖 TLS 半关闭，本机不发心跳 |
| udp | 每个目标一条连接。双向 uint16BE 长度 + 数据报，保留零长度包 |
| ip | 每个 IP 会话一条连接。应答包含 mtu、includedRoutes、excludedRoutes 和 dnsServers，随后双向 uint16BE 长度 + 原始 IP 包 |
| routes | 仅在已有 IP 会话时订阅。确认后发送首份和变更后的完整路由投影，每行一份，失联时重新建链 |
| dns | 每个查询一条连接。protocol 为 tcp 或 udp，query 为无长度前缀的 base64。响应 direct:true 由 Provider 直发原解析器，或 answer 为出口回复的 base64；任何错误不得解释为直连许可 |

监管者向入口通过私有 IPC 更新组件就绪、实际拨号端口和 TUN 防环地址。同一监管者重启入口时保留桥端口、证书与令牌，监管者换代必须全部重新核对。核心实现：[本机桥](../core/src/client/bridge.js)、[路由订阅](../core/src/client/packet-routes.js)、[客户端监管](../core/src/control/session.js)。
