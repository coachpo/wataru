# 出口切换、多入口与换机恢复验收

仅在获准的原生 Mac 隔离副本中，按[验证边界](../apps/macos/CONTRIBUTING.md#验证边界)运行 `bin/test-macos`。使用临时用户、公开身份、动态监听和合成助手。入口之间使用可区分的目标，不借用在用代理端口、用户账号或映射。

## 固定入口与出口切换

[切换用例](../apps/macos/Tests/WataruTests/SwitchingTests.swift)用控制替身固定回执的先后，核对控制台一侧的事务：

1. 同一个监听依次使用本机直连、两个出口的自动选路和指定线路，不弹确认、不停止入口，代理地址不变；系统代理的设置和归属记录也不变。
2. 收到回执前仍显示并使用原来的出口。失败、取消后保持原样并说明原因；连续点选只执行最后一次；已经生效的切换不被迟到的取消撤销。
3. 应答丢失、写盘失败和重新打开控制台时，以正在运行的入口为准补写或丢弃候选。旧监管者不认识切换时询问是否重启。
4. 全新安装没有出口也能启动；添加出口不改变当前去向。

[原生集成测试](../apps/macos/Tests/WataruTests/NativeIntegrationTests.swift)再经真实内核核对：切到身份不符的线路被拒绝，长连接留在原来的出口，直连与出口往返切换后监听不变。

## 本机网络出口

[出口用例](../apps/macos/Tests/WataruTests/ExitTests.swift)检查身份的创建、更换和退回、导出内容不含私钥、端口与远端 IP 隧道的冲突，以及应答丢失后的状态。原生集成测试用包内内核签发身份、启动出口，经它访问真实目标，核对出口一侧的计量，再分别停止入口和出口。

## 入口隔离与恢复

[原生集成测试](../apps/macos/Tests/WataruTests/NativeIntegrationTests.swift)通过真实的控制桥、监管者、入口、TLS 出口和目标验证：

1. **同一控制台，两条业务路径。** 两个入口分别锁定 UU 和 Cloudflare，向相同目标发送 SOCKS5h、HTTP 和 CONNECT 请求。比较目标接收次数、线路和入口流量，不能只看监听状态。
2. **通用 TCP 复用映射。** 验证映射故障、恢复、错误凭据和跨入口停止请求。切换或关闭一个入口不影响另一入口的长连接，外部映射仍由原程序管理。
3. **空目录恢复。** 导出已保存配置，在另一个临时用户目录导入；缺身份不能启动。重新关联测试身份并导入副本，移走外部材料后重开，以两条新连接分别核实路径。

[入口集合](../apps/macos/Tests/WataruTests/EntryCollectionTests.swift)另查移除保护、接管互斥和全部停止；[备份测试](../apps/macos/Tests/WataruTests/ConfigurationBackupTests.swift)核对损坏文件、身份路径与回退。[界面测试](../apps/macos/Tests/WataruTests/MountedConsoleTests.swift)只验证离屏交互。全新机器安装、真实设备与跨网业务见[现场清单](live-e2e.md)。
