# 本机桥使用本代叶证书和独立令牌

## 背景

本机回环端口可能在进程重启时被其他程序占用。扩展提交目标信息前必须确认对端，入口也需要确认调用者。受 [Network.framework 的 PSK 限制](https://developer.apple.com/documentation/technotes/tn3213-moving-from-multipeer-connectivity-to-network-framework)，本机桥不依赖 TLS 预共享密钥。

## 决策与理由

本机桥使用 TLS 1.3 和独立 ALPN。监管者为本代创建回环叶证书和独立随机令牌。扩展只为当前连接验证指定证书，不安装系统根。确认服务器身份和协商结果后才发送令牌，入口接受后才传送业务信息。详细顺序见[本机通道](../control.md#系统扩展)。

## 取舍

入口重拉可沿用同一监管者的身份，监管者换代必须更新授权配置。逐连接认证有开销，不能以明文、本地端口或放宽证书检查替代。SwiftPM 测试覆盖协议行为，[跨包检查](../native-pair-e2e.md)另用独立 Swift 进程；两者都不等于系统已批准扩展。
