# TwinFerry 的 UU 传输组件

借助网易 UU 远程的设备连接，从 Mac 访问 Linux 可达的 TCP 服务。包含两个独立程序：

- `uu-host`：无头 Linux 端口映射被控端。不需要桌面、音视频设备、Node.js 或额外的映射配置。
- `uu-client`：Mac 主控端。登录后连接选定的设备，在本机回环端口提供一个固定目标的 TCP 入口。可在终端单独使用，也可由 [TwinFerry](../../README.md) 内置并管理。

官方 Mac 客户端的端口映射面板与 `uu-client` 使用同一套线上协议，可以任选其一连接同一个 `uu-host`，Linux 端没有区别。一台主机一次只接待一个主控端。

## 使用

1. 在 Linux 使用 TwinFerry 统一包的 `bin/uu-host`，或按下文构建[独立包](docs/install.md)。已有的 v0.1.0 主机可以继续使用。
2. 进入二进制所在目录，在 Linux 终端运行 `./uu-host`，首次使用手机 UU 远程扫码并确认，保持进程运行。如需交给进程管理器，先用 `./uu-host login`，再由同一系统用户运行 `./uu-host run`。
3. 在 Mac 上选择一种主控端。下面都以 Mac 的 `127.0.0.1:18080` 访问 Linux 的 `127.0.0.1:8080` 为例。若目标是另一台机器，填写 **Linux 侧**可达的 IP 或主机名。

**官方客户端**：打开「我的设备 → 目标设备 → 更多 → 端口映射」，本地端口填 `18080`，目标地址填 `127.0.0.1`，目标端口填 `8080`，启用规则并保持映射面板打开。默认设备名为 `uu-host-` 加安装标识前八位，可能显示为 PC 设备。设备卡片使用[固定提示图](crates/uu-identity/assets/port-mapping.png)「该设备仅支持端口映射」，不会采集屏幕。

**uu-client**：不需要安装或启动官方客户端。首次扫码登录后，授权保存在本机，断线会自动重连。

```sh
./uu-client login      # 用手机 UU 远程扫码并确认
./uu-client devices    # 查看设备 ID 和在线状态
./uu-client run --device <设备 ID> --target 127.0.0.1:8080 --listen 127.0.0.1:18080
```

**访问范围**：获准发起端口映射的主控端可以连接 Linux 可达的任意 TCP 目标，包括仅在 Linux 本机监听的服务和局域网服务。没有服务白名单或额外的映射口令。内层 `server.js --allow-target` 只限制经该服务的请求，不能限制其他 UU 映射。Ubuntu 或 Debian 等系统可用普通用户运行。UU 自身不提供远程桌面、文件管理、终端或 UDP 转发。

本项目不是网易官方产品。官方客户端行为和服务端接口可能变化。参见[网易端口映射教程](https://uuyc.163.com/help/20260423/40220_1297526.html)和[原 UU 项目历史验收记录](docs/acceptance.md)。

## 从 TwinFerry 仓库根构建独立组件

使用 Rust 1.100.1、系统 C 编译器和链接器。Linux 打包还需要 Bash、Python 3、`readelf`、`tar` 和 `gzip`。源码默认绑定[仅回环的测试应用](crates/uu-identity/src/loopback.json)，**不能连接 UU 服务**。测试、正式构建使用独立输出目录。

```sh
# 在当前 GNU Linux 原生架构构建独立压缩包
target=$(rustc -vV | sed -n 's/^host: //p')
cargo fetch --locked --manifest-path transports/uu/Cargo.toml --target "$target"
bash transports/uu/scripts/package.sh "$target"
```

[打包脚本](scripts/package.sh) 在 Rust 工作区内显式指定 `UU_TRANSPORT_APPLICATION="$PWD/crates/uu-identity/src/netease.json"`，检查架构、依赖、内置应用描述和设备卡片。压缩包位于 `transports/uu/dist/`，不提交到 Git。这是独立 UU 主机包，不是 TwinFerry 统一出口包。

```sh
# 在 Mac 上构建本机架构的 uu-client
target=$(rustc -vV | sed -n 's/^host: //p')
cargo fetch --locked --manifest-path transports/uu/Cargo.toml --target "$target"
bash transports/uu/scripts/package-macos.sh transports/uu/dist/uu-client
```

[Mac 构建脚本](scripts/package-macos.sh) 需要 Command Line Tools 和 Python 3。脚本检查最低版本为 macOS 14、只链接系统库、应用描述正确、没有构建者主目录，并使用本机临时签名。`--loopback` 生成只能连接本机合成服务的测试版本，`uu-client version --json` 的 `application` 字段区分两者。Apple 芯片本机只构建和验证原生 arm64，Intel 构件由相应的原生 CI 运行器负责，不使用翻译层。

[组件检查](../../bin/test-uu) 使用独立 Rust 工作区。[离线互通检查](../../bin/test-integration) 将当前 `uu-client` 分别与当前源码和 `legacy/uu-transport/v0.1.0` 标签独立构建的 `uu-host` 联调。源码默认回环应用与正式包不可混用。

## 文档

- [Linux 快速安装](docs/install.md) · [两个程序的命令、状态和可选配置](docs/configuration.md)
- [运行架构](docs/architecture.md) · [传输协议](docs/transport-contract.md)
- [离线测试和实机联调](docs/testing.md) · [TwinFerry 验收](../../docs/acceptance/uu.md) · [归档验收](docs/acceptance.md)
- [GPL-3.0-or-later](LICENSE)
