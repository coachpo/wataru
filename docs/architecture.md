# Linux 被控端架构

```text
Mac 应用 → 官方 UU 远程本地 TCP 监听
               ⇅ WebRTC 有序数据通道（直连或 TURN）
Linux        uu-host → 本机 TCP 服务 / 局域网或其他可达 TCP 目标
```

- [uu-host](../crates/uu-host/) 与 [uu-runtime](../crates/uu-runtime/)：命令行、前台运行、只读状态接口、授权监视和重连。无参数首次使用在控制终端登录；独立的 `run` 只读取已有授权。
- [uu-identity](../crates/uu-identity/)：首次登记、扫码、账号存储、设备列表、[固定卡片同步](../crates/uu-identity/src/api/card.rs)及建房。每个房间绑定发起请求的授权代次。
- [uu-signaling](../crates/uu-signaling/)：经 WSS 确认上线，处理端口映射请求、连接描述、增量候选、心跳和会话终止。设备上线和数据连接是不同状态。
- [uu-rtc](../crates/uu-rtc/)：按连接请求中的 ICE 策略建链，基于 Offer 生成 Answer，核验 DTLS 证书指纹，建立 SCTP 和数据通道。只接受数据业务。
- [uu-wire](../crates/uu-wire/)：工具请求识别、无头初始化、Echo 和映射消息编解码。
- [uu-mapping](../crates/uu-mapping/)：对每条 SYN 请求独立解析和拨号，按会话、规则、流标识转发 TCP 字节，处理背压、取消和收尾。

一个运行实例一次接待一个映射会话，单会话支持多条规则和并发连接。收到明确撤销或数据面中断时终止本次流，意外信令断开时停止接入、限时排空，然后重新建房。跨会话不重放数据。

## 传输依赖

使用 [Cargo.lock](../Cargo.lock) 锁定的 webrtc-rs 0.17.4 数据层组件，不构建完整的媒体引擎。[依赖检查](../tests/network-only.sh)同时检查 Cargo 依赖树和实际 ELF。设备卡片是通过 HTTPS 上传的静态 PNG，不参与 WebRTC 协商，也不传输屏幕画面。

## 与 simple-tunnel 组合

如需内层 TLS、出口认证和固定业务目标，可另外运行 simple-tunnel 的两个进程。Mac 的 `client.js` 拨 `127.0.0.1:40512`，官方面板把本地 `40512` 映射到 Linux `127.0.0.1:39821` 的 `server.js`。映射不读取其私钥或认证信息。内层出口规则只约束经过该出口的流，不能限制主控端另建其他映射。
