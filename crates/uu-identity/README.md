# 本地身份提供者接口

`uu-identity` 通过 Unix socket 调用本地身份提供者（Provider）。设备登记、交互式授权、账号凭据保管、设备访问权限和签发一次性房间票据由获授权的本地提供者负责。下列接口是本项目的适配契约，不是网易开放 API。程序不内置可登录网易的提供者，也不从其他应用读取账号或设备凭据。

提供者在可信的 Unix socket 上接受请求；该路径及父目录需由授权方管理。提供者应校验本机调用者、设备授权和角色，不能仅凭可选的配置名称判断权限。每次调用单独连接，请求和响应各为一行 UTF-8 JSON（以 LF 结束）。响应包含 `code`，成功时还要有 `data`。响应上限 1 MiB（含 LF）；登录期限 300 秒，其他请求 15 秒。取消即关闭连接，不自动重放。登录超时后应查询状态，不能推断已拒绝或已完成。

| 请求的 `action` | 其余字段 | 成功的 `data` |
|---|---|---|
| `login` | `profile` | `{"state":"authorized"}`；由提供者主持首次登记或重新授权 |
| `status` | `profile` | `{"state":"authorized"}`、`{"state":"expired"}` 或 `{"state":"login_required"}` |
| `devices` | `profile` | 形如 `[{"id":"host","online":true}]` 的可访问设备列表 |
| `room` | `profile`、`role`；当且仅当角色为 `client` 时指定 `device` | 短期 WSS 授权与本次连接的 ICE 配置 |

`profile` 为本地授权配置名，`device` 是不透明的目标设备标识。主机角色为 `host`，不能将映射目标地址或额外设备作为参数传给提供者。示例请求和响应（仅演示结构）：

```json
{"action":"room","profile":"client","role":"client","device":"host"}
{"code":0,"data":{"signaling_server":"wss://example.invalid/socket.io/?transport=websocket&EIO=4","token":"SYNTHETIC","ice":{"iceServers":[],"force_relay":false}}}
```

`code=0` 表示成功，`1120` 表示身份无效或已过期，其他非零值表示请求遭拒。提供者进程不可达、超时、响应无效分别返回不同错误；不把原始响应、地址、票据或 ICE 参数拼入报错。应用只获得本次连接所需的授权；登录凭据和私钥不在该接口传递。房间只授权一对设备，票据不跨会话复用。

信令事件、证书校验、离线夹具和真实服务的边界见 [uu-signaling](../uu-signaling/README.md)。
