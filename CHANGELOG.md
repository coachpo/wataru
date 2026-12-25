# 更新记录

## 1.0.0 · 本地候选，未发布

- 新增可选的本地 TUN 代理，按指定范围将 TCP 连接交给已有入口、直连或拒绝。系统服务需单独授权；原有 TUN 配置仍表示远端 IP 隧道。
- 可使用分域 Fake-IP、按应用覆盖、跨入口策略组、离线智能分流，以及 Clash / Mihomo 规则订阅和回退。不会导入第三方节点。
- 连接中心可查看跨入口流量、应用归属、实际线路和规则来源，从连接或应用添加规则。

- Mac 应用内置代理与 UU、Cloudflare 组件，不再需要外部 Node.js 或源码目录。Linux 出口可用一份软件包完成配置、诊断和升级。
- 一个窗口可独立管理多个代理入口。UU 与 Cloudflare 均可使用内置客户端或已有的外部映射；其他拨号点可选通用 TCP。支持将出口身份文件导入双渡，并逐入口检查实际线路。
- 内置 UU 可连接运行官方 UU Remote 的 Mac。诊断区分设备会话、映射确认和出口认证；切换同一设备的主控时请先释放原会话。
- 代理内核改为原生程序，应用和 Linux 软件包不再携带 Node.js，也不申请 JIT 签名例外。安装包更小，后台占用的内存更少。线上协议、凭据、配置和状态目录不变，可与已部署的出口和客户端混用，两端不必同时升级。
- 保留手动代理及面向出口的固定 TCP 映射。新增按网络服务管理的系统代理、透明代理、独立 DNS 和双栈 TUN。系统扩展需要相应签名和系统授权。
- 支持五类分流策略、按来源应用和目标编写规则、预览命中、查看连接和流量，以及按网络环境选择线路。在允许的故障场景中，新连接可转到备用线路。
- 旧 TCP 出口仍可使用。业务 UDP 和完整 IP 隧道需要升级并启用相应出口能力；可靠的 UU 上传背压需要两端都支持。
- 带 `Trailer` 声明但未分块的 HTTP 请求不再使本地入口退出。规则库文件损坏后可以通过在线更新修复，更新超时会说明原因。外层线路连接带接口标识的 IPv6 链路本地地址时可以建立 TUN。
- 可选择导入旧应用已保存的业务配置。升级前请阅读[迁移和回退](apps/macos/docs/migration.md)及[已验证范围](docs/product-e2e.md)。
- 从携带 Node.js 的旧构建升级时，先用旧版停止服务。Mac 上停止全部入口并退出后替换应用；Linux 上再用新包执行 `twinferry install`。退回旧 Linux 包时，先用新包执行 `twinferry uninstall`，再用旧包执行 `twinferry install`，见[升级与退回](docs/linux.md#从-100-旧版升级与退回)。配置、身份和账号授权不受影响。
- Linux 包需要 glibc 2.34 或更高版本，不再需要 libstdc++。`twinferry version` 不再输出 `node`。
- 省略私有 CA 时只使用内核自带的公共根证书，不读取系统信任库或 `NODE_EXTRA_CA_CERTS`。与旧构建相比少 6 个：Buypass Class 2 与 Class 3、QuoVadis Root CA 1 G3 与 3 G3、DigiCert Trusted Root G4、Certigna Root CA。出口证书由它们签发时，用 CA 文件指定；规则订阅也按这组根核对，来源的证书由它们签发，或服务器只支持 TLS 1.2 的 CBC、RSA 密钥交换套件时，改用本地文件。从源码运行时以 `twinferry-core client`、`twinferry-core server` 代替 `node client.js`、`node server.js`，选项不变，但空的监听地址会报错，不再表示监听全部接口；`daemon --entry` 只监管这两个角色，不再接受其他脚本。
