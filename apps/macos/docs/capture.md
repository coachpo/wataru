# macOS 接管与恢复

> **读取时机**：改动系统网络偏好、登录后恢复或后台退出顺序之前
> **适用路径**：`apps/macos/Sources/Wataru/Capture/**`、`apps/macos/Sources/Wataru/Model/NetworkRecovery.swift`

**接管决定哪些流量进入 Wataru，分流决定这些流量走哪条路径。** 在首次配置的「线路与接管」或「设置 → 入口」中选择接管方式。菜单栏可切换已配置的方式。

控制台顶部的[本地 TUN](local-tun.md)是另一种工作区级模式。它通过独立的管理员授权服务接管指定范围，在本机进行 TCP 转换，不使用系统扩展。下文的 Packet Tunnel、Linux 端和独立 DNS Provider 要求不适用于它。

| 接管方式 | 生效范围 | 核对位置 |
|---|---|---|
| 手动代理 | 明确使用本地 SOCKS5、HTTP 或 CONNECT 的应用 | 应用里的代理配置和本地监听地址 |
| 系统代理 | 所选网络服务上遵守系统代理设置的应用 | 系统代理配置、例外和实际连接记录 |
| 透明代理 | 系统扩展收到的适用 TCP、UDP 流 | 透明代理连接状态、可取得的应用标识和规则命中 |
| 远端 IP 隧道 | 系统按双栈目的路由交给虚拟接口的 IP 包 | VPN 状态、实际路由和 Linux 出口 |

**固定 TCP 映射不使用上述自动接管。** 映射目标是 Linux 侧地址。例如，目标为 `127.0.0.1:8080` 时，访问的是 Linux 主机的 8080 端口，而不是 Mac 上的服务。

## 系统代理

1. 选择「系统代理」，勾选要修改的网络服务。要在 Wi-Fi 和有线网络间切换，可同时勾选两者。列表来自当前网络位置中已启用、支持代理的服务。切换网络位置后可刷新列表；新建的同名服务不会自动接管。
2. 应用配置并启动服务。macOS 可能要求授权写入系统网络偏好。Wataru 取得写锁后，按监管者报告的**实际**地址和端口再次检查监听，才设置 HTTP、HTTPS、SOCKS 代理。自动端口会使用分配结果，通配地址会使用对应的回环地址。
3. 接管期间暂停原先启用的 PAC 和自动发现，保留原代理例外、简单主机名例外、PAC URL 和脚本。例外可能让流量根本不进入代理；系统代理也不能强制接管忽略这些偏好的应用或所有 UDP 流量。

「已配置」只说明对应网络服务的设置，不证明任一出口可用。检查目标时应同时查看连接记录和线路检查结果。

## 透明代理、DNS 与 TUN

本节中的 TUN 仅指「远端 IP 隧道」。

这三项需要[具备网络扩展能力的签名构建](operations.md#developer-id-分发)。切换前会检查构建类型，以免为临时签名应用无法使用的扩展中断现有服务。检查构建类型不等于系统已批准启动。按系统提示授权；如需批准后重试或重启 Mac，完成相应操作后再次选择「重试接管」。

**先核对通用 TCP 的上游。** Wataru 只能看到拨号点，不能从地址或端口判断后面是否还有转发器。启用透明代理或远端 IP 隧道时，只有列出的每个地址都直接连接出口服务，才选择「确认直连并继续」。即使填的是非回环 IP，经过端口映射、其他转发器或无法确认上游时也应取消，改用手动代理、系统代理或[本地 TUN 分域 Fake-IP](local-tun.md)。回环地址不能用于这两种扩展接管。

检查包括自动备用线路、规则引用的线路及其他正在运行或启动的入口；锁定时只检查该入口的所选线路。远端 IP 隧道不能与其他入口同时运行。自动启动会等待各入口首次核对后台和接管记录。入口状态未知时先刷新，配置损坏时先修复并重新载入；主入口仍有未撤销的扩展接管时，先恢复网络设置。

直连确认仅对本次打开的入口、具体线路及其出口身份、拨号地址和端口有效，不写入配置或备份。只改名称无需重认，更改服务器名、CA 或客户端凭据引用后需重新确认。自动启动遇到「待确认」时，点对应的入口继续；确认期间线路或运行实例已变化时，请核对后重试。

- **透明代理**可以利用系统提供的应用签名标识、目的地址和可用域名。系统没有提供的元数据不作推测。透明代理本身不改变系统 DNS。保持本地解析时，应用可能先在本地查询域名。
- **独立 DNS 代理**需在透明代理或 TUN 下主动勾选。macOS [一次只允许一个 DNS 代理](https://developer.apple.com/documentation/networkextension/nednsproxymanager/isenabled)，启用它时会停用其他应用的 DNS 代理；Wataru 无法读取或替用户恢复其他应用的配置，停止后需在原应用中重新启用。「DNS 配置已启用」仅指系统已启用配置，不代表每次查询都成功。应用自行使用的加密 DNS 不属于普通 53 端口查询。
- **TUN 的 DNS 选择**：UU 远程、Cloudflare 或使用域名拨号的通用 TCP 需要独立 DNS 代理，避免隧道故障时还要依赖该隧道解析重连所需的地址。只有全部线路都用 IP 直连出口时才可不选，沿用隧道 DNS 设置。开启独立 DNS 代理时，先配置 DNS 再启动 TUN，不向虚拟接口重复注入默认解析器。普通业务查询按分流策略和实际可用的来源信息处理；组件自身和无法识别来源的引导域名保留本地解析。可见的应用信息和实际解析路径仍需结合系统环境核对。
- **TUN 入口设置**：MTU 取值为 1280–9000 字节，必须与出口能力匹配；「额外排除的 IP 或 CIDR」接受以空白或逗号分隔的双栈地址或网段，不接受域名。启用前确认 UU 信令、P2P、TURN、Cloudflare 和引导 DNS 的实际端点不会经虚拟接口回到自身。动态端点变化后需重新核对。系统可能停用其他企业 VPN。
- TUN 的分流依据是**接管前的 IP 路由**。Wataru 使用 [enforceRoutes](https://developer.apple.com/documentation/networkextension/nevpnprotocol/enforceroutes) 而非 `includeAllNetworks`，让显式包含路由指向隧道、排除路由指向当前主网络接口，优先于本地路由。已进入虚拟接口的包通过真实隧道送往[Linux 出口](../../../docs/linux-tun.md)，不能再当作本机代理请求改走直连。普通目的地址模式没有可靠的来源应用标识，也不能仅凭共享 IP 判断域名。需按应用分流时请选择透明代理。

「连接中」「正在恢复」和「已连接」来自系统报告的不同阶段。创建配置或启动本地监听并不意味着隧道已接通。系统接管失败时，本地入口可继续运行并单独诊断；请核对接管状态，不能据此认定系统流量已走代理。

## 停止、异常与升级

- 仅退出控制台并保留后台时，原生进程继续核对监听和接管状态。监管者重启客户端后，只有属于同一后台和运行配置的接管才能跟随新的实际端口或扩展通道。切换动态端口时只更新仍由 Wataru 管理的代理组，对其余组保留外部修改并提示冲突。不能确认后台时，不依据旧 PID 猜测归属。
- 停止服务前先撤销接管。系统代理按服务 ID 和协议分别核对：只有启用状态、地址、端口仍与本次写入一致的一整组才恢复。某一组被用户或其他程序更改，不影响其他组的恢复。接管期间被编辑的 PAC 不会被自动重新启用。网络扩展配置按扩展标识和本次会话标记核对，只移除 Wataru 创建的对应配置；停止服务并非卸载系统扩展。
- 透明代理和 TUN 的[停止操作是异步的](https://developer.apple.com/documentation/networkextension/nevpnconnection/stopvpntunnel%28%29)。Wataru 等待同一连接确认断开或失效，复核配置归属后再移除相应条目。超时不会视作停止成功，保留恢复记录；请检查系统连接状态后重试停止。
- 异常退出后重新打开应用。确认后台已不存在时，按用户数据目录中的 `capture.json` 恢复；该文件不保存扩展通道令牌、PAC 内容或 URL。若恢复失败，保留记录，在「设置 → 入口」检查提示并选择「重试恢复网络设置」。恢复完成前不要手工移除该文件。若应用无法打开，可在系统设置中分别核对相应网络服务的代理、VPN 和 DNS 配置。
- 主配置 `config.json` 无法读取但仍有有效的 `capture.json` 时，可在控制台选择「仅恢复网络设置…」。确认后只撤销刚才核对的那一次接管，不认领或停止未知后台，也不改写主配置。恢复期间现有连接可能中断；主配置需另行修正并重新载入。
- 升级、回退或卸载前请选择停止后台并退出，确认设置已恢复。不要把其他版本的 PID、套接字或恢复记录复制过来。卸载时从访达删除应用，macOS 会[一同卸载关联的系统扩展](https://developer.apple.com/documentation/systemextensions/installing-system-extensions-and-drivers)。

平台约束参见 Apple 的 [TN3120](https://developer.apple.com/documentation/technotes/tn3120-expected-use-cases-for-network-extension-packet-tunnel-providers)、[TN3134](https://developer.apple.com/documentation/technotes/tn3134-network-extension-provider-deployment)、[透明代理说明](https://developer.apple.com/documentation/networkextension/netransparentproxyprovider)、[DNS 代理管理](https://developer.apple.com/documentation/networkextension/nednsproxymanager)及 [VPN 路由说明](https://developer.apple.com/documentation/networkextension/routing-your-vpn-network-traffic)。
