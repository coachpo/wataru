# Wataru Linux 出口

Linux GNU 软件包内含出口与管理命令、`uu-host`、`cloudflared` 和 IP 隧道组件，不需要另装 OpenSSL 命令行程序或官方 UU 客户端。普通 TCP 和 UDP 不需要 root 权限。完整 IP 出口还需要管理员准备专用网络，见 [Linux IP 出口](linux-tun.md)。第三方组件的许可证见软件包根目录的 `THIRD-PARTY-LICENSES.txt`，`uu-host` 的许可证见 `uu-host-LICENSE`。

系统需要提供：

- glibc 2.34 或更高版本，用 `ldd --version` 查看。Debian 12、Ubuntu 22.04 和 RHEL 9 起满足，不支持 musl 系统。
- `libgcc_s.so.1`。通常已经安装，缺少时安装 Debian 的 `libgcc-s1` 或 RHEL 的 `libgcc`。
- tar、gzip、sha256sum、tail 等常用 shell 工具。
- 证书信任库，例如 `ca-certificates`，供 `cloudflared` 使用。出口只使用随程序提供的公共根证书，不读取它。`uu-host` 也自带公共根证书，但系统信任库存在时会一并信任其中的证书。

## 解压与安装

在出口主机执行 `uname -m`：`aarch64` 选 arm64，`x86_64` 选 amd64。到 [最新正式版](https://github.com/coachpo/wataru/releases/latest) 的 **Assets** 下载对应的 `wataru-v<版本>-linux-<架构>.tar.gz` 和同名 `.sha256`，无需 Rust 或源码。测试构建可登录 GitHub，从 [主分支 CI](https://github.com/coachpo/wataru/actions/workflows/release.yml?query=branch%3Amain+is%3Asuccess) 最新成功运行的 **Artifacts** 下载对应的 Linux ZIP，先解压外层 ZIP。

只使用原生架构的软件包。在 Linux 6.1 及更高版本上，管理命令和出口程序启动前会核对系统内核记录的机型，经转译层运行时拒绝启动。将这一对文件单独放入新目录。以运行服务的普通用户在该目录执行，校验失败时不要安装：

```bash
(
  set -e
  set -- wataru-v*-linux-*.tar.gz
  test "$#" -eq 1 && test -f "$1" || exit 1
  sha256sum --strict --check "$1.sha256"
  release="$HOME/.local/opt/${1%.tar.gz}"
  mkdir -p "$HOME/.local/opt"
  mkdir "$release"
  tar -xzf "$1" -C "$release"
  cd "$release/wataru"
  bin/wataru version
  bin/wataru install
)
export PATH="$HOME/.local/bin:$PATH"
```

使用合并的 `SHA256SUMS` 时，改用 `sha256sum --strict --check --ignore-missing SHA256SUMS`，确认正在安装的包显示 `OK`。安装操作只创建当前用户的 `~/.local/bin/wataru` 与 `~/.local/bin/wataru-server` 命令链接，通过 `~/.local/opt/wataru-current` 指向解压目录。不要移动该目录。两个命令是同一个程序，按启动时的名称区分管理命令和出口：不要改名，也不要用链接解析后的路径启动出口，那样执行的是管理命令。不安装链接也可从软件包根目录直接执行 `bin/wataru`。首次使用开发构建前应核对对应构建记录，包名中的版本并非已发布或已完成跨网验收的证明。

## 初始化与连接

下面几种方式任选一种。命令不会创建远程 Tunnel、修改路由或设置开放端口。默认出口监听 `127.0.0.1:57723`。

| 入口到 Linux 的通路 | 首次设置 |
|---|---|
| 内置 UU 远程 | `wataru setup --uu`，再执行 `wataru uu login` |
| 内置 Cloudflare | `wataru setup --cloudflare-token /absolute/path/connector.token` |
| 同一出口双线路 | `wataru setup --uu --cloudflare-token /absolute/path/connector.token`，再执行 `wataru uu login` |
| 已有 TCP 映射或共享连接器 | `wataru setup`，保持原工具由原管理器维护 |
| 直接连接出口的 TCP 端口 | `wataru setup --host 192.0.2.10 --port 57723`，替换为实际出口 IP |

初次设置自动创建私有 CA、服务器证书和密钥、独立的客户端凭据。初始化后输出服务器身份 `serverName`（默认 `exit.wataru.test`，可用 `--name` 指定）、证书指纹、到期时间和文件路径。将 `ca.pem` 与 `client.token` 通过可信的安全通道传给 Mac，填写相同的服务器身份和文件。不要分发 `server-key.pem`；不要把隧道信任证书装成系统根证书。

签发用的 CA 私钥不会保存。服务器证书有效期为一年；到期前停服，执行 `wataru setup --new-identity` 在新目录生成一套身份并切换配置。将新 CA 和客户端凭据同步给 Mac，重启服务后检查链路。旧目录 `previousIdentity` 会保留；回退到仍有效的旧身份时，用下面的 `--identity` 方式并同步恢复 Mac 上的信任和凭据。

沿用已有出口时先在旧服务管理器中停用旧进程，不导入其 PID、环境文件或控制套接字。用 `wataru setup --identity /absolute/path/identity --name exit.wataru.test` 引用原目录；该目录需包含 `server-chain.pem`、`server-key.pem`、`client.token` 和私有 CA 场景下的 `ca.pem`。使用公开受信任证书时可省略 CA 文件；只装入系统信任库的私有 CA 不算公开受信任，仍须提供 `ca.pem`。已有文件不会被改写。TLS 身份是证书中的 DNS 名或 IP，不是转发器地址或 Cloudflare 主机名；国际化域名使用 Punycode。

`setup` 保存前、启动出口前及 `doctor` 诊断时，会在回环地址的临时端口进行 TLS 握手，按客户端实际使用的 CA 与服务器名核对证书链和身份，不发送客户端凭据或访问目标。验证失败不会提交新配置。

```bash
wataru start
wataru status
wataru doctor
```

### 将连接参数交给 Mac

再次查看时无需停服或重新初始化：在 `wataru doctor` 输出中找 `checks.server`。将 `serverName` 填入出口证书名称，将 `caFile`（如有）和 `tokenFile` **所指向的两个文件**交给 Mac，不填 Linux 路径。不要交付 `checks.cloudflare.tokenFile`，那是连接器专用令牌。每个出口独立核对，不凭线路名称合并身份。

Mac 客户端的选择独立于 Linux 上由谁管理转发器：

| Mac 线路 | 在 Mac 上填写的地址 |
|---|---|
| UU 远程 | 在渡扫码后选 Linux 设备，填该设备能访问的出口地址和端口。默认是 Linux 自己的 `127.0.0.1:57723`。 |
| Cloudflare | 填已发布的 Tunnel 主机名，按需在浏览器中登录 Access。 |
| 通用 TCP | 直连时填 Mac 可访问的出口地址和端口，不填 Linux 回环或通配监听地址。复用官方 UU Remote、独立 cloudflared 等已有映射时，填 **Mac 可访问的映射地址和端口**。 |

外部映射由原程序保持运行。Mac 本地代理的监听端口应与映射端口不同。最后在应用中检查链路并发起实际请求；Linux 的 `doctor` 不经过这些映射。

### UU

在交互终端扫码登录；通过 SSH 远程执行单条登录命令时需要 PTY。已登录的主机使用原用户、相同的 `XDG_STATE_HOME` 和相同的账号文件即可沿用授权；有独立 TOML 配置时使用 `--uu-config /absolute/path/host.toml`。无头启动使用 `uu-host run`，未授权时等待另一终端执行 `wataru uu login`。用 `wataru uu status` 查看本地授权、信令、设备会话及可确认的 P2P 或中继路径。

**访问范围**：获授权的 UU 主控端可选择 Linux 能访问的其他 TCP 目标，包括仅在 Linux 回环监听的服务和局域网服务。内层 `--allow-target` 只限制经 Wataru 出口服务器的 TCP 请求，不限制独立 UU 映射。原有 `bin/uu-host` 可供官方 Mac 客户端独立使用；同一账号文件不要同时运行两个实例。管理器不接管独立实例。

### Cloudflare

先准备远程管理的 Tunnel 及所需的 [Access](https://developers.cloudflare.com/cloudflare-one/access-controls/applications/non-http/cloudflared-authentication/arbitrary-tcp/) 访问策略。为主机名配置 [Published application](https://developers.cloudflare.com/tunnel/concepts/routing/) 的 **TCP** 服务，例如 `tcp://127.0.0.1:57723`，不要填成 HTTP 或 HTTPS。将专属连接器令牌保存在安装目录外的私有文件；它不是内层 `client.token`，也不是 Mac 端浏览器登录信息。

内置连接器以独立 HOME 和[显式令牌文件](https://developers.cloudflare.com/tunnel/reference/run-parameters/)启动；不继承宿主 shell 的 `TUNNEL_TOKEN`、`TUNNEL_TOKEN_FILE` 或其他连接器配置。不要把已有共享连接器也交给本管理器。轮换连接器令牌后，在原路径更新令牌文件，再执行 `wataru cloudflare restart`。Mac 端 Access 失效时需在 Mac 上重新登录。

## 日常管理与诊断

- `wataru start|stop|restart|status|logs` 管理全部启用的组件。在命令前加组件名可只管理一个，例如 `wataru server status`、`wataru uu restart`、`wataru cloudflare logs`。停止与重启会中断现存连接，不自动重放。日志命令读取每个组件最近 80 行。
- `wataru status` 通过私有控制套接字核对运行目录与安装来源。退出码 0 表示所选本地进程在运行、出口已报告监听（如已选择），3 表示全部停止或没有启用的组件，1 表示故障或部分不可用。进程存活不等于线路可用。UU 的 `waiting_login` 表示待扫码，`unmanagedUU` 只报告管理器之外的账号状态；Cloudflare 的 `edgeReady` 来自本代连接器的[本机就绪接口](https://developers.cloudflare.com/tunnel/observability/)，未知时为 `null`。即使为 `true` 也不证明应用路由、Access、内层 TLS 或目标可达。
- `wataru doctor` 检查配置和组件；本管理器的出口已监听时进行本机 TLS 身份、认证及协议能力探测。不拨业务目标，不代表远程线路实测。若启用 IP，还会以当前用户核对 helper 权限、设备和双栈转发；`wataru ip status` 单独查看这些信息和活动 MTU。检查不创建接口，`helperReady` 不代表接口未被占用或已配置回程。
- `wataru stop` 后用 `wataru setup` 变更选项，未指定项保留。使用 `--no-uu`、`--no-cloudflare` 停用内置线路。仅需代理特定 TCP 服务时可用 `--allow-target 127.0.0.1:8080`；用 `--unrestricted` 显式解除。TCP 限制和 UDP/IP 不可同时启用。更多参数见 `wataru --help`。
- TCP 使用 `wataru/tcp-1`，能力探测、UDP 和 IP 使用 `wataru/packet-1`。需要按目标的 UDP 会话时启用 `--udp`。完整 IP 隧道另外启用 `--tun`，务必先按 [Linux IP 出口](linux-tun.md) 配置权限、回程和恢复方案；普通启停不修改全局转发或防火墙。
- 由其他进程管理器单独运行内层出口时，执行 `wataru-server --help` 查看参数，直接用 `wataru-server` 加选项启动，不加 `server` 子命令。不要同时用两种方式绑定同一端口。

## 存储与 systemd

配置在 `${XDG_CONFIG_HOME:-$HOME/.config}/wataru/config.json`，首次生成的身份在其同级 `identity/`。轮换时使用独立的 `identity-<UUID>/`，沿用外部身份时以实际配置路径为准。监管与日志位于 `${XDG_STATE_HOME:-$HOME/.local/state}/wataru/`，默认 UU 账号在相邻的 `wataru-uu/`，账号、私钥和配置目录不随软件包分发。运行时不要手删 PID、锁或套接字。监管者独立重启异常退出的组件；系统重启后再次启动，或使用附带的用户级 systemd 服务。

在已安装命令链接且完成配置后，可从软件包目录执行：

```bash
wataru stop
mkdir -p "$HOME/.config/systemd/user"
install -m 644 systemd/wataru.service "$HOME/.config/systemd/user/"
systemctl --user daemon-reload
systemctl --user enable --now wataru.service
systemctl --user status wataru.service
```

服务使用 `wataru run` 前台监管。非默认 XDG 路径需确保用户服务与命令行的环境一致。使用 systemd 时整体启停用 `systemctl --user start|stop|restart wataru.service`；组件查询和单独重启仍可用管理命令。用户管理器何时随登录或注销启动和停止，取决于系统配置。

## 备份与换机恢复

1. 在旧机记录当前版本、`wataru doctor` 中的服务器名称、证书指纹、地址、端口和启用的能力。用原管理器停服；若服务由 systemd 自动启动，先防止旧机重新上线。保留旧包和配置作为回退点。
2. 私下备份 `config.json` 和其中 `identity` 指向的完整目录，包括 **仅供 Linux 使用** 的服务器私钥。自定义 `uu-config` 文件和专用 `cloudflare-token` 文件需要另存或重新提供。不要将整个运行状态目录复制过去，尤其是 PID、锁和套接字。仅有 Mac 材料无法还原服务器私钥，遗失时必须创建新身份并在 Mac 重新关联。
3. 在新机安装对应架构的软件包，暂不启动。以服务用户恢复配置文件到上述配置位置，恢复身份目录并限制为仅该用户可读写。路径变化时用 `setup` 明确指定新路径，避免引用旧机绝对路径。例如，旧配置只启用 TCP，身份已恢复在 `$HOME/exit-identity`：

   ```bash
   wataru setup --identity "$HOME/exit-identity"
   wataru doctor
   ```

   `setup` 保留旧配置中未另行指定的设置。核查新机的监听 IP 和端口，必要时补上 `--host`、`--port`，同次更新需要的 `--uu-config`、`--cloudflare-token`。如果没有原配置，必须另填原证书名 `--name`，并按原计划重新指定目标限制、超时、线路和协议能力。身份校验失败时先核对材料，不用 `--new-identity` 代替恢复。
4. 比对服务器名称、指纹和能力。需要 UU 时在新机重新登录并核对 Mac 选中的设备；需要 Cloudflare 时确认映射目标；需要 IP 时按 [IP 手册](linux-tun.md) 重新准备权限和回程。启动后再执行 `wataru doctor` 检查 `checks.server.authenticated`，从 Mac 分别验证每条线路的业务。失败时先停新机再恢复旧服务及原映射，不能让两个实例争用同一授权。

## 升级、回退与卸载

1. 用当前安装的版本停止服务；由 systemd 管理时停止对应的用户服务。另一目录中的软件包不能停止它，服务未停止时也不能切换安装。升级时保留完整旧软件包；IP 出口先按专门指南处理现有会话和 helper 权限。
2. 将新包校验后解压到独立目录，运行新目录的 `bin/wataru install` 切换命令。无需重新生成身份或覆盖账号。按需更新用户服务文件、核对网络权限，重新启动并检查链路。回退时先停止服务，在保留的旧版本目录再次执行安装命令。切回原先独立部署的 `uu-host` 或 TCP 出口时，使用其原有管理方式和保留的文件。
3. 卸载时先停止服务；若使用用户服务，运行 `systemctl --user disable --now wataru.service`，核对并移除自己安装的单元文件，再执行 `systemctl --user daemon-reload`。按 [Linux IP 出口](linux-tun.md) 撤销专门配置。执行 `wataru uninstall` 撤销当前版本的命令链接，然后核对并删除不再使用的解压目录。配置、身份、UU 账号、连接器令牌与日志保留；不要误删其他独立程序仍在使用的文件。

### 从携带 Node.js 的候选包升级与退回

这里的旧版指根目录名为 `wataru/`、其中带有 `runtime/` 和 `core/` 的 1.0.0 候选包。两版的配置、身份文件格式、UU 授权和连接器令牌通用，不需要重新初始化，也不要复制运行状态目录。自备证书仍要通过新版 TLS 校验。例如，新版不接受带邮箱名称约束的私有 CA，也不读取 `NODE_EXTRA_CA_CERTS`。

根目录名为 `twinferry/` 的更早候选包不适用本节：命令、服务名、配置与状态目录和隧道协议都不同。先用它自己的命令停止并卸载，再按[初始化与连接](#初始化与连接)设置本版，两端一起更换。

升级：

1. 用 `ldd --version` 确认 glibc 不低于 2.34。旧版出口在更旧的 glibc 上也能运行，本版不能。
2. 用旧版停止服务：执行 `wataru stop`，由 systemd 管理时执行 `systemctl --user stop wataru.service`。
3. 把新包解压到另一个目录并保留旧目录，两个软件包同名时换一个目录名。在新目录执行 `bin/wataru doctor`，启用出口时比对 `checks.server.serverName` 和 `checks.server.fingerprint`。如果身份校验失败，保留原链接，用旧版恢复服务。

   原配置已启用 IP 时，新目录的 helper 尚未授权，`doctor` 会返回 1。只有其余检查通过、`checks.ip.helperReady` 为 `false` 且 `checks.ip.helperError` 仅提示缺少 `CAP_NET_ADMIN` 时，才可把这项检查留到授权后重做。

4. 预检通过后执行 `bin/wataru install`。用户服务文件没有变化，不必重新安装。使用 IP 出口时，按 [Linux IP 出口](linux-tun.md) 为新目录的 helper 重新授权并检查。
5. 重新启动服务，确认 `wataru doctor` 返回 0，核对证书指纹、地址和能力，再从 Mac 检查链路。

退回时，旧版的安装命令不认识本版目录，直接执行会报告 `无法核对原安装`。停止服务后先由本版撤销链接，再装回旧版：

```bash
wataru stop
wataru uninstall
/absolute/path/old/wataru/bin/wataru install
wataru start
```

由 systemd 管理时，首尾两步改用 `systemctl --user stop wataru.service` 和 `systemctl --user start wataru.service`。

本版损坏而无法执行 `uninstall` 时，确认服务已经停止，删除 `~/.local/opt/wataru-current` 这个链接，再装回旧版。
