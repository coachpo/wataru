# 分开决定接管范围与业务路径

## 背景

同一台 Mac 需要让内网与大陆目标直连，也要支持按应用分流和完整 IP 出口。系统代理不能覆盖所有应用；透明代理可取得部分流元数据，但不会据此接管系统 DNS。多个域名还可能共享同一个 IP。

## 决策与理由

采用独立的接管配置和业务策略。透明代理使用系统真实提供的流信息，DNS 可显式选择独立 Provider。Packet Tunnel 在系统接管前投影包含和排除路由，进入虚拟接口的包只送往实际远端。依据 [Apple TN3120](https://developer.apple.com/documentation/technotes/tn3120-expected-use-cases-for-network-extension-packet-tunnel-providers) 和[路由约束](https://developer.apple.com/documentation/networkextension/routing-your-vpn-network-traffic)，不把 Packet Tunnel 当作本机二次代理，不用透明代理冒充完整 IP 隧道。

## 取舍

普通地址路由不能表达应用、域名或逐目标选线。无法忠实投影的用户规则必须提示冲突，不能忽略规则或让强制代理回落直连。依赖域名的外层通路需要独立的引导解析。大表规模、真实来源元数据和系统恢复须由[现场验收](../live-e2e.md)确认，不能从规则预览或设置对象推断。
