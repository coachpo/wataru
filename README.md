# UU Transport

UU Transport 是用 Rust 编写的双端 TCP 映射工具，支持 P2P 直连和 TURN 中继。macOS 上的应用通过本地端口访问 Linux 主机上的命名服务。两端都可以无头运行，不依赖图形界面、音视频设备或 Node.js。

```text
macOS                                        Linux
应用 → 127.0.0.1:18080 → uu-client ⇄ uu-host → 127.0.0.1:8080
                           服务名 web
```

客户端用服务名选择目标，实际拨号地址由主机配置。两端通过有序 DataChannel 复用多条 TCP 连接，每条连接独立流控。暂时断线后，程序重新配对并恢复监听。中断的 TCP 连接需要由应用重新建立，已发送的字节不会重放。

## 选择身份模式

| 模式 | 适用场景 | 如何配置 |
| --- | --- | --- |
| Direct · 正式发行包 | 通过 HTTPS 登记、扫码登录、创建或加入房间，再通过 WSS 协商映射 | `login` 无需配置文件；`run` 需要明确的转发规则 |
| Direct · 源码默认构建 | 仅连接本机回环测试服务，不能登录网易 | 使用[回环测试配置](docs/configuration.md#本地文件) |
| Provider | 由本地 Unix 身份提供者管理登记、登录并签发配对票据 | 在两端配置 `identity.provider`，账号命令也要带 `--config` |

两种身份模式不会自动切换。正式发行包内置[应用描述](crates/uu-identity/src/netease.json)，无需用户配置应用签名值或部署本地提供者。应用参数不代替个人扫码授权。

Direct 模式下，`uu-host` 登录后会把[「该设备仅支持端口映射」提示图](crates/uu-identity/assets/port-mapping.png)设为设备列表的卡片背景。已有授权的主机下次建房时会补传，无需重新扫码。主机不采集屏幕，也不提供远程桌面。详见[设备卡片](docs/configuration.md#设备卡片)和[展示验收记录](docs/acceptance.md#设备卡片)。

## 支持平台

| 角色 | 平台 | 发行包内路径 |
| --- | --- | --- |
| 客户端 | macOS 通用版，最低版本标记 14.0（Apple Silicon / Intel） | `macos/uu-client` |
| 主机 | Linux ARM64 / x86-64，GNU 目标 | `linux-arm64/uu-host`、`linux-amd64/uu-host` |

本地打包目录 `dist/` 不随源码分发。可在该目录执行 `shasum -a 256 -c SHA256SUMS` 校验文件。macOS 临时签名、Linux glibc 符号版本和实际测试平台见[验收记录](docs/acceptance.md#交付与清理)。

## 快速开始

下面使用正式发行包和两端的默认身份。请先将对应程序加入 `PATH`，准备可写的配置目录，并确认 Linux 上的目标 TCP 服务已在 `127.0.0.1:8080` 监听。

1. **Linux 主机**：在 UTF-8 终端运行 `uu-host login`，用手机上的网易 UU 远程 App 扫码并确认。远程登录可以使用带 PTY 的 SSH 会话。按[双端配置示例](docs/configuration.md#双端映射示例)保存 `host.toml`，启动主机：

   ```sh
   uu-host check-config --config host.toml
   uu-host run --config host.toml
   ```

2. **macOS 客户端**：执行 `uu-client login` 并扫码确认，然后运行 `uu-client devices`。将在线主机的 `id` 填入示例 `client.toml` 的 `session.device`，启动客户端：

   ```sh
   uu-client check-config --config client.toml
   uu-client run --config client.toml
   ```

3. **检查映射**：另开终端执行 `uu-client status --config client.toml`。当 `session` 为 `connected` 且 `listeners` 包含 `127.0.0.1:18080` 时，用业务客户端连接该地址。`route` 显示实际选路：`p2p` 或 `relay`。

`run` 在前台运行，不要求控制终端。重启时使用与登录相同的系统用户和[状态目录](docs/configuration.md#固定源登录)。不带 `--config` 的 `status` 只检查本地授权，不表示服务在线。

## 与 simple-tunnel 集成

直接映射不提供 simple-tunnel 的内层认证。需要内层 TLS、出口认证和固定业务目标时，在两端分别运行 Node.js 入口和出口：

```text
Mac     应用 → 127.0.0.1:18080 client.js --target 127.0.0.1:8080
                          ↓ TLS，拨号地址与证书身份独立
               127.0.0.1:40512 uu-client
                          ⇅ 有序 DataChannel，直连或 TURN
Linux          uu-host → 127.0.0.1:39821 server.js --allow-target 127.0.0.1:8080
                          ↓ AUTH + 完整 OPEN 后才拨号
                        127.0.0.1:8080
```

此时客户端监听 `127.0.0.1:40512`，主机将服务 `simple-tunnel` 指向 `127.0.0.1:39821`。不要再让 `uu-client` 占用 Node 入口的 `18080` 端口。

## 构建和检查

在工作区根使用支持 Rust 2024 的工具链、系统 C 编译器和链接器。`UU_TRANSPORT_APPLICATION` 接受应用描述文件的绝对路径。正式包和回环包使用不同的产物目录：

```sh
# 在相应目标平台构建正式包；与回环测试包分开保存
UU_TRANSPORT_APPLICATION="$PWD/crates/uu-identity/src/netease.json" \
  cargo build --locked --release --target-dir target/official -p uu-client
UU_TRANSPORT_APPLICATION="$PWD/crates/uu-identity/src/netease.json" \
  cargo build --locked --release --target-dir target/official -p uu-host

# 离线测试构建（源码默认 loopback；也可显式指定 loopback.json）
unset UU_TRANSPORT_APPLICATION
cargo build --locked --release --target-dir target/loopback -p uu-client -p uu-host
target/loopback/release/uu-client check-config --config examples/direct-client.toml
target/loopback/release/uu-host check-config --config examples/direct-host.toml
```

`check-config` 只检查本地配置，不登录、不申请房间、不监听端口。回环示例仅适用于源码默认构建，正式包不接受 `identity.direct.api_base`。真实联调须按[测试指南](docs/testing.md#真实-uu)确认范围并由用户参与。测试夹具不是运行依赖。

## 验证范围

在同一台 Apple Silicon Mac 和 OrbStack Linux ARM64 容器之间，已用专用账号验证无配置扫码登录、设备上线和冷启动。simple-tunnel 四进程分别通过 UU 直连和房间下发的 TURN 中继完成了 HTTP 转发。中继测试仅在临时容器内限制直连。详见[真实联调](docs/acceptance.md#真实-uu-联调)与[离线契约](docs/acceptance.md#正式应用参数离线验证)。未验证跨运营商网络，也未验证其他客户端能否使用本项目的映射协议。

## 文档

- [配置、命令、状态和故障处理](docs/configuration.md)
- [运行架构与依赖选择](docs/architecture.md) · [映射传输契约](docs/transport-contract.md)
- [身份与账号](crates/uu-identity/README.md) · [房间与信令](crates/uu-signaling/README.md)
- [测试指南](docs/testing.md) · [验收记录](docs/acceptance.md)

## 许可证与接入边界

UU Transport 使用 [GPL-3.0-or-later](LICENSE)。本项目不是网易官方客户端或 SDK，与网易公司没有关联或授权。代码许可证不授予使用第三方网络服务的权限。详见[接入边界](docs/architecture.md#接入边界)。
