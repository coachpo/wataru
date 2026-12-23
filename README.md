# UU Transport

UU Transport 是用 Rust 编写的双端 TCP 映射工具，支持 P2P 直连和 TURN 中继。macOS 上的应用通过本地端口访问 Linux 主机上的命名服务。两端都可以无头运行，不依赖图形界面、音视频设备或 Node.js。

```text
macOS                                        Linux
应用 → 127.0.0.1:18080 → uu-client ⇄ uu-host → 127.0.0.1:8080
                           服务名 web
```

客户端用服务名选择目标，实际拨号地址由主机配置。两端通过有序 DataChannel 复用多条 TCP 连接，每条连接独立流控。暂时断线后，程序重新配对并恢复监听。中断的 TCP 连接需要由应用重新建立，已发送的字节不会重放。

两端可选择 Direct（内置账号登录）或 Provider（本地 Unix 身份提供者）。Direct 通过 HTTPS 登记设备和扫码登录，通过 WSS 完成房间协商。只有显式扫码登录需要终端，Linux 可使用带 PTY 的 SSH 会话。

**此版本的源码默认构建和本地交付包均为[回环测试应用](crates/uu-identity/src/loopback.json)，不能直接登录网易。** [无头登录及跨系统转发](docs/acceptance.md)使用独立的 HTTPS、WSS 和 TURN 测试服务。固定源构建需要单独指定获准的应用身份和服务契约。

## 支持平台

| 角色 | 平台 | 发行包内路径 |
| --- | --- | --- |
| 客户端 | macOS 通用版，最低版本标记 14.0（Apple Silicon / Intel） | `macos/uu-client` |
| 主机 | Linux ARM64 / x86-64，GNU 目标 | `linux-arm64/uu-host`、`linux-amd64/uu-host` |

本地打包目录 `dist/` 不随源码分发。可在该目录执行 `shasum -a 256 -c SHA256SUMS` 校验文件。macOS 临时签名、Linux glibc 符号版本和实际测试平台见[验收记录](docs/acceptance.md#交付与清理)。

## 快速开始

- 使用回环测试包时，先按[构建和检查](#构建和检查)验证本地配置，再按[测试指南](docs/testing.md#账号与信令联调)启动隔离服务。示例中的测试地址不对应常驻服务。
- 使用内置固定 HTTPS 服务的构建时，分别执行 `uu-host login` 和 `uu-client login`，在终端扫码并确认。`status` 查询本角色的授权，`uu-client devices` 列出可用设备。登录不需要 TOML 或额外密钥文件，参见[固定源登录](docs/configuration.md#固定源登录)。
- 使用 Provider 时，参照[主机示例](examples/host.toml)和[客户端示例](examples/client.toml)配置提供者，并为账号命令指定 `--config`。

两种模式都需要显式配置服务与映射。先在 Linux 启动 `uu-host run --config host.toml`，再在 macOS 启动 `uu-client run --config client.toml`。另开终端执行 `uu-client status --config client.toml` 查看会话和监听地址。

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

在工作区根使用支持 Rust 2024 的工具链、系统 C 编译器和链接器。在对应平台构建并检查配置：

```sh
# macOS
cargo build --locked --release -p uu-client
target/release/uu-client check-config --config examples/direct-client.toml

# Linux
cargo build --locked --release -p uu-host
target/release/uu-host check-config --config examples/direct-host.toml
```

`check-config` 只检查本地配置，不登录、不申请房间、不监听端口。[测试指南](docs/testing.md)介绍如何在隔离环境中复验。测试夹具不是运行依赖。

## 文档

- [配置、命令、状态和故障处理](docs/configuration.md)
- [运行架构与依赖选择](docs/architecture.md) · [映射传输契约](docs/transport-contract.md)
- [身份与账号](crates/uu-identity/README.md) · [房间与信令](crates/uu-signaling/README.md)
- [测试指南](docs/testing.md) · [验收记录](docs/acceptance.md)

## 许可证与接入边界

UU Transport 使用 [GPL-3.0-or-later](LICENSE)。本项目不是网易官方客户端或 SDK，与网易公司没有关联或授权。代码许可证不授予使用第三方网络服务的权限。详见[接入边界](docs/architecture.md#接入边界)。
