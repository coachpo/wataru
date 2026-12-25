# 持续集成与发布准备

[TwinFerry CI](../.github/workflows/release.yml) 在拉取请求、推送到 `main` 或手动触发时，调用同一提交中的[可复用工作流](https://docs.github.com/en/actions/how-tos/reuse-automations/reuse-workflows)。历史输入只需 TwinFerry 的完整克隆，无需另取标签。各工作流只请求 `contents: read`，不继承签名、账号或发布密钥。构建过程中不产生新 Git 标签或 Release。

| 工作流 | 可核对的结果 |
| --- | --- |
| [core](../.github/workflows/core.yml) | Rust 1.100.1 上的 `bin/test-core`、`bin/test-policy`、`bin/test-dns`：格式、Clippy、内核与 Linux 管理命令的测试、规则更新、DNS、本地分流、规则订阅和用户态协议栈。另用[独立协议实现](../tests/integration/wire.py)双向核对旧 TCP 协议和新版协议的线上字节，包括遇到只支持 TCP 的出口时不降级 |
| [uu](../.github/workflows/uu.yml) | Rust 1.100.1、格式、Clippy、工作区测试、可执行文件依赖；非特权 Chromium 作为主控验证直连及 TURN UDP/TCP/TLS，作为应答端验证主动 DTLS、开流与指纹拒绝；两种 Mac 分别原生构建客户端并检查无登录状态 |
| [integration](../.github/workflows/integration.yml) | 当前入口、出口分别与历史提交中的原版 5.0.0 互通：四种入口并发收发、出口拒绝、旧出口的能力拒绝和双栈 DNS。当前 UU 客户端分别与独立构建的新旧主机互通，运行真实四进程、断线恢复、UDP、QUIC 和 Linux TUN 实验，以及 UU 与官方 cloudflared 并行的双线路检查。账号、信令、TURN 和 WebSocket 边缘均为本地测试服务 |
| [networking](../.github/workflows/networking.yml) | 专用容器内的弱网、双栈、Linux TUN 及 QUIC 行为，本机扩展桥的认证、按应用选路与 DNS，启用分流后的转发性能、规则库加载与查询、双栈路由投影；真实 cloudflared 客户端连接回环 WSS 模型，不使用 Cloudflare 账号或线上 Access 服务 |
| [linux](../.github/workflows/linux.yml) | GNU amd64、arm64 原生构建，检查内置组件、独立 uu-host 包和身份工具，在不含 Rust 工具链和 UU 凭据的容器中验证完整软件包。另在专用容器中仅给包内 TUN helper 授予网络管理能力，检查普通用户启动、双栈收发、MTU 协商及会话释放 |
| [macos](../.github/workflows/macos.yml) | 在 [macOS 26 的 Apple 芯片和 Intel 运行器](https://docs.github.com/en/actions/reference/runners/github-hosted-runners)上用合成描述文件检查团队、证书、有效期和扩展能力匹配；在 macOS 上对内核工作区运行 Clippy 和测试，从普通包提取内核做模拟网卡集成；运行 Swift 测试、编译并嵌入系统扩展，分别构建和验证普通版及 Loopback 版应用与磁盘映像 |

## 复现和环境

- 内核、网络、UU 主机与集成测试使用 Linux arm64，编译用的镜像都来自同一个 Rust 1.100.1 Bookworm 阶段；macOS 作业安装相同版本的工具链。Rust 依赖按锁文件、cloudflared 按[清单](../packaging/runtime/lock.json)预先取得，正式构建和检查不再联网获取。
- 各包只在对应的[原生运行器](https://docs.github.com/en/actions/reference/runners/github-hosted-runners)构建和运行。Linux arm64、amd64 分别使用 `ubuntu-24.04-arm`、`ubuntu-24.04`；Mac arm64、x64 分别使用 `macos-26`、`macos-26-intel`。本地在 Apple 芯片上只验证 arm64，Intel 留给对应 CI，不使用转译或交叉编译。Mac 验包同时检查内置程序都没有放宽强化运行时。
- 命令入口及本机测试边界见[贡献指南](../CONTRIBUTING.md)。Linux CI 用[多阶段镜像](../.github/scripts/ci.Dockerfile)准备依赖；正式检查使用[独立状态目录](../.github/scripts/isolated.env)、只读源码挂载或源码副本，以及 `docker run --rm --init --network none`，构建产物写入容器内的 `/build`。网络相关作业只在各自容器内开启 `NET_ADMIN`、`/dev/net/tun` 和双栈转发；不要在宿主或共享命名空间复现。
- 集成和网络作业先在断网的构建容器里编译一次内核与测试对端，再用 `--binaries` 交给各项检查。[bin/test-network](../bin/test-network) 的目录须有 `twinferry-core` 和 `twinferry-lab`；[bin/test-integration](../bin/test-integration) 另需 `uu-client`、`relay-fixture`、`current/uu-host` 和 `released/uu-host`。省略该选项时两个脚本自行构建。
- 集成作业需要完整历史。`bin/test-integration` 的 `--archive-legacy-host` 核对 UU v0.1.0 原提交 `f0147e55583e8eca0d2e586cca447f2c0a88c9b1` 是 HEAD 的祖先，并输出它的源码归档。工作流将归档展开至 `.legacy/`，两个版本在不同目录独立构建。浅克隆或缺少对象时应补齐本仓历史，不能以当前源码替代。见[无标签克隆对照](history-e2e.md#无标签克隆和原版主机)。
- [双线路检查](../transports/uu/tests/dual.py)分别将当前主机的 UU 直连、旧主机的 TURN/TLS 与官方 `cloudflared access tcp` 放在同一监管进程下。两条线路使用相同出口身份，按实际目标连接核对故障切换、手动锁定和不重放；IP 会话经真实 Linux TUN 核对双栈回包。账号、信令、TURN、WSS 边缘和系统 `packetFlow` 为隔离夹具，不代表线上账号或 Apple 接管验收。
- macOS 作业在独立 Mac 运行器上使用公开测试材料。普通版包含 UU 的服务描述，Loopback 版包含回环描述；[两种验包](../tests/packaging/macos.sh)都使用临时用户目录、合成 Access 助手及回环出口，并另以独立 Swift 可执行文件验证同代本机桥。CI 不启用系统扩展、改动系统网络偏好、进行真实登录或连接线上出口。临时签名不验证 Developer ID 分发能力，也不验证 Mac 系统真实接管路径。

## 产物与正式交付

手动运行增加三项长测：`bin/test-network soak 1800` 对两种 TCP 路径模型各施加 30 分钟负载，`soak-udp 1800` 和 `packet 1800` 分别采样双栈 UDP 及真实 IP 会话。各架构的软件包和摘要保留一天。所有作业通过后，`checksums` 再下载当次六个测试构件（两个 GNU Linux 包、两个 `TwinFerry-local` 镜像和两个 `TwinFerry-Loopback` 镜像），逐一比对原始摘要并生成 `SHA256SUMS`。将六个文件与清单放在同一目录，用 `sha256sum --strict --check SHA256SUMS` 或 `shasum -a 256 -c SHA256SUMS` 检查。

`TwinFerry-local` 和 `TwinFerry-Loopback` 都是临时签名测试镜像，不能改名后分发。正式交付需按[构建说明](../apps/macos/CONTRIBUTING.md)为两种架构单独准备签名和公证后的 DMG，验证安装、系统扩展及真实路径。与同版的两个 Linux 包一起重新计算正式摘要，不能沿用测试清单。正式签名、公证、远程写入及发布都需要单独授权。
