# 离线验证和真实联调

## 依赖、构建和单元测试

在一次性 Linux 容器的源码副本中执行。安装有 OrbStack 时使用 `docker --context orbstack`。准备 Rust 1.100.1（含 rustfmt 和 Clippy）、系统工具链、Python 3.10+ 和 OpenSSL。依赖准备只执行 `cargo fetch --locked --target <目标三元组>`，之后离线构建、检查和运行。不要挂载用户的状态目录。

```sh
unset UU_TRANSPORT_APPLICATION UU_SIGN_KEY
export CARGO_NET_OFFLINE=true
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace --all-targets
cargo build --locked --workspace --bins --examples
for program in uu-host uu-client; do
  bash tests/network-only.sh "$(rustc -vV | sed -n 's/^host: //p')" target/debug "$program"
done
```

[CI](../.github/workflows/ci.yml) 使用源码默认的合成应用，同时运行 Chromium 独立端到端检查和 `uu-client` 互通检查，并在 macOS 上测试和打包 `uu-client`。交叉验证 x86_64 时加 `--target x86_64-unknown-linux-gnu`，并提供目标链接器、加载器及相应的 Cargo runner。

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

[client.py](../tests/client.py) 启动一对真实的 `uu-host` 和 `uu-client` 进程、[合成账号服务](../tests/direct.py)和用 Python 独立实现的 [WSS 房间](../tests/room.py)，只需要 Python 3.10+ 和 OpenSSL。被测主机由 `--host` 指定，**发布前必须使用从 v0.1.0 标签单独构建、不含本次改动的主机**，同一份源码构建的两端互通不能证明兼容已安装的主机。在 `--network none` 的一次性容器中运行：

```sh
cargo build --locked --release -p uu-client -p uu-host
cargo build --locked --release -p uu-rtc --example relay-fixture
run() { python3 -IB tests/client.py "$@" --host "$HOST" --client target/release/uu-client --relay target/release/examples/relay-fixture; }
run login && run faults && run far --route udp && run frozen --route tcp
for route in direct udp tcp tls; do run traffic --route "$route"; done
```

| 分组 | 覆盖 |
| --- | --- |
| `login` | 版本与能力、二维码只写入管道、取消与互斥、登录后自动连接、设备列表与离线设备、实例互斥、运行中授权失效、连接中更换登录、看不到设备的账号、退出登录、不重复登记、日志不含账号内容。加 `--decode-qr`（需 `zbar-tools`）独立解码二维码 |
| `traffic` | 实际路径报告、会话建立前接入的连接、并发双向大流量逐字节比对、应用先关闭写方向、慢读、大上传、数百条短连接、目标拒连与恢复、描述符和主机流回收 |
| `faults` | 主机被强制结束、只丢失一端信令、账号看不到设备、主机拒绝或不应答、恢复后只有新请求到达目标、正常结束后主机立即重新上线、停止后无监听 |
| `far` | 客户端到 TURN/UDP 服务器的往返为 150 毫秒时，首次协商即成功 |
| `frozen` | TURN/TCP 路径在大量上传时无声中断、写入被阻塞，客户端仍能发现并在新路径上恢复。容器需加 `--sysctl net.ipv4.tcp_wmem="4096 16384 65536"` |

[four_process.py](../tests/four_process.py) 再加上 simple-tunnel 的两端，经它的桌面控制接口启动全部进程，验证内层 TLS、认证、四种入口方式、出口目标限制、故障恢复和停止清理。`--tunnel` 指向 simple-tunnel 源码副本，需要受支持的 Node.js：

```sh
for group in "proxy --route direct" "proxy --route tls" recovery; do
  python3 -IB tests/four_process.py $group --host "$HOST" --client target/release/uu-client \
    --relay target/release/examples/relay-fixture --tunnel /path/to/simple-tunnel
done
```

两组脚本也可以直接在 Mac 上运行，被测主机同样由 v0.1.0 标签的源码在本机构建。macOS 没有网络命名空间，隔离依靠源码默认的合成应用，它只连接回环地址。需要链接 OpenSSL 1.1.1 及以上的 Python 3.10+，系统自带的 `openssl` 即可生成测试证书。使用独立的 `HOME` 和临时目录。`frozen` 依赖 Linux 的发送缓冲设置，只能在容器中运行。

证书指纹不符、消息边界、背压和会话更换的窄范围检查在各 crate 的 `tests/viewer.rs` 中。以上全部使用合成账号和回环网络，不能证明与网易服务或官方客户端的实际互通。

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
