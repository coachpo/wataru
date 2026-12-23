# UU Transport

UU Transport 是用 Rust 编写的双端 TCP 映射工具，支持 P2P 直连和 TURN 中继。macOS 上的应用通过本地端口访问 Linux 主机上的命名服务。两端都可以无头运行，不依赖图形界面、音视频设备或 Node.js。

```text
macOS                                        Linux
应用 → 127.0.0.1:18080 → uu-client ⇄ uu-host → 127.0.0.1:8080
                           服务名 web
```

客户端用服务名选择目标，实际拨号地址由主机配置。两端通过有序 DataChannel 复用多条 TCP 连接，每条连接独立流控。暂时断线后，程序重新配对并恢复监听。中断的 TCP 连接需要由应用重新建立，已发送的字节不会重放。

两端都需要可信的本地 Unix 身份提供者（Provider）和配对服务。仓库提供[接口定义](crates/uu-identity/README.md)和隔离测试夹具，不包含真实网易账号登录服务。实际设备登记、上线和中继尚未验证。

## 支持平台

| 角色 | 平台 | 发行包内路径 |
| --- | --- | --- |
| 客户端 | macOS 通用版，最低版本标记 14.0（Apple Silicon / Intel） | `macos/uu-client` |
| 主机 | Linux ARM64 / x86-64，GNU 目标 | `linux-arm64/uu-host`、`linux-amd64/uu-host` |

本地打包目录 `dist/` 不随源码分发。可在该目录执行 `shasum -a 256 -c SHA256SUMS` 校验文件。macOS 临时签名、Linux glibc 符号版本和实际测试平台见[验收记录](docs/acceptance.md#交付与清理)。

## 快速开始

配置好两端的 Provider 后，参考[主机配置](examples/host.toml)和[客户端配置](examples/client.toml)分别创建 `host.toml`、`client.toml`。填写各自的 Unix socket 和身份名，在客户端选择已授权的主机设备 ID。图中的直接映射使用服务名 `web`、客户端监听地址 `127.0.0.1:18080` 和主机目标 `127.0.0.1:8080`。

```sh
# Linux
uu-host check-config --config host.toml
uu-host login --config host.toml
uu-host run --config host.toml

# macOS
uu-client check-config --config client.toml
uu-client login --config client.toml
uu-client devices --config client.toml
uu-client run --config client.toml
```

`run` 在前台运行。另开终端执行 `uu-client status --config client.toml`，查看会话、监听地址和实际选路。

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
target/release/uu-client check-config --config examples/client.toml

# Linux
cargo build --locked --release -p uu-host
target/release/uu-host check-config --config examples/host.toml
```

`check-config` 只检查本地配置，不登录、不申请房间、不监听端口。[测试指南](docs/testing.md)介绍如何在隔离环境中复验。测试夹具不是运行依赖。

## 文档

- [配置、命令、状态和故障处理](docs/configuration.md)
- [运行架构与依赖选择](docs/architecture.md) · [映射传输契约](docs/transport-contract.md)
- [身份提供者接口](crates/uu-identity/README.md) · [房间与信令](crates/uu-signaling/README.md)
- [测试指南](docs/testing.md) · [验收记录](docs/acceptance.md)

## 许可证与接入边界

UU Transport 使用 [GPL-3.0-or-later](LICENSE)。本项目不是网易官方客户端或 SDK，与网易公司没有关联或授权。代码许可证不授予使用第三方网络服务的权限。详见[接入边界](docs/architecture.md#接入边界)。
