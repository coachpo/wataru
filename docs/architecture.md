# 模块职责与运行架构

```mermaid
flowchart LR
    A["应用或 simple-tunnel"] --> C["uu-client 回环监听"]
    C --> M["uu-mapping 多流"]
    M --> D["uu-rtc 数据通道"]
    D <-->|ICE 选路| R["直连或 TURN"]
    R <--> H["uu-host"]
    H --> S["主机本地命名服务"]
    P["获授权的身份提供者"] -.房间授权.-> I["uu-identity"]
    I --> W["uu-signaling / WSS"]
    W -.配对与公开端点描述.-> D
    W -.配对与公开端点描述.-> H
```

| crate | 职责与接口 |
| --- | --- |
| [uu-client](../crates/uu-client/src/main.rs)、[uu-host](../crates/uu-host/src/main.rs) | 选择客户端或主机角色，不包含 GUI 和远控业务。 |
| [uu-runtime](../crates/uu-runtime/src/runtime.rs) | 解析角色配置，控制生命周期、错误分类和重建。一个实例一次管理一个对端；同一会话可有多条本地监听及多条 TCP 流。 |
| [uu-identity](../crates/uu-identity/src/lib.rs) | Provider::login/status/devices/room，通过 Unix socket 委托身份授权，不持有账号数据库。 |
| [uu-signaling](../crates/uu-signaling/src/lib.rs) | Signal::connect/send_description/recv_description/monitor/close。单一房间，后台控制心跳与数据面解耦。 |
| [uu-rtc](../crates/uu-rtc/src/lib.rs) | Peer::new/gather/connect/drive/close，按代管理 ICE、DTLS、SCTP 和 DCEP；route 输出实际候选类型。 |
| [uu-wire](../crates/uu-wire/src/lib.rs) | Frame::encode/decode，消息封装、序列和类型检查，不进行 I/O。 |
| [uu-mapping](../crates/uu-mapping/src/lib.rs) | client/host 接受有界双向 Pipe。流的读写、拨号、取消、背压完全独立于登录和图形环境。 |

## 连接顺序

1. 获取一次性房间授权；凭据失效时等待提供者报告可用，不使用后台交互或复制已有应用状态。
2. 建立受信任的 WSS 连接，响应 Engine.IO 心跳，等待配对。配对完成后，候选收集、完整描述交换和建链共用 45 秒期限。
3. 按设备配置收集 ICE 候选。客户端发起 offer，主机应答。只允许一个 data-only section。证书和描述必须来自同一获准房间，并与实际 DTLS 连接一致。
4. 两条有序 DataChannel 的标签、协议版本及就绪交换均通过后，开始本地 TCP 监听。Linux 收到已登记服务名时才连接本机端点。
5. 控制面意外中断时停止接入，允许健康旧流在期限内排空。明确撤销、身份失效或 RTC 中断则取消受影响的连接。旧代退出后申请新房间，重建监听，不重放已发送的应用字节。
6. 暂时故障按 1、2、4、8、16、30 秒上限退避；本地绑定冲突、明确拒绝、无效信任或路由策略等需要纠正配置或授权，进程会退出并报告错误。

## 与 simple-tunnel 的关系

映射进程只转发 TCP 字节，不持有 simple-tunnel 的 CA 私钥、服务端私钥或客户端凭据。Node 通过 `--server 127.0.0.1:40512` 拨号，通过 `--server-name` 校验 Linux 出口身份。在固定模式中，Node 接受本地连接后不等待协议首字节；每个 TCP 独立完成 TLS 1.3、ALPN `simple-tunnel/6`、AUTH `0x06` 和 OPEN/RESULT。Linux 出口可用 `--allow-target` 约束业务目标。

原生 SwiftUI 控制台只管理本地 Node 入口。选择 UU 线路表示使用已就绪的外部映射，不会代替用户登录、安装提供者或管理 Rust 服务。

## 传输依赖

映射只需要可靠、有序的数据通道，不建立音视频轨道。工作区直接组合 webrtc-rs 0.17.4 系列的 `webrtc-ice`、`dtls`、`webrtc-sctp`、`webrtc-data` 和 `webrtc-util`，版本以 [Cargo.toml](../Cargo.toml) 和 [Cargo.lock](../Cargo.lock) 为准。

- ICE 只使用本次配对提供的服务器和策略，不补充公共 STUN 地址。TURN 支持 UDP、TCP 和 TLS；TLS 校验服务器名，不提供 HTTP 代理转接。
- 数据面不引入完整 `webrtc`、`webrtc-media`、`rtp`、`rtcp`、`webrtc-srtp` 或媒体拦截器。DTLS 库能识别 SRTP 扩展，但会话拒绝媒体保护配置。
- [通道实现](../crates/uu-rtc/src/channel.rs)与[帧编码](../crates/uu-wire/src/lib.rs)共享消息上限。DataChannel 的 256 KiB 接收上限与单个 TCP 数据块的 16 KiB 上限分别约束传输和流控。

升级网络依赖时，按[测试指南](testing.md)复验[网络依赖](../tests/network-only.sh)、[双端协商](../crates/uu-rtc/tests/peer.rs)、[TURN](../crates/uu-rtc/examples/relay-fixture.rs)、[流控与关闭](../crates/uu-mapping/tests/mapping.rs)及[跨进程映射](../tests/acceptance.py)。

## 接入边界

两端必须支持 [`uu-transport/2`](transport-contract.md)、相同的数据通道布局和就绪握手。主机只接受本地登记的服务名，不允许客户端提交任意拨号目标。与其他客户端的互操作不在已验证范围内。

[本地身份提供者](../crates/uu-identity/README.md)负责设备登记、登录及访问控制。它签发的票据包含 WSS 地址和 ICE 配置。双方收到[配对事件](../crates/uu-signaling/README.md)后才能交换纯数据 SDP 与公开的端点证书。

实际接入第三方网络服务须具备适用授权和受支持的身份、信令、候选及中继契约，参见[网易软件许可及服务协议](https://uuyc.163.com/docs/software-license.html)第 2.1、3.2.1、3.2.3、3.2.4 条。Provider 的配对事件和隔离测试结果不能代替真实服务验证。
