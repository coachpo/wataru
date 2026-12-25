# GNU Linux 出口软件包验收 · 2026-12-24

管理器、身份生成、运行时或打包变化时，使用安装包而非源码入口验收；权限变化另验专有网络空间。下列结果对应[候选摘要](product-e2e.md#构件与完整性)。该包的安装手册是构建时的版本，不含后续补充的轮换目录说明。 这是工作树或构件记录，未标记为整库提交通过。

**原生 Linux arm64 离线成品检查通过。** 本轮只在 OrbStack 的原生 Linux arm64 环境构建和验证 Node.js 26.15.1 LTS 软件包。Intel 目标仅由原生 Intel CI 构建和验收，本地不构建、执行或检查 Intel 包。旧运行时和跨架构检查属于历史记录，不作为本版证据。软件包版本和摘要由总验收索引统一记录。

## 构建与来源

- 使用 TwinFerry 工作树内的 [Linux 管理器](../packaging/linux/)、出口内核、[TUN 组件](../networking/packet/linux/)、[UU 工作区](../transports/uu/)和[锁定的官方运行时](../packaging/runtime/lock.json)。未从旧项目、系统进程或既有安装目录复制程序、配置或身份。
- 构建与测试均在 `docker --context orbstack` 一次性容器中进行。依赖先行准备；核对源码副本的文件清单后，在 `--network none` 独立构建环境中使用 Rust 1.100.1 和锁定依赖。[发行打包脚本](../transports/uu/scripts/package.sh)为包内 `uu-host` 显式选择固定服务源，检查应用描述、设备卡片与依赖。
- [bin/build-linux](../bin/build-linux) 在下载或编译前核对本机目标、Rust 主机及 C 编译目标；运行时按锁定的 SHA-256 获取。成品检查在打开归档前核对平台与包名，运行前核对包内 ELF 架构和机型标识。解压后的 Node v26.15.1 与官方归档中的二进制逐字节相同，cloudflared 为 2026.12.2，uu-host 为 0.1.0。归档不含测试目录、账号文件、PEM、令牌、运行日志或 PID。UU 版本号本身不能证明历史主机具有新协商能力。
- 初次验证在精简系统中遇到 `error while loading shared libraries: libatomic.so.1: cannot open shared object file: No such file or directory`。打包时依据 Node 的 ELF 依赖从本机 GNU 工具链加入所需库。所有 Node 入口共用[原生启动器](../packaging/linux/lib/native-node)，只有包内 Node 使用相对自身的库目录。重新解包后，从监管者和出口进程的 `/proc/<pid>/maps` 确认实际加载包内库。UU 实例未继承 `LD_LIBRARY_PATH`，连接器环境只包含 PATH、LANG 和独立 HOME。

最终重建时逐一比对 47 个普通文件和元数据，唯一内容差异是 `core/src/tunnel/protocol.js` 的本机通道 ALPN 常量。真实 Linux 出口拒绝只声明 `twinferry/local-2` 的 TLS 客户端（`tlsv1 alert no application protocol`）；同进程随后通过 `twinferry/7` 能力探测。重建后以下两组检查均重新通过。与 Mac 客户端的互通另见[跨包验收](native-pair-e2e.md)。

## 成品行为

以下两组检查均在没有系统 Node.js、Rust、OpenSSL 命令行工具及 `libatomic.so.1` 的 Ubuntu 26.04 专用容器中直接解包运行，使用隔离用户目录和新生成的测试身份。两个脚本均退出 0。

| 检查 | 直接观测的结果 |
|---|---|
| [常规成品](../tests/packaging/linux.py) · 安装与身份 | 在含空格的目录及上级 ESM 项目内通过命令链接运行。一次性副本的机型标识不符时，两个命令都在启动 Node 前拒绝执行。首次创建、轮换、沿用旧身份均可用。证书与私钥匹配但 CA 来自另一出口时，`setup`、停机 `doctor` 和启动均拒绝，原配置不变。错误名称、非法 MTU、冲突的目标限制和共用凭据文件均按原因拒绝。 |
| 常规成品 · 协议与进程 | 独立 Python 对端验证 TLS 1.3、套件、ALPN 和认证，逐字节核对 v6 TCP 半关闭后的响应及 v7 UDP 跨帧数据报。已有监听不会被当成自己的出口。出口进程被杀后自动恢复，UU 进程不变；监管者被杀后两个子进程退出，可回收旧记录再启动。 |
| 常规成品 · 真实组件离线运行 | `uu-host` 未登录时处于 `waiting_login`，不会接管或停止已有独立实例。真实 `cloudflared` 拒绝无效令牌，不影响同时运行的 UU 和出口；使用合成令牌时，外网隔离导致边缘发现失败并退避重启。检查了 `TUNNEL_*` 的环境隔离、错误状态和显式停用。没有成功连接线上边缘的结论。 |
| 常规成品 · 维护 | 运行期间不能切换安装来源；停止后在两个同版包目录间切换、回退，再次建立连接。前台 `run` 收到 SIGTERM 后正常退出，卸载只移除所属命令链接，原身份文件逐字节不变。不是两个不同正式版本之间的数据迁移测试。 |
| [成品 IP 出口](../tests/packaging/linux-ip.py) | 仅此组开放专属网络空间的 `NET_ADMIN`、`/dev/net/tun` 和双栈转发。普通用户在 helper 缺少能力时得到明确失败；只给包内 helper 配置文件能力后，监管者和服务端的有效能力均为零。认证握手与诊断本身不创建接口。IP 会话请求 1400、协商 1350，真实接口 MTU 一致；IPv4、IPv6 各通过一个满 MTU 的 ICMP 回包校验，关闭后接口消失。 |

包内的 ICMP 检查不证明外网转发或 Mac 接管。双栈 NAT、分片和回收见[内核数据面验收](linux-tun-e2e.md)，QUIC 与弱网见[网络实验](network-e2e.md)，旧主机和四进程互通见 [UU 验收](uu-e2e.md)。

## systemd 与未验证项

此前对未变更的[用户单元](../packaging/linux/systemd/twinferry.service)执行 Debian systemd 252.39 的 `systemd-analyze --user verify --man=no --generators=no` 通过。普通用户运行 `systemctl --user --no-reload enable`、`is-enabled` 和 `disable` 时，核对了目标链接的创建和移除；`systemd --user --test` 的启动事务包含 `Action: twinferry.service -> start`。这些仅是单元与事务检查，不是新版软件包实际开机运行结果。

普通隔离容器没有 systemd 登录会话。尝试以 systemd 为 PID 1 时，容器的 cgroup 层级只读，启动中止：

```text
Failed to create /init.scope control group: Read-only file system
Failed to allocate manager object: Read-only file system
```

没有挂载宿主 cgroup 或改用特权容器。真实开机、登录和注销、服务异常恢复、系统级 NAT 单元及重启后的网络恢复，需要在另行授权、具备 systemd 和相应网络权限的独立 Linux 出口上按[管理说明](linux.md)及[网络说明](linux-tun.md)复核。真实 UU 扫码、Cloudflare 连接器注册、Access 与跨网访问不在本次离线成品验收范围。

## 复现入口

按[构建说明](../CONTRIBUTING.md#gnu-linux-构建)准备锁定依赖与运行时，在不同临时环境中分别执行：

```bash
# 原生 arm64 构建容器
bin/build-linux arm64

# 验证容器：挂载成品及其同名 .sha256 到 /packages
file="twinferry-v$(cat VERSION)-linux-arm64.tar.gz"
(cd /packages && sha256sum --strict --check "$file.sha256")
python3 -IB tests/packaging/linux.py "/packages/$file"

# 另一个专用双栈容器：需 libcap2-bin，从同一目录读取成品
python3 -IB tests/packaging/linux-ip.py "/packages/twinferry-v$(cat VERSION)-linux-arm64.tar.gz"
```

两组验证均使用 `--rm --init --network none`，仅 IP 组添加 TUN 设备和网络能力。完整参数见 [Linux CI](../.github/workflows/linux.yml)。打包脚本和启动器通过 ShellCheck；身份生成工具通过 Rust 格式与 Clippy 检查。未向远程仓库提交或触发 CI。
