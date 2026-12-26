# Wataru v1 验收索引

按[产品验收标准](product-acceptance.md)选择场景。下面是复验入口，不是通过记录。受验版本以[版本文件](../VERSION)、提交或工作树及实际构件摘要共同标识。

| 范围 | 检查入口 | 需要核对 |
|---|---|---|
| 内核与协议 | [TCP、数据报与取消](protocol-e2e.md) | 身份与授权顺序、首帧、截断、排空、半关闭 |
| 线路 | [UU 与双线路](uu-e2e.md)、[UU 传输](../transports/uu/docs/transport-e2e.md) | 组件监管、路径、授信、目标交接与恢复 |
| 代理策略 | [分流和选路](routing-e2e.md)、[DNS](dns-e2e.md) | 实际落点、强制规则、解析隔离、不重放 |
| 本地 TUN | [规则、订阅与连接](local-tun-e2e.md) | 虚拟包、真实用户态栈、入口归属、租约与失效 |
| macOS | [应用和镜像](macos-e2e.md)、[入口与换机](entries-e2e.md)、[系统扩展](extensions-e2e.md) | 原生构建、独立进程、本机桥、备份恢复 |
| Linux | [软件包](linux-e2e.md)、[IP 出口](linux-tun-e2e.md) | 普通用户安装、组件、身份、设备和转发 |
| 跨端 | [两端成品互通](native-pair-e2e.md)、[网络与性能](network-e2e.md) | 双栈、QUIC、故障恢复、长连接与资源释放 |
| 实际系统 | [现场清单](live-e2e.md)、[官方 UU Remote 被控端](../transports/uu/docs/official-macos.md) | 签名、权限、真实账号、网络和回退；须另行授权 |

## 构件与完整性

[CI](ci.md)按原生架构构建 Linux 包及 macOS 普通版、Loopback 版测试镜像；以同一批次的校验清单核对文件。测试镜像不能改名后分发。分发件应在正式签名、公证和附票后独立核验。

按[端到端验收规则](../CONTRIBUTING.md#端到端验收)记录命令、平台、输入、结果及未验证事项。离线夹具不证明实机授权或真实线路，未经验证的构件不沿用其他构件的结论。
