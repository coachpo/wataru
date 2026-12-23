# 设备与账号身份

每个实例选择一种身份模式。`Direct` 在本机完成设备登记、扫码登录和房间申请；`Provider` 通过 Unix socket 调用本地身份服务。两种模式都不读取其他程序保存的身份。参见[运行配置](../../docs/configuration.md)和[接入边界](../../docs/architecture.md#接入边界)。

## Direct 模式

### 默认应用与签名

[构建脚本](build.rs)选择一个应用描述文件，[应用层](src/application.rs)将其作为编译期常量包含在两个程序中。Direct 模式无需在运行时另行提供应用描述文件、签名值或本地身份服务。内置签名值用于签署请求，不能代替用户的扫码授权。

- 未指定构建输入时使用 [loopback.json](src/loopback.json)。这是公开合成值，`issuer: "loopback"` 要求 `loopback_only=true` 和本机回环 HTTPS 地址；运行时覆盖签名值也不能改用外部服务。
- [正式应用描述](src/netease.json)指定服务地址、Windows PC 登记接口、应用参数、报告版本、User-Agent 和默认签名值。正式发行包在工作区根设置 `UU_TRANSPORT_APPLICATION="$PWD/crates/uu-identity/src/netease.json"` 构建。真实联调须由用户确认并参与。
- 固定源包可直接执行 `uu-host login` 或 `uu-client login`，不传配置。HTTPS 默认使用 WebPKI 及系统 CA 根；发行包也可将服务自己的公开 PEM 信任根编入可选字段 `api_ca_pem`，此时拒绝运行时的 `api_ca`。测试包只把公开测试证书编入客户端，合成 HTTPS 服务私钥不在程序中。详见[默认身份的路径和使用方式](../../docs/configuration.md#固定源登录)。
- 若设置 `UU_TRANSPORT_APPLICATION`，其值必须是应用描述文件的绝对路径。固定源构建使用 `"issuer":{"https":"https://issuer.invalid"}` 形式，运行时不接受 `api_base`。设备平台、客户端平台、登记路径、报告版本、User-Agent 及默认签名值随应用一起发布。应用描述文件会嵌入二进制，不能作为不可导出密钥的保管手段。无权分发的材料不应进入构建。
- 进程初始化时按 `UU_SIGN_KEY`、`identity.direct.sign_key`、包内默认值的顺序选择第一个非空值。登记、扫码、设备列表和房间请求共用该值。签名被拒绝时不会换值重试。签名值不打印，也不写入账号状态。
- [HTTPS 客户端](src/api.rs)生成 `x-param-sign`：对方法、路径、按键排序的非空 `x-param-*` 请求头与原始请求体依次做 HMAC-SHA256，区分空正文和 JSON 对象。`x-param-plat`、`x-param-vn`、`x-param-vc`、`x-param-pkgn`、`x-param-chn`、`x-param-lang`、`x-param-cnt` 及 User-Agent 取自应用描述。只信任指定根或 WebPKI 加系统 CA 根，验证证书与主机名；禁用代理、跳转和 HTTP 自动重试。响应上限 1 MiB，一般请求 15 秒，获取二维码、轮询状态和兑换登录单次 60 秒，整个登录最多 300 秒。

### 生命周期

1. [登记与扫码](src/enrollment.rs)：首次登录先保存稳定的客户端、系统和机器标识。默认名称来自角色和随机安装 ID，不读取主机名或其他应用数据。[设备摘要](src/registration.rs)只用于登记请求，不写入日志或授权文件。Linux 从系统文件、`sysfs` 和 `proc` 读取可用信息（包括物理接口 MAC）；macOS 从 `sysctl` 读取系统版本、CPU、机型和内存，显卡字段为 `["Apple"]`，MAC 为空。两端均使用标称尺寸 `1920x1080`，不初始化图形。登记成功后立即保存设备 ID；授权失败不会清除登记，登记或令牌兑换失败不会自动重放。
2. 生成挑战，使用状态查询票据轮询。等待扫码或确认时不兑换账号，服务端要求更新时换码；二维码过期（API 1190）、状态请求超时或暂时不可用会刷新挑战，不把未确认状态当成授权。只给显式登录的控制终端显示 Unicode 码及固定进度提示（已扫码、确认中、刷新中）。只有确认后才换取授权；读取响应中的 CSRF 与可选过期时间（服务当前通常不带 exp），本地解析不代替服务端认证。
3. [持久化](src/store.rs)：同目录私有临时文件写入、同步后原子替换。状态文件含设备标识、账号令牌和 CSRF，未加密，须保存在私有且可持久化的目录。绑定 HTTPS 源、profile、应用 ID 和平台。旁边的 `.login.lock`、`.write.lock` 是稳定的空锁文件，不要在运行中删除。取消登录保留已有授权；迟到的旧代失效不覆盖新登录。
4. `devices` 仅返回绑定及共享设备的 ID 和在线状态。主机调用 `room` 创建房间，客户端按不透明设备 ID 加入，不强制抢占，也不向自己发起连接。成功得到 `Room` 和 `LoginLease`；房间**不含 ICE**，需等[控制协商](../uu-signaling/README.md)成功。房间响应兼容 `signaling_server` 或 `signaling_list`。
5. 守护进程每秒检查本地授权是否仍为当前代。账号过期、服务端明确返回 1120 或信令报告账号失效时停止对应代次，不自动扫码。新授权落盘后恢复。单个 WSS 房间票据失效不是账号失效；重新请求房间，HTTP 暂时不可用、429/5xx 以及暂时性账号 API 拒绝按会话退避重试。

### 主机设备卡片

主机在登录授权落盘后以及建房成功后调用 [Direct::sync_host_card](src/api/card.rs)。等待同步锁和以下三步共用 15 秒期限：

1. 向账号服务发送 `GET /api/v1/tool/fp/token?filetype=1`，签名包含查询串，正文为空。
2. 检查文件服务声明的大小上限，向 `req_url` 直接 POST [内置 PNG](assets/port-mapping.png)。`Authorization` 只含文件令牌，不附带账号签名、Cookie 或 CSRF。文件服务不决定账号是否失效。
3. 读取文件服务返回的顶层 `url`，以 `wallpaper_url` 字段签名提交到 `/api/v1/device/wallpaper`。上传和返回的 URL 都必须是 HTTPS 地址，并遵守回环限制。

账号服务返回 HTTP 200、`code=0` 且本地仍为同一代授权时，才在账号文件旁的 `.card.sha256` 文件写入安装、设备、用户和图片的联合摘要。该文件兼作同步锁，不持有账号写锁等待网络，不保存文件令牌或图片地址。

维护图片时在本 crate 目录编辑 [SVG](assets/port-mapping.svg)，使用 Noto Sans CJK SC Bold 和 `rsvg-convert assets/port-mapping.svg -o assets/port-mapping.png` 导出并检查缩略图。编译和运行不需要字体或绘图库。

## Provider 模式

本地身份提供者负责设备登记、交互式授权、账号凭据保管、权限校验和房间票据签发。下列接口不是网易开放 API。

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
