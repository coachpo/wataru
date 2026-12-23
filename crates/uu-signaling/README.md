# 主机房间信令

[Signal::connect_room](src/lib.rs) 使用本次建房的短期票据在 `/socket.io/?transport=websocket&EIO=4` 建立 WSS，仅通过 `X-NRD-AUTH` 传递票据，验证服务器名和证书链。进入房间前仅连接中断或超时才尝试下一个地址。

- [房间](src/room.rs)：发布 `room_info`，有效确认表示上线。只有 `be-controlled` 携带的二进制 ConnectOptions 明确选择端口映射工具才进入协商。通知、其他工具和单独 SDP 均不能接入。房间内定期请求 `refresh_reconnect_key`，未配对等待 900 秒后建新房间。
- [Socket.IO](src/packet.rs)：按包解析事件、确认和二进制附件。Engine.IO 心跳可插入附件之间。包总长上限 2 MiB，解压后的 SDP 上限 1 MiB。
- [描述交换](src/soac.rs)：按本次 ICE 标识和声明的对端及控制标识筛选 `soac`。接受明文 SDP、Base64 或附件形式的 gzip SDP。先发送 Answer，随后发送候选。使用协商的 BUNDLE 首段 MID 和索引；不保留媒体首段时使用数据段。信令传递 SDP 指纹；实际证书由 [RTC](../uu-rtc/) 在 DTLS 握手中核验。
- 仅当前连接的 `released` 或带本次 ICE 标识的离开事件终止会话。账号过期、票据失效和临时断链分别处理。后台任务独立维护心跳、续约和撤销监视。不得记录票据、完整报文、SDP 或 ICE 凭据。
