# 数据会话信令

信令有两个入口，均接收 [uu-identity](../uu-identity/README.md) 提供的一次性授权，不直接处理账号或登录凭据。两条路径共用 WSS、[Engine.IO 4](https://socket.io/docs/v4/engine-io-protocol/) 心跳和 Socket.IO 默认命名空间，**不混用票据、事件格式或认证头**。仅接受 `wss://`，校验服务器名称和证书链，不跟随重定向。默认使用 WebPKI 根证书和可读的系统 CA 文件；指定 PEM 时只信任该文件中的证书。

## Direct 模式：`Signal::connect_room`

[房间协商](src/room.rs)将一对设备绑定到本次端口映射请求。房间上线只表示主机可以等待客户端；双方必须完成工具协商才能取得 ICE 配置并交换端点描述。真实服务与隔离测试的验证范围见[验收记录](../../docs/acceptance.md)。

1. 用 `Room.signaling_list` 中的地址接入 `/socket.io/?transport=websocket&EIO=4`，仅以 `X-NRD-AUTH` 发送房间票据。握手使用房间指定的毫秒期限，未指定时为 15 秒。仅在进入房间前的断链或超时才尝试下一个地址，不跨地址重放控制请求。隔离模式要求候选 WSS 使用回环 IP 和显式端口。
2. 主机发送 `room_info` 并等待 `be-controlled`。匹配该请求的 ACK 可直接返回含非空 `room_id` 和 `publisher` 对象的房间信息，也可使用 `success` 标签。确认后只调用一次 `published`，表示在线但未配对。房间确认、普通文本通知、非端口映射工具及单独的 SDP 都不会建立配对。主机在等待和配对期间按 30 秒间隔请求 `refresh_reconnect_key`，确认有效的更新后间隔变为 300 秒。密钥不持久化；等候配对 900 秒无结果返回超时，由运行层重新申请房间。
3. 客户端发送 `control`，附带本次 `app_control_id` 和 [uu-wire](../uu-wire/) 编码的端口映射工具请求。12 秒内须收到匹配的成功 ACK。两端从本次事件取得对端标识、ICE 事务和 `iceServers` / `force_relay`，不沿用历史配置。内外层配置矛盾时拒绝建链。
4. `soac` 路由核对本次 ICE 标识及所有声明的对端、控制标识。客户端发送 offer，主机发送 answer；双方完成本地候选收集后发送完整 SDP 并逐条发布候选事件。支持接收明文 SDP、Base64 或二进制附件形式的 gzip SDP。会话级私有属性 `a=x-uu-transport-cert:` 携带公开的 DER 证书（Base64），**要求两端支持且信令服务保留该属性**。信令不替代 [RTC 层](../uu-rtc/) 对纯数据 SDP、指纹和实际 DTLS 证书的校验。
5. `Signal::ice()` 返回本次会话的配置；`take_candidates()` 只能取一次，协商时应并行消费已去除 `candidate:` 前缀的增量候选。ACK 前的早到事件有界缓存；单个 Socket.IO 包含附件总计不超过 2 MiB，解压后的 SDP 不超过 1 MiB。不得记录票据、候选、ICE 配置、SDP 或完整报文。
6. 当前连接的 `released` 或带本次 ICE 标识的 `left` / `leave` 终止会话；其他连接的通知不影响本次配对。无 ICE 标识的房间离开表示信令断开。直连 WSS 升级 HTTP 401 表示重新申请房间（`RoomExpired`），不等于账号撤销；明确的账号失效码 1120 或 `expired` 返回 `LoginRequired`。

## Provider 模式：`Signal::connect`

此路径使用项目自定义的配对事件，不是网易账号房间协议。提供者签发完整的 WSS 地址、票据和 ICE 配置，不提供独立的候选事件流。

1. 授权票据通过 `Authorization: Bearer …` 交给当前 WSS 服务器。
2. 服务器发 Engine.IO Open（含 `pingInterval`、`pingTimeout`，单位毫秒），客户端发送 `40`，服务端确认命名空间。TLS、升级和命名空间建立共用 15 秒期限。
3. 提供者完成配对和权限检查后必须发送 `42["paired",{"session":"…"}]`，其中 `session` 是本次配对唯一标识。等待匹配可由调用方取消；未收到配对事件不能发送描述。
4. 两端各发送一次 `42["soac",{"session":"…","data":{"sdp":"…","certificate":"…"}}]`，使用完整的纯数据 SDP 和 base64 编码的公开 DER 证书。信令只路由，不承担端点证书的实际 DTLS 校验。单条消息不得超过 2 MiB。消息中有会话身份信息，不打印请求、SDP 或第三方库的原始跟踪输出。
5. 收到当前配对的 `released`、`left`、`leave` 事件，或收到命名空间退出、策略拒绝时，必须终止会话。已匹配时，其他配对的迟到描述和释放事件不影响本次连接。`42["expired",{}]` 或 HTTP 401 表示需要核验登录状态。主动关闭不等待下一轮心跳。

## 共同生命周期

Engine.IO Ping 在等待配对和后续会话期间均由信令层处理。只有对端的 Engine.IO Ping 可以刷新 `pingInterval + pingTimeout` 期限；其他消息或 WebSocket Ping 不能代替。突然断链、服务器重启和心跳超时只表示控制面故障；运行层决定是否保留仍健康的 RTC。重新配对必须重新获取票据，不恢复原有业务字节。

## 仅用于隔离测试的夹具

在一次性容器的项目副本中，准备一个独立的空目录，例如 `/tmp/uu-fixture`，从工作区根执行：

```sh
cargo run --offline --locked -p uu-signaling --example uu-fixture -- /tmp/uu-fixture
```

夹具只创建临时 Unix socket 和本机回环 WSS，输出一行 JSON 就绪信息，含 `provider`（`provider.sock`）及 `ca`（`ca.pem`）路径。只接受合成配置 `client`、`host`，初始均未登录。各自调用一次 `login`，客户端选择合成设备 `host`；夹具仅模拟已授权设备间的一次配对，重启清空授权。默认下发空 ICE 列表。可在目录参数后追加隔离测试用的 ICE JSON 文件路径，文件内容是整个 `ice` 对象，只能指向专用模拟环境。完成后销毁夹具进程及临时目录。

Direct 模式使用单独的 [direct-fixture](examples/direct-fixture.rs)，由 [隔离联调脚本](../../tests/direct.py) 配合合成 HTTPS 服务提供票据与模拟信令。它不使用本地提供者的 `paired` 事件。

`cargo test --locked --offline -p uu-identity -p uu-signaling --all-targets` 覆盖身份状态、票据消费、WSS 信任、配对、心跳、断开和重新申请房间。[房间测试](tests/room.rs) 还检查工具请求的二进制内容、早到候选、压缩 SDP、路由隔离和账号 / 房间失效分流。测试不接入网易账号、生产服务或实际中继。
