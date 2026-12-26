# macOS 网络扩展验收

先检查 Provider 声明和设置对象，再验证真实回环握手。仅在获准的原生 Mac 隔离副本中，按[原生测试准备](../apps/macos/CONTRIBUTING.md#验证边界)执行：

```bash
bin/test-macos --filter WataruNetworkTests
```

## 可重复检查

| 层次 | 判据 |
|---|---|
| [Provider 契约](../apps/macos/Tests/WataruNetworkTests/ProviderContractTests.swift) | 包声明指向正确的三个类，组件流不回流，启动中取消须收回在途任务。 |
| [IP 设置](../apps/macos/Tests/WataruNetworkTests/PacketSettingsTests.swift) | 比对双栈包含与排除路由、MTU 和 DNS，拒绝无效组合。构造成功不代表系统已安装路由。 |
| [Swift 与 Node](../apps/macos/Tests/WataruNetworkTests/NodeBridgeTests.swift) | 使用真实回环桥，核对本代证书、`wataru/local-1`、独立令牌及确认顺序；核对 TCP 半关闭、UDP 边界和 DNS 路径。 |
| [通道故障](../apps/macos/Tests/WataruNetworkTests/ChannelTests.swift) | 双向结束前的 TLS 关闭和残缺数据报都必须报错。路由订阅须整表更换；代理 DNS 故障不能回落到原解析器。 |

影响本机桥时，还须按[应用包检查](macos-e2e.md)运行独立编译的 [Swift 对端](../tests/packaging/PacketPeer.swift)，不能只在 SwiftPM 测试宿主中握手。

这些检查不安装或激活系统扩展。实际授权、流量接管、应用元数据及停止后的网络恢复见[现场清单](live-e2e.md)。
