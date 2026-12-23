# 数据会话信令

控制面使用[本地身份提供者（Provider）](../uu-identity/README.md) 签发的短期票据和完整 WSS 地址。实现采用 [Engine.IO 4](https://socket.io/docs/v4/engine-io-protocol/) 和默认命名空间的 Socket.IO 文本事件子集。**事件契约由本项目定义，不是已经验证的 UU 服务接口。** 直接填入厂商服务地址不能代替提供者适配和接入授权。

## 建立与释放

1. 客户端仅接受 `wss://`，不跟随重定向。用 WebPKI 根证书校验服务器；如提供 PEM 证书文件则仅信任该文件中的证书，不跳过服务器名称验证。授权票据通过 `Authorization: Bearer …` 交给当前 WSS 服务器。
2. 服务器发 Engine.IO Open（含 `pingInterval`、`pingTimeout`，单位毫秒），客户端发送 `40`，服务端确认命名空间。TLS、升级和命名空间建立共用 15 秒期限。
3. 提供者完成配对和权限检查后必须发送 `42["paired",{"session":"…"}]`，其中 `session` 是本次配对唯一标识。等待匹配可由调用方取消；未收到配对事件不能发送描述。
4. 两端各发送一次 `42["soac",{"session":"…","data":{"sdp":"…","certificate":"…"}}]`，使用完整的纯数据 SDP 和 base64 编码的公开 DER 证书。信令只路由，不承担端点证书的实际 DTLS 校验。单条消息不得超过 2 MiB。消息中有会话身份信息，不打印请求、SDP 或第三方库的原始跟踪输出。
5. 收到当前配对的 `released`、`left`、`leave` 事件，或收到命名空间退出、策略拒绝时，必须终止会话。已匹配时，其他配对的迟到描述和释放事件不影响本次连接。`42["expired",{}]` 或 HTTP 401 表示需要核验登录状态。主动关闭不等待下一轮心跳。

Engine.IO Ping 在等待配对和后续会话期间均由信令层处理。只有对端的 Engine.IO Ping 可以刷新 `pingInterval + pingTimeout` 期限；其他消息或 WebSocket Ping 不能代替。突然断链、服务器重启和心跳超时只表示控制面故障；运行层决定是否保留仍健康的 RTC。重新配对必须重新获取票据，不恢复原有业务字节。

## 仅用于隔离测试的夹具

在一次性容器的项目副本中，准备一个独立的空目录，例如 `/tmp/uu-fixture`，从工作区根执行：

```sh
cargo run --offline --locked -p uu-signaling --example uu-fixture -- /tmp/uu-fixture
```

夹具只创建临时 Unix socket 和本机回环 WSS，输出一行 JSON 就绪信息，含 `provider`（`provider.sock`）及 `ca`（`ca.pem`）路径。只接受合成配置 `client`、`host`，初始均未登录。各自调用一次 `login`，客户端选择合成设备 `host`；夹具仅模拟已授权设备间的一次配对，重启清空授权。默认下发空 ICE 列表。可在目录参数后追加隔离测试用的 ICE JSON 文件路径，文件内容是整个 `ice` 对象，只能指向专用模拟环境。完成后销毁夹具进程及临时目录。

`cargo test --locked --offline -p uu-identity -p uu-signaling --all-targets` 覆盖身份状态、票据消费、WSS 信任、配对、心跳、断开和重新申请房间。它不测试网易账号、生产服务或实际中继。
