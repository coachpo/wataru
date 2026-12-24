# uu-host · Linux TCP 端口映射

## 下载和校验

在 [GitHub Releases](https://github.com/coachpo/uu-transport/releases/latest) 下载 `SHA256SUMS` 和对应的 Linux 压缩包，放在同一个空目录里。`uname -m` 为 `x86_64` 选 amd64，为 `aarch64` 选 arm64。

例如，下载 amd64 包后在 Linux 上执行：

```sh
sha256sum --check --ignore-missing SHA256SUMS
```

清单包含两种架构。确认所下载的包显示 `OK` 后再解压，在 UTF-8 终端运行（arm64 将命令中的 `amd64` 换为 `arm64`）：

```sh
tar -xzf uu-host-*-linux-amd64.tar.gz
./uu-host
```

初次运行用手机 UU 远程扫码并确认，保持进程运行即可。已有有效授权时直接上线。无需桌面、显示器、额外配置或 root 权限。被控端会上传一张「该设备仅支持端口映射」的固定设备卡片，不采集屏幕。

Mac 上可以用官方 UU 远程的端口映射面板，也可以用本仓库的 `uu-client` 或内置它的应用连接，两种方式都不需要改动这台 Linux。以官方客户端为例：在「我的设备」中找到本机，打开「更多 → 端口映射」。如要访问这台 Linux 上的 HTTP 服务，填写本地端口 `18080`、目标地址 `127.0.0.1`、目标端口 `8080`。启用后在 Mac 访问 `http://127.0.0.1:18080`。请保持端口映射面板打开。同一台主机一次只接待一个主控端。

**完整映射模式**：获准发起端口映射的控制端可以选择 Linux 可以访问的任意 TCP 地址和端口，包括本机服务和局域网。域名由 Linux 解析。只在信任此访问范围的账户和网络中运行。不提供远程桌面、文件、终端、UDP 转发。

## 长期运行

- 在交互终端执行 `./uu-host login` 可单独登录或重新授权。通过 SSH 执行远程单命令时使用 `ssh -t`。
- 用同一用户执行 `./uu-host run`，或由进程管理器以前台进程方式运行。该命令不主动扫码，未授权时等待登录。
- `./uu-host status` 查看本地状态。看到 `signaling=online` 和 `session=waiting_peer` 后可以从 Mac 发起连接。
- 授权保存在 `$XDG_STATE_HOME/uu-transport/`，默认 `~/.local/state/uu-transport/`。不要分发此目录。升级时停止旧进程、替换程序、保留状态目录并重新运行。

仅适用 Linux GNU 目标。项目非网易官方客户端。面板和协议兼容性依赖具体客户端版本，需以实际联调结果为准。
