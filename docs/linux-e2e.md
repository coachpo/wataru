# GNU Linux 出口软件包验收

管理命令、身份生成、内核或打包变化时，使用安装包而非源码入口验收；权限变化另验专有网络空间。

- **最近通过提交**：`af58a9ad05adc5241d2f2c5fe67d0d81a79b5e5a`。2026-12-25 UTC，Colima 虚拟机中的原生 Linux arm64。构建、验证和 IP 检查分别在独立的一次性容器中断网执行。
- **构件**：`twinferry-v1.0.0-linux-arm64.tar.gz`，32,209,616 字节，SHA-256 `a0fc03e0ac3a26680c7b857b949fe40a5cf68964eff1e01a40a6ccd69a7ae4cb`，仅供本地验证，未发布。amd64 包只由[原生 CI](../.github/workflows/linux.yml)构建和验收，尚未运行。

## 构建与来源

- [bin/build-linux](../bin/build-linux) 在下载或编译前核对本机目标、Rust 主机及 C 编译目标，cloudflared 按[锁定的 SHA-256](../packaging/runtime/lock.json) 获取，三个 Rust 工作区使用各自的锁文件离线构建。成品内容逐项封闭核对：除列出的程序、手册、单元和示例外不得有其他文件，也没有脚本运行时。
- 构建时核对每个程序的架构，以及动态依赖只有 glibc（不高于 2.34）和 `libgcc_s`。成品内核在没有 Node.js、Rust、OpenSSL 命令行工具的容器中直接运行。
- UU 版本号本身不能证明历史主机具有新协商能力。

## 成品行为

| 检查 | 直接观测的结果 |
|---|---|
| [常规成品](../tests/packaging/linux.py) · 安装与身份 | 在含空格的目录中通过命令链接运行。首次创建、轮换、沿用旧身份均可用。证书与私钥匹配但 CA 来自另一出口时，`setup`、停机 `doctor` 和启动均拒绝，原配置不变。错误名称、非法 MTU、冲突的目标限制和共用凭据文件均按原因拒绝。 |
| 常规成品 · 协议与进程 | 独立 Python 对端验证 TLS 1.3、套件、ALPN 和认证，逐字节核对 v6 TCP 半关闭后的响应及 v7 UDP 跨帧数据报。监管者和出口都是包内同一个程序，三个后台进程的环境不含加载器设置和 `TUNNEL_*`。已有监听不会被当成自己的出口。出口进程被杀后自动恢复，UU 进程不变；监管者被杀后子进程退出，可回收旧记录再启动。 |
| 常规成品 · 真实组件离线运行 | `uu-host` 未登录时处于 `waiting_login`，不会接管或停止已有独立实例。真实 `cloudflared` 拒绝无效令牌，不影响同时运行的 UU 和出口；使用合成令牌时，外网隔离导致边缘发现失败并退避重启。没有成功连接线上边缘的结论。 |
| 常规成品 · 维护与恢复 | 运行期间不能切换安装来源；停止后在两个同版包目录间切换、回退，再次建立连接。前台 `run` 收到 SIGTERM 后正常退出，卸载只移除所属命令链接，原身份文件逐字节不变。在新的用户目录恢复原身份并重新定位文件后，指纹、Mac 参数和 v6 业务一致。 |
| [成品 IP 出口](../tests/packaging/linux-ip.py) | 仅此组开放专属网络空间的 `NET_ADMIN`、`/dev/net/tun` 和双栈转发。普通用户在 helper 缺少能力时得到明确失败；只给包内 helper 配置文件能力后，监管者和出口的有效能力均为零。认证握手与诊断本身不创建接口。IP 会话请求 1400、协商 1350，真实接口 MTU 一致；IPv4、IPv6 各通过一个满 MTU 的 ICMP 回包校验，关闭后接口消失。 |

包内的 ICMP 检查不证明外网转发或 Mac 接管。双栈 NAT、分片和回收见[内核数据面验收](linux-tun-e2e.md)，QUIC 与弱网见[网络实验](network-e2e.md)，旧主机和四进程互通见 [UU 验收](uu-e2e.md)。

## 升级与退回

全部步骤通过。从提交 `a2967b0` 离线构建携带 Node.js 的 1.0.0 旧包，与上面的新包在同一用户目录下交替安装，全程使用旧包首次生成的身份和配置：

- 旧版仍在运行时，新包的 `install`、`stop`、`status`、`setup` 都拒绝执行，旧服务和业务不受影响；反过来也一样。
- 停止旧版后用新包 `install`，配置与身份文件逐字节不变，原客户端凭据继续完成 v6 TCP 和 v7 UDP 收发。
- 按[手册](linux.md#从-100-旧版升级与退回)先用新包 `uninstall` 再装回旧包，业务恢复。旧包直接覆盖安装会报告 `无法核对原安装`，不改变现状。
- 新包损坏时：切换之前损坏则旧版不受影响；切换之后损坏，删除版本指针 `~/.local/opt/twinferry-current` 即可装回旧版。
- 监管者被强制结束后留下的 PID 与套接字，可由另一版本核对清理后启动。

## systemd 与未验证项

[用户单元](../packaging/linux/systemd/twinferry.service)没有变化。此前用 Debian systemd 252.39 的 `systemd-analyze --user verify` 和 `systemctl --user --no-reload enable`、`is-enabled`、`disable` 核对过单元语法与链接，`systemd --user --test` 的启动事务包含 `Action: twinferry.service -> start`。这些不是实际开机运行结果。

普通隔离容器没有 systemd 登录会话；以 systemd 为 PID 1 时，容器的 cgroup 层级只读，启动中止于 `Failed to create /init.scope control group: Read-only file system`。没有挂载宿主 cgroup 或改用特权容器。真实开机、登录和注销、服务异常恢复、系统级 NAT 单元及重启后的网络恢复，需要在另行授权、具备 systemd 和相应网络权限的独立 Linux 出口上按[管理说明](linux.md)及[网络说明](linux-tun.md)复核。真实 UU 扫码、Cloudflare 连接器注册、Access 与跨网访问不在本次离线成品验收范围。

## 复现

按[构建说明](../CONTRIBUTING.md#gnu-linux-构建)准备锁定依赖，在不同临时环境中分别执行：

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

两组验证均使用 `--rm --init --network none`，仅 IP 组添加 TUN 设备和网络能力。完整参数见 [Linux CI](../.github/workflows/linux.yml)。
