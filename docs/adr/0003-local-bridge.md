# 本机桥使用本代叶证书和独立令牌

## 背景

本机回环端口可能在进程重启时被其他程序占用。扩展提交目标信息前必须确认对端，入口也需要确认调用者。旧 TLS 1.3 PSK 方案在 SwiftPM 宿主中通过，却在[独立进程](../extensions-e2e.md#本机通道的设计依据)握手前失败。[Apple TN3213](https://developer.apple.com/documentation/technotes/tn3213-moving-from-multipeer-connectivity-to-network-framework)列出了 Network.framework 对该组合的限制。

## 决策与理由

保留 TLS 1.3 和独立 ALPN；由监管者为本代创建回环叶证书和另一份随机令牌。扩展只为当前连接验证指定证书，不安装系统根。确认服务器身份和协商结果后才发送令牌，入口接受后才传送业务信息。详细顺序见[本机通道](../control.md#系统扩展)。

## 取舍

入口重拉可沿用同一监管者的身份，监管者换代必须更新授权配置。逐连接认证有开销，不能以明文、本地端口或放宽证书检查替代。SwiftPM 测试仍覆盖协议行为，包级检查另用独立 Swift 进程；两者都不等于系统已批准扩展。
