# 设备和账号

[Direct](src/api.rs) 负责显式登录、状态、设备列表、主机建房，以及主控端按设备 ID 加入房间。运行时只使用本次安装的授权，不读取官方客户端配置。`uu-host` 和 `uu-client` 使用各自的 profile，即使共用状态目录，授权文件和登记的设备也互相独立。

## 应用描述

- 默认编译使用 [loopback.json](src/loopback.json)，只能与显式配置的回环测试源通信。
- 发行包通过 `UU_TRANSPORT_APPLICATION` 指定 [netease.json](src/netease.json) 的绝对路径并嵌入二进制，内置参数与用户的登录令牌不同，不能作为不可提取的秘密。正式包不接受 `api_base`。
- HTTPS 验证服务端身份，不跟随重定向，不自动重放账号请求。应用参数的选择顺序和状态目录见[配置说明](../../docs/configuration.md)。

## 登录和恢复

1. [登记和扫码](src/enrollment.rs)：先持久化随机安装标识，登记成功后立即保存设备 ID。首次登记提交名称、客户端/系统/机器标识及[硬件摘要](src/registration.rs)。Linux 包括可读的系统版本、主板、CPU、显卡、网卡 MAC、内存及标称屏幕尺寸；macOS 只读取系统版本、机型、CPU 和内存，网卡 MAC 留空。不采集画面或读取主机名。
2. 登录挑战和进度以事件交给发起登录的调用方：终端程序显示在控制终端，`uu-client` 的机器接口写入调用方的管道。扫码后等待手机确认，二维码过期则重新生成，只有成功兑换后才原子替换授权。取消登录保留此前的授权。退出登录只删除本机授权，保留安装标识和设备登记，再次扫码时不会登记成新设备。
3. [持久化](src/store.rs)：账号绑定服务源、profile、应用和平台。状态与锁文件不随程序分发。同一安装重启复用授权。
4. 每次建房或加入房间只获得房间票据和信令入口，连接所需 ICE 配置另由[房间信令](../uu-signaling/)下发。运行时监视登录代次，失效或重扫后旧代停止。错误码 1120 或信令明确报告账号过期才使对应代次失效；房间票据过期仅需重建房间。

## 主机设备卡片

主机在登录授权落盘后以及建房成功后调用 [Direct::sync_host_card](src/api/card.rs)。等待同步锁和以下三步共用 15 秒期限：

1. 向账号服务发送 `GET /api/v1/tool/fp/token?filetype=1`，签名包含查询串，正文为空。
2. 检查文件服务声明的大小上限，向 `req_url` 直接 POST [内置 PNG](assets/port-mapping.png)。`Authorization` 只含文件令牌，不附带账号签名、Cookie 或 CSRF。文件服务不决定账号是否失效。
3. 读取文件服务返回的顶层 `url`，以 `wallpaper_url` 字段签名提交到 `/api/v1/device/wallpaper`。上传和返回的 URL 都必须是 HTTPS 地址，并遵守回环限制。

账号服务返回 HTTP 200、`code=0` 且本地仍为同一代授权时，才在账号文件旁的 `.card.sha256` 文件写入安装、设备、用户和图片的联合摘要。该文件兼作同步锁，不持有账号写锁等待网络，不保存文件令牌或图片地址。

维护图片时在本 crate 目录编辑 [SVG](assets/port-mapping.svg)，使用 Noto Sans CJK SC Bold 和 `rsvg-convert assets/port-mapping.svg -o assets/port-mapping.png` 导出并检查缩略图。编译和运行不需要字体或绘图库。
