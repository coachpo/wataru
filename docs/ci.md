# 持续集成与发布

## 下载和手动构建

普通安装优先从 [最新正式版](https://github.com/coachpo/wataru/releases/latest) 下载安装包和同名 `.sha256`。按 [Linux](linux.md#解压与安装) 或 [macOS](../apps/macos/docs/operations.md#安装和首次配置) 说明验包、安装。

测试构建无需等 Release。登录 GitHub，进入 [Wataru CI](https://github.com/coachpo/wataru/actions/workflows/release.yml)，按分支和提交选择成功的 Run，在 Summary 点下载链接或在 **Artifacts** 选择平台。先解压外层 ZIP，再校验包本身。每个包通过对应检查后单独归档 30 天，归档名含版本、平台、架构、提交和 Run ID。PR 使用实际受验的合并提交；主分支安装请选 [main 成功构建](https://github.com/coachpo/wataru/actions/workflows/release.yml?query=branch%3Amain+is%3Asuccess)。

| 归档标记 | 内容 |
|---|---|
| `linux-amd64`、`linux-arm64` | 各自的 GNU Linux 出口包和校验文件 |
| `macos-arm64-local` | 含正式 UU 服务描述的临时签名 DMG 和校验文件 |
| `macos-arm64-Loopback` | 回环 UU 测试 DMG 和校验文件，不能登录真实 UU |
| `checksums` | 全部作业通过后重新下载并核对以上四个包生成的 `SHA256SUMS` |

将同一 Run 的四个包和清单放在同一目录，用 `sha256sum --strict --check SHA256SUMS` 或 `shasum -a 256 -c SHA256SUMS` 检查。单包只需检查同名 `.sha256`。CI 的两种 Mac 镜像都不是分发件。

手动构建：在 Wataru CI 选择 **Run workflow**、目标分支、**Run workflow**，或用 `gh workflow run release.yml -R coachpo/wataru --ref main`。手动运行增加三项长测：`bin/test-network soak 1800` 对两种 TCP 路径模型各施加 30 分钟负载，`soak-udp 1800` 和 `packet 1800` 分别采样双栈 UDP 及真实 IP 会话。

## 构建和验收

[Wataru CI](../.github/workflows/release.yml) 在拉取请求、推送到 `main` 或手动触发时，调用同一提交中的[可复用工作流](https://docs.github.com/en/actions/how-tos/reuse-automations/reuse-workflows)。各工作流只请求 `contents: read`，不继承签名、账号或发布密钥。构建过程中不产生新 Git 标签或 Release。

| 工作流 | 可核对的结果 |
| --- | --- |
| [core](../.github/workflows/core.yml) | Rust 1.100.1 上的 `bin/test-core`、`bin/test-policy`、`bin/test-dns`：格式、Clippy、内核、宿主与 Linux 管理命令的测试、规则更新、DNS、本地分流、规则订阅和用户态协议栈。另用[独立协议实现](../tests/integration/wire.py)双向核对 TCP 与数据报协议的线上字节，包括没有协商出所需协议时不发送凭据。`sdk` 作业运行 [bin/test-sdk](../bin/test-sdk)，只复制 `core/`，在空目录里构建、测试，再由外部工程收发 |
| [uu](../.github/workflows/uu.yml) | Rust 1.100.1、格式、Clippy、工作区测试、可执行文件依赖；非特权 Chromium 作为主控验证直连及 TURN UDP/TCP/TLS，作为应答端验证主动 DTLS、开流与指纹拒绝；在 Apple 芯片 Mac 上原生构建客户端并检查无登录状态 |
| [integration](../.github/workflows/integration.yml) | [四类入口并发收发](../tests/lab/src/transport.rs)和经出口的双栈 DNS；UU 主控与主机运行真实四进程、断线恢复、UDP、QUIC 和 Linux TUN 实验，以及 UU 与官方 cloudflared 并行的双线路检查。账号、信令、TURN 和 WebSocket 边缘均为本地测试服务 |
| [networking](../.github/workflows/networking.yml) | 专用容器内的弱网、双栈、Linux TUN 及 QUIC 行为，本机扩展桥的认证、按应用选路与 DNS，启用分流后的转发性能、规则库加载与查询、双栈路由投影；真实 cloudflared 客户端连接回环 WSS 模型，不使用 Cloudflare 账号或线上 Access 服务 |
| [linux](../.github/workflows/linux.yml) | GNU amd64、arm64 原生构建，检查内置组件、[许可证声明](runtime.md#第三方许可证声明)的拒绝分支和独立 uu-host 包，在不含 Rust 工具链和 UU 凭据的容器中验证完整软件包。另在专用容器中仅给包内 TUN helper 授予网络管理能力，检查普通用户启动、双栈收发、MTU 协商及会话释放 |
| [macos](../.github/workflows/macos.yml) | 用合成描述文件检查团队、证书、有效期和扩展能力匹配；检查许可证声明的拒绝分支；对内核与宿主两个工作区运行 Clippy 和测试，从普通包提取内核做模拟网卡集成；运行 Swift 测试、编译并嵌入系统扩展，分别构建和验证普通版及 Loopback 版应用与磁盘映像 |

## 复现和环境

- 内核、网络、UU 主机与集成测试使用 Linux arm64，编译用的镜像都来自同一个 Rust 1.100.1 Bookworm 阶段；macOS 作业安装相同版本的工具链。Rust 依赖按锁文件、cloudflared 按[清单](../packaging/runtime/lock.json)预先取得，正式构建和检查不再联网获取。
- 各包只在对应的[原生运行器](https://docs.github.com/en/actions/reference/runners/github-hosted-runners)构建和运行，不使用转译或交叉编译。Linux arm64、amd64 分别使用 `ubuntu-24.04-arm`、`ubuntu-24.04`；macOS 仅支持 arm64，使用 `macos-26`。Mac 验包同时检查内置程序都没有放宽强化运行时。
- 命令入口及本机测试边界见[贡献指南](../CONTRIBUTING.md)。Linux CI 用[多阶段镜像](../.github/scripts/ci.Dockerfile)准备依赖；正式检查使用[独立状态目录](../.github/scripts/isolated.env)、只读源码挂载或源码副本，以及 `docker run --rm --init --network none`，构建产物写入容器内的 `/build`。网络相关作业只在各自容器内开启 `NET_ADMIN`、`/dev/net/tun` 和双栈转发；不要在宿主或共享命名空间复现。
- 集成和网络作业先在断网的构建容器里编译一次内核与测试对端，再用 `--binaries` 交给各项检查。[bin/test-network](../bin/test-network) 的目录须有 `wataru-core` 和 `wataru-lab`；[bin/test-integration](../bin/test-integration) 另需 `uu-client`、`uu-host` 和 `relay-fixture`。省略该选项时两个脚本自行构建。
- [双线路检查](../transports/uu/tests/dual.py)分别将 UU 直连、TURN/TLS 与官方 `cloudflared access tcp` 放在同一监管进程下。两条线路使用相同出口身份，按实际目标连接核对故障切换、手动锁定和不重放；IP 会话经真实 Linux TUN 核对双栈回包。账号、信令、TURN、WSS 边缘和系统 `packetFlow` 为隔离夹具，不代表线上账号或 Apple 接管验收。
- macOS 作业在独立 Mac 运行器上使用公开测试材料。普通版包含 UU 的服务描述，Loopback 版包含回环描述；[两种验包](../tests/packaging/macos.sh)都使用临时用户目录、合成 Access 助手及回环出口，并另以独立 Swift 可执行文件验证同代本机桥。CI 不启用系统扩展、改动系统网络偏好、进行真实登录或连接线上出口。临时签名不验证 Developer ID 分发能力，也不验证 Mac 系统真实接管路径。

Linux 同一份 amd64 包在 Bookworm 和 Debian 13 两个无 Rust 环境中以普通用户验收，详见[成品检查](linux-e2e.md)。Mac 复用已校验的 cloudflared 缓存，每次组装仍核对锁定摘要；应用从[只读挂载的 DMG](macos-e2e.md)移出再检查。归档和发布的拒绝场景在断网容器中执行 `python3 -IB tests/packaging/release.py`，使用合成文件和 GitHub 应答，不签名、不发布。

## 正式发布

[Wataru Release](../.github/workflows/publish.yml) 仅由新推送的 `v<版本>` 标签触发。创建标签、签名、公证、实机验收和发布分别需要明确授权。先完成默认分支 CI，再为**同一提交**创建与 [VERSION](../VERSION) 完全一致的标签。只接受本仓库默认分支上成功的推送或手动 Run，不接受 PR、其他提交或缺件。归档过期时，在同一提交重新完成主分支 CI 后重跑发布检查，不移动标签。

先[配置三个受保护的环境](https://docs.github.com/en/actions/how-tos/deploy/configure-and-manage-deployments/manage-environments)，各自设置审批人，限制为版本标签，保护标签创建、修改和删除权限。缺少任一审批规则会中止。签名材料只保存在对应环境的 Secrets，不放在仓库级 Secrets 或普通 CI 中。仓库变量 `WATARU_TEAM_ID` 指定受验团队。

1. **macos-signing**：核对提交和 CI Run 后审批。环境变量 `WATARU_SIGN_IDENTITY` 指定 Developer ID Application；Secrets 为 `P12_BASE64`、`P12_PASSWORD`、`APP_PROFILE_BASE64`、`NETWORK_PROFILE_BASE64`（文件均用 Base64）。在一次性钥匙串导入身份，核对四个包和原清单后，`bin/build-macos --distribution --from-service --dmg` 从普通版提取并复验二进制，重新生成应用与扩展配置、嵌入描述文件、逐层正式签名。此时的 `signed` 镜像尚未公证。
2. **macos-notary**：核对待提交镜像 SHA256，获准上传后审批。Secrets 为 App Store Connect 团队 API 密钥的 `NOTARY_KEY_BASE64`、`NOTARY_KEY_ID`、`NOTARY_ISSUER`。按[分发与公证](../apps/macos/docs/operations.md#developer-id-分发)提交，验证附票、Gatekeeper、指定团队及实际应用包。以 `notarized` 镜像和附票后的摘要验收。
3. **github-release**：使用该镜像和原 CI 两个 Linux 包完成[正式分发前验收](operations.md#正式分发前)，核对摘要和授权后再审批。仅此作业有 `contents: write`。重新下载、验证原始清单和附票件，生成只含三个安装包的正式 `SHA256SUMS`。上传这三个包、三个同名 `.sha256` 和清单到新草稿，远端七项资产的名称和摘要全部一致且标签未变才公开。

已有同标签发布或草稿时不覆盖。上传或核验失败可能留下未公开草稿，先核实该草稿和标签的状态，再另行决定处理方式；不要通过重打标签或覆盖资产恢复。
