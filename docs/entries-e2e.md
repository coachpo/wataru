# 多入口与换机恢复验收

仅在获准的原生 Mac 隔离副本中，按[验证边界](../apps/macos/CONTRIBUTING.md#验证边界)运行 `bin/test-macos`。使用临时用户、公开身份、动态监听和合成助手。入口之间使用可区分的目标，不借用在用代理端口、用户账号或映射。

## 入口隔离与恢复

[原生集成测试](../apps/macos/Tests/WataruTests/NativeIntegrationTests.swift)通过真实的控制桥、监管者、入口、TLS 出口和目标验证：

1. **同一控制台，两条业务路径。** 分别锁定 UU 和 Cloudflare，向相同目标发送 SOCKS5h、HTTP 和 CONNECT 请求。比较目标接收次数、线路和入口流量，不能只看监听状态。
2. **通用 TCP 复用映射。** 验证映射故障、恢复、错误凭据和跨入口停止请求。切换或关闭一个入口不影响另一入口的长连接，外部映射仍由原程序管理。
3. **空目录恢复。** 导出已保存配置，在另一个临时用户目录导入；缺身份不能启动。重新关联测试身份并导入副本，移走外部材料后重开，以两条新连接分别核实路径。

[入口集合](../apps/macos/Tests/WataruTests/EntryCollectionTests.swift)另查移除保护、接管互斥和全部停止；[备份测试](../apps/macos/Tests/WataruTests/ConfigurationBackupTests.swift)核对损坏文件、身份路径与回退。[界面测试](../apps/macos/Tests/WataruTests/MountedConsoleTests.swift)只验证离屏交互。全新机器安装、真实设备与跨网业务见[现场清单](live-e2e.md)。
