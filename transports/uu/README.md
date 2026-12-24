# UU Transport

借助网易 UU 远程的设备连接，从 Mac 访问 Linux 可达的 TCP 服务。包含两个独立程序：

- `uu-host`：无头 Linux 端口映射被控端。不需要桌面、音视频设备、Node.js 或额外的映射配置。
- `uu-client`：Mac 主控端。登录后连接选定的设备，在本机回环端口提供一个固定目标的 TCP 入口。可在终端单独使用，也可由其他应用内置并管理，[simple-tunnel](https://github.com/coachpo/simple-tunnel) 的 Mac 应用就是这样使用它。

官方 Mac 客户端的端口映射面板与 `uu-client` 使用同一套线上协议，可以任选其一连接同一个 `uu-host`，Linux 端没有区别。一台主机一次只接待一个主控端。

## 使用

1. 从本仓库的 [Releases](https://github.com/coachpo/uu-transport/releases/latest) 下载对应架构的 Linux GNU 压缩包，按 `SHA256SUMS` 核对后解压。`uname -m` 为 `x86_64` 选 amd64，`aarch64` 选 arm64。
2. 在 Linux 终端运行 `./uu-host`，首次使用手机 UU 远程扫码并确认，保持进程运行。如需交给进程管理器，先用 `./uu-host login`，再由同一系统用户运行 `./uu-host run`。
3. 在 Mac 上选择一种主控端。下面都以 Mac 的 `127.0.0.1:18080` 访问 Linux 的 `127.0.0.1:8080` 为例。若目标是另一台机器，填写 **Linux 侧**可达的 IP 或主机名。

**官方客户端**：打开「我的设备 → 目标设备 → 更多 → 端口映射」，本地端口填 `18080`，目标地址填 `127.0.0.1`，目标端口填 `8080`，启用规则并保持映射面板打开。默认设备名为 `uu-host-` 加安装标识前八位，可能显示为 PC 设备。设备卡片使用[固定提示图](crates/uu-identity/assets/port-mapping.png)「该设备仅支持端口映射」，不会采集屏幕。

**uu-client**：不需要安装或启动官方客户端。首次扫码登录后，授权保存在本机，断线会自动重连。

```sh
./uu-client login      # 用手机 UU 远程扫码并确认
./uu-client devices    # 查看设备 ID 和在线状态
./uu-client run --device <设备 ID> --target 127.0.0.1:8080 --listen 127.0.0.1:18080
```

**访问范围**：获准发起端口映射的主控端可以连接 Linux 可达的任意 TCP 目标，包括仅在 Linux 本机监听的服务和局域网服务。没有服务白名单或额外的映射口令。Ubuntu 或 Debian 等系统可用普通用户运行。请确认这符合使用场景。程序不提供远程桌面、文件管理、终端或 UDP 转发。

本项目不是网易官方产品。官方客户端行为和服务端接口可能变化。参见[网易端口映射教程](https://uuyc.163.com/help/20260423/40220_1297526.html)和[验收记录](docs/acceptance.md)。

## 构建和发布

使用 Rust 1.100.1、系统 C 编译器和链接器。Linux 打包还需要 Bash、Python 3、`readelf`、`tar` 和 `gzip`。源码默认绑定[仅回环的测试应用](crates/uu-identity/src/loopback.json)，**不能连接 UU 服务**。测试、正式构建使用独立输出目录。

```sh
# 在 Linux 原生目标构建发行压缩包；按系统架构选择目标
target=aarch64-unknown-linux-gnu  # 或 x86_64-unknown-linux-gnu
cargo fetch --locked --target "$target"
bash scripts/package.sh "$target"
```

[打包脚本](scripts/package.sh) 显式指定 `UU_TRANSPORT_APPLICATION="$PWD/crates/uu-identity/src/netease.json"`，检查架构、依赖、内置应用描述和设备卡片。压缩包位于 `dist/`，不提交到 Git。

```sh
# 在 Mac 上构建 uu-client，可同时列出两种架构
cargo fetch --locked
bash scripts/package-macos.sh dist/uu-client arm64 x86_64
```

[Mac 构建脚本](scripts/package-macos.sh) 需要 Command Line Tools 和 Python 3，两种架构都构建时先执行 `rustup target add aarch64-apple-darwin x86_64-apple-darwin`。产物支持 macOS 14 及以上版本，只链接系统库，使用本机临时签名，不含账号数据和构建者的目录。`--loopback` 生成只能连接本机合成服务的测试版本，`uu-client version --json` 的 `application` 字段区分两者。Release 不提供 Mac 二进制。

[CI](.github/workflows/ci.yml) 检查主分支和 PR，其中 `uu-client` 要与当前源码和 v0.1.0 标签各自构建的 `uu-host` 互通。推送与工作区版本一致的 `vX.Y.Z` 稳定标签时，[Release 工作流](.github/workflows/release.yml) 复用 CI，再分别在 Linux amd64 和 arm64 上构建、解压并运行自检。两个包都通过后，发布任务将压缩包和 `SHA256SUMS` 上传到同一 GitHub Release，再下载复核。仅发布任务需要仓库写权限。

## 文档

- [Linux 快速安装](docs/install.md) · [两个程序的命令、状态和可选配置](docs/configuration.md)
- [运行架构](docs/architecture.md) · [传输协议](docs/transport-contract.md)
- [离线测试和实机联调](docs/testing.md) · [验收记录](docs/acceptance.md)
- [GPL-3.0-or-later](LICENSE)
