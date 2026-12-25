# UU 传输架构

```text
Mac 应用 → 本地 TCP 监听（官方 UU 远程，或 uu-client）
               ⇅ WebRTC 有序数据通道（直连或 TURN）
被控设备（Linux uu-host 或官方 macOS UU Remote）→ 该设备可达的 TCP 目标
```

两个程序共用协议和传输代码，各自使用独立的登录。基础映射不依赖两端版本相同；逐流[上传流控](docs/transport-contract.md#twinferry-可选的上传流控)按 SYN / SYN_ACK 显式协商，不从客户端名称或版本号推断。未提出该能力的主控端继续使用原消息。

- [uu-host](crates/uu-host/)：Linux 被控端的命令行和前台运行。无参数首次使用在控制终端登录；独立的 `run` 只读取已有授权。
- [uu-client](crates/uu-client/)：Mac 主控端的命令行、常驻会话和机器接口。唯一负责重连的地方是[会话循环](crates/uu-client/src/daemon.rs)。
- [uu-runtime](crates/uu-runtime/)：主机的授权监视与重连，以及两端共用的终端登录和只读状态接口。
- [uu-identity](crates/uu-identity/)：首次登记、扫码、账号存储、设备列表、主机建房、主控端加入设备房间和[主机卡片同步](crates/uu-identity/src/api/card.rs)。每个房间绑定发起请求的授权代次。
- [uu-signaling](crates/uu-signaling/)：经 WSS 进入房间，在两种角色下处理端口映射请求、连接描述、增量候选、心跳和会话终止。设备上线和数据连接是不同状态。
- [uu-rtc](crates/uu-rtc/)：建立 ICE、DTLS、SCTP 和数据通道，核验 DTLS 证书指纹。[链路](crates/uu-rtc/src/link.rs)由两种角色共用；主控端另在 SCTP 与 DTLS 之间[调节确认和在途数据量](crates/uu-rtc/src/sctp.rs)。只承载数据业务。
- [uu-wire](crates/uu-wire/)：工具请求、无头初始化、Echo 和映射消息编解码。
- [uu-mapping](crates/uu-mapping/)：主机侧对每条 SYN 独立解析和拨号；[主控侧](crates/uu-mapping/src/viewer.rs)维护常驻的本地监听，每条连接在主机上打开同一个目标。两侧都按流转发字节，处理背压、取消和收尾。

自建 `uu-host` 一次接待一个映射会话，单会话支持多条规则和并发连接。收到明确撤销或数据面中断时终止本次流，意外信令断开时停止接入、限时排空，然后重新建房。跨会话不重放数据。

## uu-client 的会话与本地端点

本地监听在进程运行期间不变，会话在它背后断开和更换。端口默认由系统在绑定时分配，再通过状态接口报告，不先探测后绑定。

1. 加入所选设备的房间，请求端口映射工具，发送 Offer，按主机的 Answer 建立数据通道。CONTROL 与 FILE 分别取得 DCEP 确认，且 CONTROL 收到可识别的初始化或 Echo 应答后，会话才就绪。每条 TCP 流还要取得与该请求匹配的开通确认。
2. 会话中断时，先更新状态，再复位仍由主机持有的流。主机已经正常结束的流，其数据都在本机，继续交付给应用。
3. 新接入的连接只在有限窗口内等待会话或主机确认。未登录或设备不存在时不等待；启动时短暂离线可能表示主机尚未重新开房，按[会话策略](crates/uu-client/src/daemon.rs)区分。
4. 重连采用有上限的退避。协商失败后，主机需要先得知前一主控已离开才能重新开房。期间的拒绝或离线不一定表示故障原因已变化；新会话只接纳尚未发出数据的连接，不迁移旧连接。

意外失去信令但数据通道仍可用时，会话继续使用。退出登录或重新扫码后，旧授权建立的会话在约 1 秒内结束。

## 传输依赖

使用 [Cargo.lock](Cargo.lock) 锁定的 webrtc-rs 0.17.4 数据层组件，不构建完整的媒体引擎。[依赖检查](tests/network-only.sh)同时检查 Cargo 依赖树和实际 ELF。设备卡片是通过 HTTPS 上传的静态 PNG，不参与 WebRTC 协商，也不传输屏幕画面。

## 与 TwinFerry 内核组合

外层映射只搬运字节，不读取内层凭据。授权主控还可以独立映射 Linux 可达的其他 TCP 目标，内层出口限制不约束这些映射。集成时核对[跨单元传输边界](../../docs/transports.md#uu-远程)。

## 文档入口

- [主机安装](docs/install.md) · [配置与机器接口](docs/configuration.md) · [身份与设备](crates/uu-identity/README.md) · [房间信令](crates/uu-signaling/README.md)
- [传输契约](docs/transport-contract.md) · [逐流额度决策](docs/adr/0004-upload-credit.md)
- [构建](CONTRIBUTING.md) · [隔离环境](docs/testing.md) · [独立互通](docs/transport-e2e.md) · [官方 macOS 被控端](docs/official-macos.md) · [上传压力与时延](docs/legacy-upload-e2e.md) · [历史归档](docs/legacy-e2e.md)
