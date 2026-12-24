# 离线验证和真实联调

## 依赖、构建和单元测试

在一次性 Linux 容器的源码副本中执行。安装有 OrbStack 时使用 `docker --context orbstack`。准备 Rust 1.100.1（含 rustfmt 和 Clippy）、系统 C 工具链、Python 3.10+、OpenSSL 和 `readelf`。只将容器内的临时卷用于依赖和构建产物；隔离 `HOME`、`XDG_STATE_HOME`、`TUNNEL_ENV` 和 `TUNNEL_STATE_DIR`，不要挂载用户状态目录。

从 TwinFerry 仓库根执行。准备依赖之后在无外网容器（`--network none`）内检查：

```sh
target=$(rustc -vV | sed -n 's/^host: //p')
cargo fetch --locked --manifest-path transports/uu/Cargo.toml --target "$target"
# 以下在离线容器内执行
bin/test-uu
```

[bin/test-uu](../../../bin/test-uu) 默认输出到 `transports/uu/target/`，可用绝对路径 `CARGO_TARGET_DIR` 指定临时卷。它清除应用描述和签名参数覆盖，使用默认的合成应用，检查格式、Clippy（警告视为错误）、整个工作区和全部目标的测试、两端及样例编译、依赖树和实际 ELF。只在本机原生架构构建、运行；其他架构交由相应的原生 CI 运行器，不使用翻译层。

### 一次跑完 UU 与内核互通

使用本仓库完整提交及 `legacy/uu-transport/v0.1.0` 标签的只读副本，不需要原仓库。容器内另需 Git、Bash、`ps`、`kill` 和 Node.js 26.15.1 LTS。将运行时的 `bin` 放在 PATH 首位；四进程与双线路检查按解析后的绝对路径启动，并报告路径和版本。无外网实验容器另加 `--sysctl net.ipv4.tcp_wmem="4096 16384 65536"` 以运行冻结测试。准备时还要为旧标签预取锁文件依赖：

```sh
mkdir /tmp/legacy-uu
git archive refs/tags/legacy/uu-transport/v0.1.0 | tar xf - -C /tmp/legacy-uu
cargo fetch --locked --manifest-path /tmp/legacy-uu/Cargo.toml --target "$target"
# 以下在离线容器内执行
bin/test-integration
```

[bin/test-integration](../../../bin/test-integration) 核对旧标签指向 `f0147e55583e8eca0d2e586cca447f2c0a88c9b1`，在不同目录构建当前和旧版主机；从当前源码构建主控端与 TURN fixture。若构建和测试分成两个容器，用 `--binaries DIR` 提供已独立构建的回环应用：`DIR/uu-client`、`DIR/relay-fixture`、`DIR/current/uu-host`、`DIR/released/uu-host`。此时不读取 Git，不运行 Cargo，由准备阶段核对基线。输出中的 SHA-256 区分同为 0.1.0 的两版主机。

每组独立运行。任一检查失败都会保留原始输出，其他检查继续；最后列出失败项并返回非零状态。旧主机在目标停读时存在[上传窗口限制](transport-contract.md#twinferry-可选的上传流控)，不可用重跑的成功结果覆盖观察到的失败。

默认分别运行两版主机的登录、直连和 TURN（UDP、TCP、TLS）流量、远距、故障、冻结及下述四进程检查。容器应保留 Docker 缺省的 `ip6-localhost`、`ip6-loopback` 两个回环名称，支持 IPv6 回环。业务 UDP 测试不要求网络管理权限。验证实际 Linux TUN 时**仅在独立 Linux 网络命名空间**使用 `--network none --cap-add NET_ADMIN --device /dev/net/tun:/dev/net/tun:rw --sysctl net.ipv4.ip_forward=1 --sysctl net.ipv6.conf.all.forwarding=1`，保留上面的发送缓冲参数，再执行：

```sh
cc -std=c11 -O2 -Wall -Wextra -Werror networking/packet/linux/tun.c -o /tmp/twinferry-tun
bin/test-integration --tun-helper /tmp/twinferry-tun
```

增加 `--quic` 时还需 `iproute2` 和安装了 [QUIC 测试依赖](../../../tests/network/quic-requirements.txt) 的 Python 3.11+。用 [真实 QUIC 双端](../../../tests/network/quic.py)分别跑 UDP/IPv4 与 UDP/IPv6；同时给定 `--tun-helper` 时再经两端 Linux TUN 跑双栈 TCP 和 QUIC。每组都比较 UU 自身的双向字节增量，不能把本机绕开映射的回显记为成功。

### 单项检查的目录

下文单项命令均从 `transports/uu/` 目录执行，编译命令使用默认回环描述、离线锁文件和临时构建目录：

```sh
cd transports/uu
unset UU_SIGN_KEY UU_TRANSPORT_APPLICATION
export CARGO_NET_OFFLINE=true
```

## 独立 WebRTC 端到端检查

使用只有回环网络的临时容器（`--network none`）。复制源码默认构建的 `uu-host`、`examples/direct-fixture`、`examples/relay-fixture`、`tests` 目录和 `crates/uu-identity/assets`（保持相对路径）。运行用户须有可用的 Chromium 沙箱，可使用 Playwright 容器的 `pwuser` 与支持用户命名空间的 seccomp 配置。下例假设 `CHROME` 为 Chromium headless shell 的绝对路径；可安装 `zbar-tools` 并加 `--decode-qr` 独立解码合成二维码。

```sh
python3 -IB tests/acceptance.py /path/to/target/debug --chromium "$CHROME" --route direct --retry-card || exit 1
for route in udp tcp tls; do
  python3 -IB tests/acceptance.py /path/to/target/debug --chromium "$CHROME" --route "$route" || exit 1
done
```

- [合成账号服务](../tests/direct.py) 独立核对登记、请求签名、二维码确认、登录、设备列表和建房请求。只有完整二维码已到控制终端才确认。验证错误签名、无终端、503 重试、冷启动和过期后重新登录。
- 核对上传的 PNG 与仓库资源一致，文件服务只收到文件令牌。默认只上传一次；`--retry-card` 让首次上报返回 503，并将补传响应延迟到独立浏览器确认 TCP 回显之后。重启、重新建房、同账号重扫均不重复上传。
- [WSS 房间](../crates/uu-signaling/examples/direct-fixture.rs) 负责服务端确认、工具请求和信令路由。它只向本地浏览器开放一次性测试入口。浏览器侧的 [viewer.js](../tests/viewer.js) 独立生成 Offer、数据通道和 protobuf 映射请求，不调用主机编码器。使用本地 STUN；中继用例强制主机走本地 TURN。
- 测试包含增量候选、五路并发、128 KiB DATA、错误目标、错误通道、Echo、媒体段拒绝、错误指纹、同一设备重新上线。浏览器对接收数据逐字节比对，Linux 侧核对实际目标连接数和路由状态。

### 不带任何配置的固定源包

**不得用发行二进制跑上述登录测试。** 使用临时目录创建只指向回环的专用测试包；测试容器还需按相对路径提供 `crates/uu-identity/src/netease.json`：

```sh
python3 -IB tests/packaged.py /tmp/test-issuer
UU_TRANSPORT_APPLICATION=/tmp/test-issuer/application.json \
  cargo build --offline --locked --workspace --bins --examples --target-dir /tmp/fixed
# 将测试证书仅加入本次一次性测试容器的信任根，见下文。
python3 -IB tests/acceptance.py /tmp/fixed/debug --chromium "$CHROME" --issuer /tmp/test-issuer
```

这个场景使用无默认外网路由、独立的 Docker internal 网络，使标准 ICE 模式有可用的非回环接口。WSS 独立验证证书，运行前须将 `/tmp/test-issuer/server.pem` 安装为**仅此一次性容器**的受信测试证书（例如放在原本不存在的 `/etc/ssl/cert.pem`）。不得改宿主机信任。可在同一内部网络的另一容器提供 TCP echo 端口 18081，并加 `--lan <测试容器名>` 校验 Linux 侧解析和跨容器转发。结束后销毁测试凭据、容器和网络。

## uu-client 与主机互通

[client.py](../tests/client.py) 启动一对真实的 `uu-host` 和 `uu-client` 进程、[合成账号服务](../tests/direct.py)和用 Python 独立实现的 [WSS 房间](../tests/room.py)，只需要 Python 3.10+ 和 OpenSSL。被测主机由 `--host` 指定，**发布前必须使用从 legacy/uu-transport/v0.1.0 标签单独构建、不含本次改动的主机**，同一份源码构建的两端互通不能证明兼容已安装的主机。在 `--network none` 的一次性容器中将 `HOST` 设为该测试二进制绝对路径，运行：

```sh
cargo build --locked --release -p uu-client -p uu-host
cargo build --locked --release -p uu-rtc --example relay-fixture
run() { python3 -IB tests/client.py "$@" --host "$HOST" --client target/release/uu-client --relay target/release/examples/relay-fixture; }
run login && run expiry && run legacy && run faults && run far --route udp && run frozen --route tcp
for route in direct udp tcp tls; do run traffic --route "$route"; done
```

| 分组 | 覆盖 |
| --- | --- |
| `login` | 版本与能力、二维码只写入管道、取消与互斥、登录后自动连接、设备列表与离线设备、实例互斥、运行中授权失效、连接中更换登录、看不到设备的账号、退出登录、不重复登记、日志不含账号内容。加 `--decode-qr`（需 `zbar-tools`）独立解码二维码 |
| `expiry` | 主机授权有效时让主控端合成令牌 10 秒后过期，不注入撤销事件。检查在途连接失败、不会自动扫码、重新授权只恢复新请求 |
| `legacy` | 仅旧版主机。带可选上传流控提议的 SYN 只建立一次映射，回复普通 ACK，业务真实回显，协商计数为零 |
| `credit` | 仅新版主机。目标暂停读取 24 MiB 上传，确保此时另一路可以回显，再放行并核对完整字节数与 SHA-256、会话代次、协商及失败计数 |
| `traffic` | 实际路径报告、会话建立前接入的连接、并发双向大流量逐字节比对、应用先关闭写方向、慢读、大上传、数百条短连接、目标拒连与恢复、描述符和主机流回收 |
| `faults` | 主机被强制结束、只丢失一端信令、账号看不到设备、主机拒绝或不应答、恢复后只有新请求到达目标、正常结束后主机立即重新上线、停止后无监听 |
| `far` | 客户端到 TURN/UDP 服务器的往返为 150 毫秒时，首次协商即成功 |
| `frozen` | TURN/TCP 路径在大量上传时无声中断、写入被阻塞，客户端仍能发现并在新路径上恢复。容器需加 `--sysctl net.ipv4.tcp_wmem="4096 16384 65536"` |
| `soak` | 可选 Linux 长测，`run soak --seconds 1800 --route direct` 或 `--route tls`。保持一条连接，每秒校验一次双向载荷及另一次短连接，按相同活动连接数采样两端 CPU、常驻内存和描述符。每 30 次记录一次 1 MiB 双向回显吞吐。默认集成检查不含此组 |

[four_process.py](../tests/four_process.py) 自动从本仓库读取 `core/`、公共测试证书和运行模块。TCP 通过桌面接口启动两端，验证 TLS、认证、四种入口方式、出口目标限制、故障恢复和停止清理。`packets` 复用合成账号登录和真实 UU 映射，经内核的 `openPacket` 与 `server.js` 双向转发 UDP；带 `--tun-helper` 时还要求 Linux 内核通过虚拟接口回复 ICMPv4 和 ICMPv6，校验载荷、校验和、MTU 和释放。TURN 的协议不代表用户数据报协议。

`managed` 使用桌面控制的多线路配置，在同一 TLS 身份下启动两个独立的出口进程，使 UU 和备用 TCP 路径可区分。通过 `/proc/net/tcp{,6}` 与进程持有的 socket 对照规则说明，核对同一 IPv6 地址的域名分流、HTTP 503、响应截断、UU 中断、组件崩溃重启、网络策略切换、固定 TCP 的出口回环语义、锁定和在途请求不重放。此组只在 Linux 执行。备用 TCP 并不代替 Cloudflare 实际联调。

`packets` 还分别触发 `destroy()` 和取消信号，验证 v7 取消通知在 UU 不传播 TCP 半关闭时也能回收映射和可选的真实 TUN。正常结束仍走有序关闭。

```sh
for group in proxy recovery packets managed; do
  python3 -IB tests/four_process.py $group --host "$HOST" --client target/release/uu-client \
    --relay target/release/examples/relay-fixture --route direct
done
```

仅在明确授权后可做 Mac 原生检查。macOS 没有网络命名空间，隔离依靠源码默认的合成应用，它只连接回环地址。需要链接 OpenSSL 1.1.1 及以上的 Python 3.10+，系统自带的 `openssl` 即可生成测试证书。使用独立的 `HOME` 和临时目录。`frozen` 和 Linux TUN 只能在容器中运行。

证书指纹不符、消息边界、背压和会话更换的窄范围检查在各 crate 的 `tests/viewer.rs` 中。以上全部使用合成账号和回环网络，不能证明与网易服务或官方客户端的实际互通。

## UU 与官方 cloudflared 同时运行

[dual.py](../tests/dual.py) 将真实 `uu-client` 和官方 `cloudflared access tcp` 置于同一个桌面监管进程下。UU 账号、信令、可选 TURN 与 Cloudflare WSS 边缘均为回环测试服务。两条线路共用同一出口身份，但分别连接两个 `server.js`，以目标 socket 的实际归属核对选择结果。[控制桥驱动](../tests/dual-peer.js) 在 Linux 上代替系统 packetFlow，检查单一 IP 会话切换、实际 TUN、双栈回包和资源释放，不代表 Apple 系统已经接管。

按[集成工作流](../../../.github/workflows/integration.yml)最后一个步骤，从仓库根执行。在单独的 `--network none` 容器里，用 `--dns 127.0.0.1 --add-host edge.twinferry.test:127.0.0.1` 固定测试解析和合成边缘，避免物理 DNS 地址随环境改变而影响排除路由断言。启用上文 TUN 所需的能力与双栈转发。只在该临时容器的 `/etc/ssl/certs/twinferry-edge.pem` 放入工作流生成的测试证书，密钥在 `/tmp/edge.key`；不要更改宿主机信任。使用锁定的 `/helpers/cloudflared`，将回环程序目录只读挂载到 `/bin-test`，编译 TUN helper 后运行：

```sh
python3 -IB transports/uu/tests/dual.py --client /bin-test/uu-client \
  --host /bin-test/current/uu-host --relay /bin-test/relay-fixture --route direct \
  --cloudflared /helpers/cloudflared --tun-helper /tmp/twinferry-tun
```

用另一个同样隔离的容器把 `current` 改成 `released`、`--route direct` 改成 `--route tls`，核对旧主机的 TURN/TLS 路径。此处未接入线上 Access 或 Connector。

## 真实 UU

上述验证不能代替官方客户端实测。仅在用户确认并参与的测试中，使用指定的 Mac、专用账号、一次性 Linux 主机和明确的 TCP 测试目标。不要读取原版客户端的账号文件、凭据或其他应用配置。不要保存二维码、真实设备标识、令牌、密钥、SDP 或 ICE 凭据。

1. 运行待交付的固定源包。首次扫码只在用户控制终端进行，账号文件应为 0600、默认目录 0700。无终端运行 `uu-host run` 时检查 `status` 的授权和房间上线状态。
2. 官方 Mac 客户端打开该设备的「端口映射」，在面板里分别映射 Linux 本机和另一台测试主机的 TCP 服务。保持面板打开，核对实际 HTTP 请求标识和响应，验证多路并发、双向大数据及转发字节计数。
3. 区分 `p2p` 和 `relay`，以实际候选对为准。若需模拟直连受限，须另行确认且只在临时 Linux 网络命名空间操作，不改变服务端下发的凭据；放行房间信令下发的 ICE 服务器端口（2026-12-24 观察到 UDP 2480 和 2580），否则中继也会失败。确认断开和再次上线能恢复新请求，不要求原 TCP 迁移。
4. 收尾只清理本次测试资源，账号内设备由用户自行处理，不自动解绑。验收记录只保留脱敏结论、路由、代次和计数。

### uu-client

同样需要用户确认并亲自扫码，使用从 [Mac 构建脚本](../scripts/package-macos.sh)得到的正式组件和单独的状态目录，不退出、不读取官方客户端。Linux 端使用 Release 发布的 v0.1.0 主机，不更新、不改配置。

1. `login` 后核对授权文件 0600、目录 0700。`devices` 应列出目标主机，核对名称和在线状态与官方客户端一致。
2. `run` 后确认 `session=connected`，记录 `route`。经 `--target` 访问带实例标识的 HTTP 服务，核对响应与 Linux 侧日志。重启进程，确认无需扫码。
3. 停止再启动主机，确认进行中的请求明确失败，会话代次加一后新请求成功。官方客户端正在使用同一台主机时，确认显示 `device_unavailable`，关闭官方映射面板后自动连接。运行官方客户端的 Mac 正被远程控制时，它的「端口映射」按钮不可用（4.51.0，2026-12-24），需要先断开远控。
4. `logout` 后确认会话断开、官方客户端不受影响。账号中新增的设备由用户自行处理。
