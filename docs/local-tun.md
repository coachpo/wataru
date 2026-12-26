# 本地 TUN 数据面、权限与选路

> **读取时机**：改动本地 TUN 入口约束、特权租约、数据面、上联选择或策略组之前
> **适用路径**：`apps/macos/Sources/LocalTunIPC/**`、`apps/macos/Sources/LocalTunService/**`、`apps/macos/Sources/LocalTunOwner/**`、`apps/macos/Sources/TwinFerry/LocalTun/**`、`networking/local-tun/stack/**`、`networking/local-tun/groups.js`、`networking/local-tun/policy.js`

[操作与恢复](../apps/macos/docs/local-tun.md) · [选择理由](adr/0005-local-tun.md) · [验收](local-tun-e2e.md)

## 接管与授权

同一工作区只有一个本地 TUN 会话。原有的 `.tun` 是远端 IP 隧道，仍以 [v7](packet.md) 传输原始包。本地模式将包还原成连接，不向远端发送 TUN 指令，不改变入口的身份和锁线。安装或停用其中一种模式不会迁移另一种。

```text
双渡 GUI ──签名受限的 XPC── 系统服务（创建 utun、限域路由、补充 DNS）
   │                         │ 交付接口描述符
   └─ 普通用户的 Rust 栈 ←────┘
         ├─ 本地策略：域名还原、应用归属、规则及策略组
         ├─ 代理：已存在的 SOCKS 监听 → 原内核、原身份和锁定线路
         ├─ 显式直连：绑定经核对的物理接口
         └─ 拒绝：不向任何业务目标交付
```

[安装客户端](../apps/macos/Sources/TwinFerry/LocalTun/ServiceInstallation.swift)通过系统管理员确认发布固定记录和独立服务，不把通用命令、可执行路径或任意文件操作暴露给运行期 IPC。安装、修复和卸载不同于日常启停。服务端检查安装用户，双方核对代码标识和具体签名摘要。未核实的客户端、其他用户、冲突记录和无归属的停用请求均不能控制当前会话。实现见[通信契约](../apps/macos/Sources/LocalTunIPC/Control.swift)、[服务端](../apps/macos/Sources/LocalTunService/)与[界面侧](../apps/macos/Sources/TwinFerry/LocalTun/ServiceClient.swift)。

本地构件不以 Team ID、Developer ID、Network Extension 权限或描述文件为前提。依赖 macOS 上的 [utun 内核控制接口](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/net/if_utun.h)、系统服务批准与进程信息接口，不代表系统一定允许加载，也不能把这些接口当作跨版本稳定的公开产品契约。正式分发、系统扩展部署和真实管理员授权须分别验收。

## 运行和释放

- 控制台在启动前和激活边界校验入口、配置与实例。工作区恢复、其他系统接管、入口变更和 Access 登录不能与接管争用网络。无权接管原监听的进程不能通过占用同一端口接收目标。参见[运行协调](../apps/macos/Sources/TwinFerry/LocalTun/Runtime.swift)。
- 服务准备专用接口，普通用户栈和策略就绪后才发布接口路由及补充 DNS。服务只接受[受限作用范围](../apps/macos/Sources/LocalTunService/NetworkPlan.swift)，不会更改系统默认路由。分域模式只使用双栈合成网段，允许复用已有映射。精确公网 IP 路由会影响所有进程，所有运行入口的活动线路都必须是[已确认直连出口](../apps/macos/Sources/TwinFerry/Model/CaptureAdmission.swift)的非回环数字地址通用 TCP；策略组外的入口和全局直连模式也不例外。
- [配置投影](../apps/macos/Sources/TwinFerry/LocalTun/RuntimePlan.swift)排除回环、引导地址、活动外层端点和解析器冲突。持续核对上联、DNS、路由和临时键的归属。TCP 目标交付前再确认原进程；转发器本身和未确认来源均不代理。不得靠一组长期不变的 IP 规避动态端点。
- 成员状态未知、停止或换代时撤回该入口的拨号许可，其他成员仍按规则工作。无可用成员时保留拦截并拒绝强制代理请求。入口重新建代后，先复核、再重新启用 TUN，不根据相同端口、同名线路恢复许可。
- [租约](../apps/macos/Sources/LocalTunService/LeaseRegistry.swift)绑定一条经验证的控制连接；控制台在心跳得到确认后才为协议栈续期。控制断开或租约过期，服务释放自己持有的接口和临时 DNS。栈监视父进程、子进程和续约文件；接口的最后一个描述符关闭后才可判定资源已完全释放。不能把一次「已停止」回复当作系统验证。
- 停机不回写旧的整机配置。休眠、上联变化、服务或数据面异常时不续用旧缓存，不自动接管其他网络。接管解除后新流量回归系统原有路径；这是范围内的按连接拒绝机制，不是系统级断网开关。

## 分流与交接

[普通入口](policy.md)和本地 TUN 分属两层。后者用[同一套规则组件](../networking/policy/)及[本地适配器](../networking/local-tun/rules.js)处理目标；不会改写入口内部策略。代理目标只引用当前工作区的稳定入口或组，不能从规则读取新端口、启动节点、变更线路锁定或选择任意远端。要固定到某一线路，应将相应入口锁定到该线路，然后选择这个入口。

在「按规则分流」下先执行必要保护，随后依次使用本地覆盖、[已确认的用户订阅、推荐方案](rule-sources.md)和未匹配动作。同一层按列表首条有效命中。精确域名、后缀、关键词、IPv4 / IPv6 单址与 CIDR、GeoIP、GeoSite、目标端口或范围、进程名和 Bundle ID 可用于本地规则。IP 类条件不凭空取得域名解析结果，见[解析许可](dns.md#本地-tun-分域解析)。全局代理和全局直连是用户对已接管范围的显式选择，暂停规则而不改写它们。

普通用户 [TCP 栈](../networking/local-tun/stack/src/)处理双栈、并发、背压与取消。代理请求经 SOCKS5 问候后，在发送 CONNECT 目标前核对已接受连接的反向四元组、监听进程及签名。HTTPS 和 WebSocket 字节透明传输，不解密用户 HTTPS。普通 UDP、QUIC、ICMP 不转发，只有发往虚拟解析器的 DNS 有专用处理。不能承诺浏览器必定回退 TCP。

## 策略组

[调度器](../networking/local-tun/groups.js)为**每条新 TCP 连接**选成员。组不嵌套，不含直连或拒绝成员，不会自动扩大已核验的入口清单。可以显式选择直连或拒绝。已有流不因调序、健康变化或更新而迁移。

| 模式 | 新连接如何选择 |
|---|---|
| 固定入口 | 只允许该入口；失效即失败。 |
| 自动选择 | 开启 URL-Test 后使用经代理的 HTTPS 检查结果、延迟容差和保持期。未开启时参考新业务建链的近期样本，不能从监听判断上游可用。 |
| 按序故障转移 | 按成员顺序寻找可用候选；可设置主线路恢复后是否优先回切。 |
| 负载均衡 | 按新连接轮询可用成员；不拆流，不提供权重或一致性哈希。 |
| 稳定出口 | 保持已选的可用成员，只有失效才换线。需要绝对固定时直接选入口。 |

[主动检查](../apps/macos/Sources/TwinFerry/LocalTun/HealthMonitor.swift)需用户明确配置并同意检测目标，复用[专用检查通道](control.md#主动链路检查)，校验真实 HTTPS 和状态码，按连续失败与恢复阈值判断，不计入普通业务流量。探测结果过期或代次不匹配不作可用证据。只有在原入口尚未接受连接、仍能确认未交接时，才可试同组后备；SOCKS 拒绝、身份不明、HTTP 业务失败或已交接后断流不能触发重放。

查看实际路径和统计口径见[连接中心](../apps/macos/docs/connections.md)。
