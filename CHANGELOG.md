# 更新记录

## 1.0.0 · 本地候选，未发布

- 集成原生 TwinFerry 控制台、内置 Node.js 26.15.1 LTS 运行时及独立 UU、Cloudflare 传输；Linux 提供统一 GNU 软件包和管理命令。
- 增加系统代理、透明代理、独立 DNS 与 Packet Tunnel 目标。系统扩展需相应签名和系统授权。
- 增加五类业务策略、域名和双栈地址规则库、来源应用规则、规则预览、临时路径、按网络选择线路和故障切换。
- 保留 `simple-tunnel/6` 的 TCP 和固定映射语义。增加 `twinferry/7` 数据报和 IP 出口，UU 新双方可协商独立的上传流控。
- 增加一次性配置导入、接管归属恢复和多线路诊断。升级前请阅读[迁移说明](docs/migration.md)及[已验证范围](docs/acceptance/README.md)。
