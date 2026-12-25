# TwinFerry 的 UU 传输组件

借助网易 UU 远程的设备连接，从 Mac 访问被控设备可达的 TCP 服务。包含两个独立程序：

- `uu-host`：无头 Linux 端口映射被控端。不需要桌面、音视频设备、Node.js 或额外的映射配置。
- `uu-client`：Mac 主控端。登录后连接选定的设备，在本机回环端口提供一个固定目标的 TCP 入口。可在终端单独使用，也可由 [TwinFerry](../../README.md) 内置并管理。

官方 Mac 客户端的端口映射面板与 `uu-client` 使用同一套线上协议，可以任选其一连接同一个 `uu-host`，Linux 端没有区别。一台主机一次只接待一个主控端。

被控端也可以是运行官方 UU Remote 的 Mac。此时无需安装 Linux 组件，直接选择该设备和它能够访问的目标。具体兼容范围见[官方 macOS 被控端实测](docs/official-macos.md)，不包含远程桌面等其他工具。

## 使用

1. 在 Linux 使用 TwinFerry 统一包的 `bin/uu-host`，或按[单元构建说明](CONTRIBUTING.md)构建[独立包](docs/install.md)。已有的 v0.1.0 主机可以继续使用。
2. 进入二进制所在目录，在 Linux 终端运行 `./uu-host`，首次使用手机 UU 远程扫码并确认，保持进程运行。如需交给进程管理器，先用 `./uu-host login`，再由同一系统用户运行 `./uu-host run`。
3. 在 Mac 上选择一种主控端。下面都以 Mac 的 `127.0.0.1:18080` 访问 Linux 的 `127.0.0.1:8080` 为例。若目标是另一台机器，填写 **Linux 侧**可达的 IP 或主机名。

**官方客户端**：打开「我的设备 → 目标设备 → 更多 → 端口映射」，本地端口填 `18080`，目标地址填 `127.0.0.1`，目标端口填 `8080`，启用规则并保持映射面板打开。默认设备名为 `uu-host-` 加安装标识前八位，可能显示为 PC 设备。设备卡片使用[固定提示图](crates/uu-identity/assets/port-mapping.png)「该设备仅支持端口映射」，不会采集屏幕。

**uu-client**：不需要安装或启动官方客户端。首次扫码登录后，授权保存在本机，断线会自动重连。执行第三条命令前，将 `DEVICE_ID` 设为 `devices` 返回的设备 ID。

```sh
./uu-client login      # 用手机 UU 远程扫码并确认
./uu-client devices    # 查看设备 ID 和在线状态
./uu-client run --device "$DEVICE_ID" --target 127.0.0.1:8080 --listen 127.0.0.1:18080
```

**访问范围**：获准发起端口映射的主控端可以连接 Linux 可达的任意 TCP 目标，包括仅在 Linux 本机监听的服务和局域网服务。没有服务白名单或额外的映射口令。内层 `server.js --allow-target` 只限制经该服务的请求，不能限制其他 UU 映射。Ubuntu 或 Debian 等系统可用普通用户运行。UU 自身不提供远程桌面、文件管理、终端或 UDP 转发。

本项目不是网易官方产品。官方客户端行为和服务端接口可能变化。参见[网易端口映射教程](https://uuyc.163.com/help/20260423/40220_1297526.html)和[原 UU 项目历史验收记录](docs/legacy-e2e.md)。

## 兼容与维护

单独部署的主机与新组件都可能报告 0.1.0。映射按逐流协商选择上行流控，不按版本号猜测。旧主机写入慢目标时仍可能提前结束上传，见[压力测试](docs/legacy-upload-e2e.md)。

- [运行架构和专题](ARCHITECTURE.md) · [单元构建与贡献](CONTRIBUTING.md) · [组件检查](docs/testing.md)
- [Linux 独立安装](docs/install.md) · [命令、状态和可选配置](docs/configuration.md)
- [独立互通](docs/transport-e2e.md) · [与内核及 Cloudflare 组合](../../docs/uu-e2e.md) · [旧版证据](docs/legacy-e2e.md)
- [GPL-3.0-or-later](LICENSE)
