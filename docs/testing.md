# 离线复验与真实 UU 联调

除末节[真实 UU](#真实-uu)外，以下检查只使用工作区源码副本、项目的公开 TLS 测试材料、合成身份和可丢弃状态。**离线检查不访问 UU，不需要账号，不修改网络设置。** 测试从工作区副本根执行。Linux 使用一次性容器；有 OrbStack 时指定 `docker --context orbstack`。将 HOME、CARGO_HOME、CARGO_TARGET_DIR、TUNNEL_ENV、TUNNEL_STATE_DIR 分别指向容器内的临时路径，不挂载真实用户目录。原生 Mac 检查需单独获准。

源码未指定构建输入时嵌入回环测试应用。离线账号测试只用源码默认包或[正式参数派生的回环包](#正式应用参数离线契约检查)。**不要对 `dist/` 运行登录夹具**：正式构建使用 `UU_TRANSPORT_APPLICATION="$PWD/crates/uu-identity/src/netease.json"`，固定指向外部服务。`--contract netease` 只选择夹具的断言，不能重定向二进制的服务地址。

## 环境和源码

需要 Rust/Cargo 1.100.1、rustfmt、Clippy、C 编译器、Python 3.9+、Bash、file 和相应的 readelf 或 otool。下文用 `BIN` 表示编译产物目录，示例为原生 release。使用交叉工具链时，指定 Cargo 的 `--target` 和对应链接器、标准库及可执行测试目标的运行环境，BIN 改为对应目标的 release 目录。运行独立 ELF 还必须提供目标架构的加载器和 glibc，Cargo runner 只对 Cargo 启动的程序生效。

- 在只做依赖准备的临时容器中执行 `cargo fetch --locked --target <目标三元组>`，缓存放临时卷中。Linux 验收使用 node:24-bookworm 和官方 Rust 组件归档（对照发行清单中的 SHA-256），不需要 Docker 特权。测试及构建容器用 `--network none` 复用已准备的临时工具卷和缓存。
- 复制本项目的 Cargo.toml、Cargo.lock、crates、examples、tests、LICENSE。不要带入 target 或 dist。应用联调时另将 simple-tunnel 的 client.js、server.js、package.json、src 及其 test/fixtures 下的 tls-ca.pem、tls-server.pem、tls-server-key.pem 作为 `simple-tunnel/` 子目录复制。不要使用部署凭据或复制实际配置。
- 仅在所有检查结束后清理本次任务创建的容器、临时卷、源码副本及缓存。保留交付文件，不用真实系统服务代替测试夹具。

## 包、协议和平台

```bash
set -euo pipefail
export CARGO_NET_OFFLINE=true
unset UU_TRANSPORT_APPLICATION UU_SIGN_KEY
cargo fmt --all -- --check
cargo check --locked --workspace --all-targets
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace --all-targets
RUSTDOCFLAGS=-Dwarnings cargo doc --locked --workspace --no-deps
cargo build --locked --workspace --release --bins --examples
BIN="${CARGO_TARGET_DIR:-target}/release"
TARGET=$(rustc -vV | sed -n 's/^host: //p')
bash tests/network-only.sh "$TARGET" "$BIN"
"$BIN/uu-client" check-config --config examples/client.toml
"$BIN/uu-host" check-config --config examples/host.toml
"$BIN/uu-client" check-config --config examples/direct-client.toml
"$BIN/uu-host" check-config --config examples/direct-host.toml
```

- [网络依赖检查](../tests/network-only.sh)检查目标架构、依赖闭包与系统库。另检查 crates 下各 src/ 的模块声明和运行入口，确认没有桌面、桌面升级、终端、文件访问、键鼠、采集及媒体处理器。编译期检查和运行时协商检查不能互相代替。
- [纯数据协商](../crates/uu-rtc/tests/peer.rs)断言只有 application section；拒绝额外媒体段及证书不匹配。通过真实 SCTP 和 DTLS 进行 192 × 16 KiB 有序回传。
- [虚拟 NAT](../crates/uu-rtc/src/nat_tests.rs)在内存网络里建立两个不同 LAN、两个 NAT 和 STUN/TURN 服务。不强制中继，检查两端的 server-reflexive 候选、实际选中的路径及 DataChannel 数据。端点独立 NAT 走直连，对称 NAT 走中继。不要将测试地址配置到系统网卡或访问外网。
- [TURN 夹具](../crates/uu-rtc/examples/relay-fixture.rs)测试 Binding、认证分配、双向载荷及 TLS 错名拒绝；`--all-targets` 会包含 example 的测试。
- [映射测试](../crates/uu-mapping/tests/mapping.rs)覆盖双向 FIN、慢读、单槽队列、多流隔离、错误、超时、撤销、代次和排空。身份及信令夹具覆盖过期、授权失败、WSS 信任、会话隔离和心跳。

## 账号与信令联调

使用默认源码构建，不传入真实账号或应用参数。以下命令在只有 lo 的一次性 Linux 容器里运行。独立读码检查需要测试工具 `zbarimg`；本次使用 Debian bookworm 的 zbar-tools 0.23.92，禁止 DBus 和图形窗口。其依赖不属于 Rust 服务，也不进入无头运行根目录。脚本清除 UU 变量，生成测试 CA 与合成票据。

```bash
set -euo pipefail
python3 -IB tests/direct.py "$BIN" --default-only --decode-qr --trickle-only --tunnel simple-tunnel
python3 -IB tests/direct.py "$BIN" --default-only --retry-card
python3 -IB tests/direct.py "$BIN" --default-only --decode-qr --expire-gathering
for mode in udp tcp tls; do
  python3 -IB tests/direct.py "$BIN" --mode "$mode" --decode-qr --tunnel simple-tunnel
done
```

[direct.py](../tests/direct.py) 的 HTTPS 服务独立校验方法、路径、应用字段、签名、实际登记信息、确认顺序和账号请求，拒绝错误签名。配合[房间夹具](../crates/uu-signaling/examples/direct-fixture.rs)核对 WSS 房间授权、上线、控制附件及 SOAC 路由。不会启动 Unix 身份服务。主机首次建房返回纯文本 503，检查退避；设备在收到上线确认前后分别返回离线和在线。

- `--default-only`：两端均不写 `sign_key`，不给 `UU_SIGN_KEY`。不加此参数时，另验证错误配置遭拒、环境覆盖和空环境值回退。无控制终端的登录必须在发 HTTPS 请求前失败，保存的账号不能含应用密钥。
- 默认检查只有主机申请卡片上传令牌，文件请求不带账号凭据，上传内容与内置 PNG 逐字节相同，返回的地址由主机签名提交。成功后启动服务和重新建房不重复上传，`card_attempts=1`。
- `--retry-card`：让首次卡片提交返回 503，建房后挂起补传响应，等映射完成 HTTP 和二进制交换后再放行。检查卡片最终发布成功且 `card_attempts=2`。
- `--decode-qr`：将伪终端实际收到的 UTF-8 字符按上下两个模块还原为内存灰度图，用 ZBar 解码并逐字核对**本次随机挑战**，通过后才允许模拟确认。不加此选项只检查完整字符矩阵，不能声称独立解码。
- `--trickle-only`：从 SDP 删除所有候选，主机在 offer 之前收到独立候选，客户端在 answer 后接收候选。必须实际完成数据交换。单独的 `--expire-gathering` 场景在两端发出 UDP 分配请求、都还在协商时撤销主机授权；不应等到建链超时才处理撤销。
- 正常联调验证 HTTP 和二进制回声，在途离场后重新申请房间、核对旧业务没重放，再在有活动上传时通过独立 CLI 触发 1120，要求监听消失及活动、建链、排空流归零。Linux 的 `--tunnel` 加入两个 Node 进程；Mac 临时副本使用 `--native-loopback` 且不加 `--tunnel`。

### 独立验证打包默认值

只在一次性 Linux 容器的副本中使用与源码默认值**不同**的公开合成值和固定回环源。需要 OpenSSL 3；`CARGO_TARGET_DIR` 指向可丢弃的临时卷。下例使用单独的构建目录，生成只用于本次回环测试的 HTTPS 身份。程序只内置公开证书和合成应用参数，测试服务端的私钥不在程序中。不要在工作树执行。

```bash
set -euo pipefail
test -n "$CARGO_TARGET_DIR"
issuer=$(mktemp -d "$CARGO_TARGET_DIR/issuer.XXXXXXXX")
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -noenc -days 1 \
  -subj '/CN=offline.local' -addext 'subjectAltName=IP:127.0.0.1' \
  -addext 'basicConstraints=critical,CA:FALSE' \
  -keyout "$issuer/key.pem" -out "$issuer/server.pem"
profile=$(mktemp /tmp/uu-synthetic-profile.XXXXXXXX)
python3 -IB - "$profile" "$issuer/server.pem" <<'PY'
import json, sys
from pathlib import Path
app=json.loads(Path("crates/uu-identity/src/loopback.json").read_text())
app.update(issuer={"https":"https://127.0.0.1:18443"},sign_key="uu-transport-packaged-fixture-v1",
           api_ca_pem=Path(sys.argv[2]).read_text())
Path(sys.argv[1]).write_text(json.dumps(app))
PY
UU_TRANSPORT_APPLICATION="$profile" cargo build --locked --offline --workspace --release --bins --examples --target-dir "$CARGO_TARGET_DIR/standalone"
unlink "$profile"
BIN="$CARGO_TARGET_DIR/standalone/release"
python3 -IB tests/direct.py "$BIN" --default-only --expect-packaged-default --issuer-fixture "$issuer" \
  --decode-qr --trickle-only --mode tls --tunnel simple-tunnel
```

`--issuer-fixture` 仅供 Python 签发端定位合成证书和私钥，**不传给待测程序**。两端执行不带 `--config` 的 `login`、`devices` 和本地 `status`，主机和客户端的默认记录不能串用。`run` 仍需 TOML 指定路由，但不写应用信息、账号 API 信任文件、签名值、设备名或状态文件。确认输出 `configless_login=true`。只用 `--expect-packaged-default` 时，测试通过配置指定测试 CA 和状态路径。它能验证固定源与默认签名值，不能验证无配置首登。

### 正式应用参数离线契约检查

先按[独立验证打包默认值](#独立验证打包默认值)中的 OpenSSL 命令准备临时 `issuer` 目录、`server.pem` 和 `key.pem`。在临时源码副本中从[正式应用描述](../crates/uu-identity/src/netease.json)另生成两份构建输入。不要改动源文件，夹具还要用它独立核对元数据、默认签名值和控制附件。下例要求 `CARGO_TARGET_DIR` 为临时卷中的绝对路径。

```bash
set -euo pipefail
profiles=$(mktemp -d "$CARGO_TARGET_DIR/profiles.XXXXXXXX")
python3 -IB - "$profiles" "$issuer/server.pem" <<'PY'
import json, sys
from pathlib import Path
out, cert = map(Path, sys.argv[1:])
app = json.loads(Path("crates/uu-identity/src/netease.json").read_text())
(out / "explicit.json").write_text(json.dumps(dict(app, issuer="loopback")))
fixed = dict(app, issuer={"https": "https://127.0.0.1:18443"}, api_ca_pem=cert.read_text())
(out / "fixed.json").write_text(json.dumps(fixed))
PY
for kind in explicit fixed; do
  UU_TRANSPORT_APPLICATION="$profiles/$kind.json" cargo build --locked --offline \
    --workspace --release --bins --examples --target-dir "$profiles/$kind"
  unlink "$profiles/$kind.json"
done
EXPLICIT="$profiles/explicit/release"
FIXED="$profiles/fixed/release"
```

Linux 隔离容器：第一条验证包内默认值，第二条另验错误签名、环境覆盖和空环境值回退。固定源两轮都要求 `configless_login=true` 和 `qr_decoded=true`。

```bash
python3 -IB tests/direct.py "$EXPLICIT" --contract netease --default-only --trickle-only --decode-qr --tunnel simple-tunnel
python3 -IB tests/direct.py "$EXPLICIT" --contract netease --mode tls --decode-qr --tunnel simple-tunnel
python3 -IB tests/direct.py "$EXPLICIT" --contract netease --default-only --decode-qr --expire-gathering
for mode in direct tls; do
  python3 -IB tests/direct.py "$FIXED" --contract netease --default-only --expect-packaged-default \
    --issuer-fixture "$issuer" --decode-qr --trickle-only --mode "$mode" --tunnel simple-tunnel
done
```

获准的 macOS 原生副本使用本机编译的 `EXPLICIT` 和 `FIXED`。这里不启动 Node；不加 `--decode-qr` 时只核对字符矩阵。

```bash
python3 -IB tests/direct.py "$EXPLICIT" --native-loopback --contract netease --default-only --trickle-only
python3 -IB tests/direct.py "$FIXED" --native-loopback --contract netease --default-only --trickle-only \
  --expect-packaged-default --issuer-fixture "$issuer"
```

这组夹具发放不含 `exp` 的合成授权，主机建房只返回 `signaling_server`，客户端加入只返回 `signaling_list`，避免两个字段互相掩盖解析缺陷。两端必须实际完成信令和转发。输出的 `route` 是双端验证过的隔离选路，不是网易网络上的直连或中继。

### Linux SSH 首登与无终端冷启动

[headless.py](../tests/headless.py) 必须分两次在**不同**的 Docker 容器执行。均为 `--rm --init --network none`，不发布端口，不挂载真实用户目录，不需要特权容器。使用相同测试包、只含源码副本的测试目录、独立的 HTTPS/WSS 服务和一个临时卷。用绝对路径 `STATE` 指向卷内尚不存在的子目录。两次容器之间仅通过此目录交接合成设备授权和模拟签发端的独立记录。默认回环契约的测试令牌有效期为 600 秒；正式参数派生契约不含 `exp`。

1. 首个测试容器准备 OpenSSH 客户端与服务程序、专用非 root 用户 `uu-qr-test`（家目录 `/home/uu-qr-test`）、sshd 权限分离用户和 `/run/sshd`。均只在临时容器内准备，不启动系统 SSH 服务。确认 `sshd`、`ssh`、`ssh-keygen`、`zbarimg` 在 PATH。执行：

   ```bash
   python3 -IB tests/headless.py "$BIN" enroll "$STATE" --tunnel simple-tunnel
   ```

   夹具在回环启动限定单个命令的 OpenSSH，生成一次性测试密钥、固定主机公钥，使用 `ssh -tt`。解码经 SSH 传输的二维码，核对授权响应及账户文件权限。无配置场景下，非 root 用户只收到二进制和 SSH 测试公钥，不提供 TOML 或账号服务 CA 文件。在宽松 umask 下核查 0700 目录和 0600 账号及锁文件，并用相同 UID 在不同工作目录、不带 TTY 执行 `status`，确认无网络请求。结束后销毁该容器。

2. 在新容器中准备相同二进制和源码副本、Node、ldd、chroot、zbarimg。无需 sshd 或前一个容器的密钥。执行：

   ```bash
   python3 -IB tests/headless.py "$BIN" resume "$STATE" --tunnel simple-tunnel
   ```

   主机只带动态加载器、libgcc_s、libc、libm 运行；根目录无终端、图形库或系统服务。确认冷启动零登记、零扫码，客户端看到设备在线；传输中撤销主机授权，另一个 CLI 经本地 PTY 重新扫码，原守护进程恢复。检查 HTTP 请求顺序、二进制接入次数、主机 fd、两侧流数量、状态文件和端口回收。这里是跨容器复制合成授权后在新的 chroot 中启动，不是同一 UID 的原地重启或物理断电实验。

验证无配置测试包时，使用该包的 `BIN`，在两个容器中提供同一临时签发端目录，并在**两条命令末尾**加 `--expect-packaged-default --issuer-fixture "$issuer"`。正式参数派生包使用 `BIN="$FIXED"`，两步还要加 `--contract netease`。两步都应输出 `configless_login=true`。`headless.py` 不使用 `--default-only`。普通源码回环构建不加上述选项。完成后销毁临时卷，包括临时测试证书、私钥和合成授权。

## Provider 模式回归

在隔离 Linux 容器的副本根执行，要求 Node `^24.22.1 || ^26.12.1`。保持 18080、18081、18082、40512、39821、8080 可供测试使用。每轮在新的临时目录签发测试身份和证书。

```bash
for mode in direct udp tcp tls; do
  python3 -IB tests/acceptance.py "$BIN" "$mode" --tunnel simple-tunnel
done
```

[进程检查](../tests/acceptance.py)通过真实 client.js → uu-client → uu-host → server.js 转发 HTTP。它校验随机实例与请求标识、目标记录、错误凭据、目标限制、业务服务首发、半关闭和并发传输。第二条独立命名服务的二进制回声测试不经过 Node。direct 还核验在途流中断、强杀后恢复、重复进程拒绝、仅信令故障时的有限排空和旧代不重放。三种 relay 模式都要求选中中继；本地中继程序只在回环地址运行。

不带 `--tunnel` 时，测试直接连接 Rust 映射，HTTP 使用随机回环端口，不启动 Node。Mac 原生回环只在获准的临时源码/状态目录中执行。Node 自身的测试按其 CONTRIBUTING.md 使用独立容器运行；原生界面按同一文档单独验证。

## Mac 到 Linux 的隔离检查

在获准的 Mac 原生临时副本中，准备 Mac release 目录（含 uu-client）和 Linux ARM64 release 目录（含 uu-host、examples/uu-fixture、examples/direct-fixture、examples/relay-fixture）。确认本机回环端口 18080 可用，不接管已有监听。OrbStack 中应已有 `node:24-bookworm`，夹具使用 `--pull=never --network none --rm`，不发布端口。测试脚本和二进制均取自本次受控副本，使用源码默认回环包。

```bash
python3 -IB tests/mac_linux.py "$MAC_BIN" "$LINUX_BIN"

# 仅在明确获准在 Mac 运行隔离 Node 客户端时执行。SIMPLE_TUNNEL 为项目源码目录。
python3 -IB tests/mac_linux.py "$MAC_BIN" "$LINUX_BIN" --tunnel "$SIMPLE_TUNNEL"
python3 -IB tests/mac_linux.py "$MAC_BIN" "$LINUX_BIN" --tunnel "$SIMPLE_TUNNEL" --direct-account

# 正式参数专项：改用两端上述 EXPLICIT 回环构建，不能用 FIXED 或 dist。
python3 -IB tests/mac_linux.py "$MAC_EXPLICIT" "$LINUX_EXPLICIT" \
  --tunnel "$SIMPLE_TUNNEL" --direct-account --contract netease
```

[跨平台夹具](../tests/mac_linux.py)只将合成身份接口、回环 WSS 和本地 TURN/TLS 的测试端点经容器标准流连接，控制消息用于发起故障及核对状态，不代转业务请求。Linux 的 8080 只在容器回环可见。不加 `--tunnel` 时，Mac 入口由 uu-client 直接监听，Linux uu-host 直连 8080，只验证 Rust 双端。

增加 `--direct-account` 后不创建 provider socket。Mac 客户端与 Linux 主机分别在 PTY 执行登录，经独立合成 HTTPS 服务验证登记、应用签名、设备在线及重新建房。二维码检查针对完整字符矩阵；独立解码见 Linux SSH 专项。两端实际使用信令返回的 ICE，不另行注入完整票据。Mac 和隔离容器使用相同的 WSS、TURN 端口号，若端口被占用则停止测试。

加 `--tunnel` 时，[四进程检查](../tests/four_process.py)分别复制 Node 入口和所需源码到临时目录。Mac 客户端只用公开测试 CA，Linux 服务端只用公开测试证书和测试 key；每轮生成独立的合成认证值。Mac 进程使用隔离 HOME、TUNNEL_ENV、TUNNEL_STATE_DIR，不继承真实 Node 启动选项。Mac 侧要求支持的 Node 版本及系统 lsof。

1. Mac 的 client.js 监听 18080。uu-client 选用一个固定的空闲回环端口，重连后仍在同一端口接入。Linux 的 uu-host 仅连 39821 上的 server.js，出口只允许 127.0.0.1:8080。两端 Node 的连接上限设为 1，心跳超时为 5 秒。
2. 验证第一个 HTTP 200 的实例和随机请求标识。再发一条已声明长度但尚差一个字节的响应，确认首段已到达、双端各有一条活动流后，只在 Linux 隔离容器内暂停本次测试中继。客户端必须观察到复位或明确的正文截断，超时不算成功。
3. 等两端释放旧流。中断期间先确认仍能连到 Mac 的 Node 监听，再发独立请求，断言读不到 HTTP 响应且目标无相应记录。恢复中继后，等待双端代次递增及重新选中中继，用新标识复验。检查 Linux 请求序列，排除旧业务重放。
4. 比较四个进程 PID 和排空后的文件描述符数量。输出数组 `pids` / `fds` 的顺序为 Mac Node、Mac Rust、Linux Node、Linux Rust；`generation` / `failed` / `streams` 为 Mac Rust、Linux Rust。要求仅断线流记为失败、无残留流且描述符数不高于基线。退出后验证业务端口可重新监听、状态文件清除、Mac 临时目录和容器移除，最后才报告 `passed`。

上述各项均为隔离的离线检查，不是网易身份、实际中继或公网互通的证明。

## 真实 UU

离线脚本不访问真实 UU 服务。正式发行包内置[应用描述](../crates/uu-identity/src/netease.json)，真实设备登记、扫码授权、纯数据 SDP 与信令、实际 P2P 或中继路径及跨网络映射必须在用户明确确认并参与的专用测试中单独验收。开始前先确认：

- 使用的 Mac 与 Linux 测试环境、专用 UU 账号、允许的网络范围、测试时段和是否需要清理账号内测试设备。主机登录和运行可能更新测试设备的卡片背景，须事先确认允许该写入。
- 不在日志、终端回显重定向、仓库、截图或验收报告里保存二维码内容、登录票据、账号令牌、密钥、完整 SDP/ICE 凭据或真实设备标识。
- 只保存布尔状态、脱敏的实例/请求随机标识、会话代次、`route` 类别（`p2p`/`relay`）和经目标服务确认的请求记录。

建议按以下顺序人工联调并逐项记录：

1. Linux 无头主机（一次性容器或专用主机，非 root 用户、隔离 `HOME`/`XDG_STATE_HOME`、无显示环境）通过带 PTY 的 SSH 执行 `uu-host login`；用手机上的 UU 远程 App 扫码并确认，随后执行 `status` 确认 `authorized`，检查目录 0700、账号/锁文件 0600。
2. 写入显式转发规则后，用独立于 SSH 会话的进程管理器启动 `uu-host run --config host.toml`。执行 `uu-host status --config host.toml`，确认 `signaling=online`、`session=waiting_peer`，退出 SSH 后确认进程仍在。刷新官方 UU 远程的设备列表，核对主机卡片上的「该设备仅支持端口映射」是否完整可读。记录客户端平台与版本，不以接口成功代替实际展示。
3. macOS 客户端执行 `uu-client login` 和 `uu-client devices`，确认设备列表出现刚上线的主机且在线；把返回的主机设备 ID 写入客户端配置并启动客户端，确认进入 `connected` 和 `route`。
4. 用 simple-tunnel 四进程接线验证端到端：Mac `127.0.0.1:18080` → `client.js` → 回环映射 → `uu-client` ⇄ UU 网络 ⇄ `uu-host` → `127.0.0.1:39821` → `server.js` → Linux 目标服务 `127.0.0.1:8080`，核对实际 HTTP 响应、随机请求标识及目标服务日志各一次。
5. 业务请求前后都检查双端 `route`、会话代次、活跃流和收发字节数。分别记录自然直连和使用服务端下发的 TURN 选路。若另获准模拟直连受限，只在本次临时 Linux 网络命名空间限制直连检查，保持服务下发的 ICE 配置不变，测完撤销。不将单侧状态、端口猜测或本地 TURN 夹具作为真实中继证据。
6. 重启两端进程及容器冷启动，确认使用已持久化授权直接上线，不重复登记或扫码。正常重扫、服务端撤销和删除设备是不同操作。只有实际观测到 1120 才能将此错误码记为通过；收到 `expired` 时单独记录。获准撤销后应检查旧会话停止、原设备重新扫码恢复、旧请求不重放。没有单独退出入口时，不默认删除或解绑设备。
7. 结束时仅清理本次创建的容器、临时状态和临时测试文件；在验收记录中区分已通过、未完成、未验证和外部受阻的项目。

真实联调不得读取或复用其他应用的账号状态、真实用户密钥或其他机器的配置。为内层 TLS 及出口认证单独生成一次性测试材料，不用仓库中的公开测试私钥。结果按[真实联调记录](acceptance.md#真实-uu-联调)与离线验收分开归档。
