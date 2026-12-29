# UU 独立端到端检查

按[测试准备](testing.md)隔离依赖、账号、环境和网络。以下单项命令从 `transports/uu/` 的临时源码副本运行。与代理内核、线路监管和 Cloudflare 的组合见[四进程与双线路检查](../../../docs/uu-e2e.md)。

## 独立 WebRTC 端到端检查

使用 [UU 工作流](../../../.github/workflows/uu.yml) 的 `--network none` 容器、非特权浏览器用户和用户命名空间配置。将 `CHROME` 指向 Chromium headless shell，`BIN` 指向 `bin/test-uu` 构建的调试目录，包含 `uu-host` 和 `examples/` 下的 `direct-fixture`、`relay-fixture`、`viewer-fixture`。

```sh
python3 -IB tests/answerer.py "$BIN" --chromium "$CHROME" || exit 1
python3 -IB tests/acceptance.py "$BIN" --chromium "$CHROME" --route direct --retry-card || exit 1
for route in udp tcp tls; do
  python3 -IB tests/acceptance.py "$BIN" --chromium "$CHROME" --route "$route" || exit 1
done
```

- **浏览器应答**：[独立应答端](../tests/answerer.js)选择主动 DTLS 角色，核对主控使用奇数通道与准确的流键。初始化、Echo、映射确认和真实 TCP 数据分开验证。错误证书指纹必须导致零条通道建立。
- **浏览器发起**：[独立主控](../tests/viewer.js)生成 Offer、数据通道和映射帧，不复用主机编码器。核对实际候选对、增量候选、并发回显、目标拒绝、错误通道、错误指纹和重新上线。中继场景使用本地 TURN。
- **设备和身份**：[合成服务](../tests/direct.py)核对登记、签名、终端二维码、登录、设备列表和建房。上传的卡片必须与仓库 PNG 完全一致。`--retry-card` 让首次上报失败，延迟补传响应，检查映射仍可用且确认后不重复上传。

### 不带任何配置的固定源包

不要用发行二进制跑登录测试。用 [packaged.py](../tests/packaged.py) 在临时目录生成指向回环的专用描述和证书，保留测试脚本与 `crates/uu-identity/src/netease.json`、设备卡片的相对位置。

```sh
python3 -IB tests/packaged.py /tmp/test-issuer
WATARU_UU_APPLICATION=/tmp/test-issuer/application.json \
  cargo build --offline --locked --workspace --bins --examples --target-dir /tmp/fixed
```

标准 ICE 需要非回环接口，使用无外网默认路由的专属 Docker internal 网络。只在本次一次性测试容器中信任 `/tmp/test-issuer/server.pem`，不得改动宿主机信任。通过同一内部网络的另一容器提供 TCP echo 端口 18081 时，可加 `--lan <测试容器名>` 检查 Linux 侧解析与转发。

```sh
python3 -IB tests/acceptance.py /tmp/fixed/debug --chromium "$CHROME" --issuer /tmp/test-issuer
```

## uu-client 与主机互通

[client.py](../tests/client.py) 使用真实的主控和主机进程、合成账号服务和 [WSS 房间](../tests/room.py)。在 `--network none` 容器中执行；冻结场景需要容器参数 `--sysctl net.ipv4.tcp_wmem="4096 16384 65536"`。

```sh
set -e
export CARGO_TARGET_DIR="$PWD/target"
cargo build --offline --locked --release -p uu-client -p uu-host
cargo build --offline --locked --release -p uu-rtc --example relay-fixture
run() {
  python3 -IB tests/client.py "$@" --host target/release/uu-host \
    --client target/release/uu-client --relay target/release/examples/relay-fixture
}
run login
run expiry
run credit
for route in direct udp tcp tls; do run traffic --route "$route"; done
run far --route udp
run far-host-150 --route udp
run far-host-300 --route udp
run faults
run frozen --route tcp
```

| 分组 | 核对项 |
| --- | --- |
| `login`、`expiry` | 登录取消、授权和实例互斥、重新授权与退出、设备列表、日志不泄露账号内容；过期时在途连接失败，不自动扫码或重放。 |
| `credit` | 在目标暂停读取 24 MiB 上传时验证另一条流仍能回显，放行后核对总字节、摘要、会话代次与授信计数。 |
| `traffic` | 实际路径、并发大流量逐字节比对、慢读、半关闭、短连接、拒连恢复与资源回收。 |
| `far`、`far-host-150`、`far-host-300` | 分别只延迟主控（往返 150 ms）或主机（往返 150、300 ms）到 TURN/UDP 的路径，首次协商须选中中继并完整传输 1 MiB。 |
| `faults`、`frozen` | 进程退出、信令丢失和 TURN/TCP 发送阻塞；恢复后只交付新请求。 |
| `soak` | 可选 Linux 长测：`run soak --seconds 1800 --route direct` 或 `--route tls`，比对长短连接载荷和相同活动连接数下的 CPU、常驻内存及描述符。 |

## 真实 UU

仅在另行授权、用户参与且有独立恢复途径时执行。使用指定设备和专用测试身份，二维码由用户在受控终端确认。不要读取其他程序的授权或改变在用线路。

1. **官方主控 → Linux**：运行待验固定源包，核对登录后目录 0700、授权文件 0600、房间上线状态。分别映射 Linux 本机和另一台测试主机的服务，核对实例标识、并发数据和路径。
2. **Mac 主控 → Linux**：使用 [Mac 构建脚本](../scripts/package-macos.sh)生成的服务版组件和独立状态目录。核对设备、会话、指定目标与业务响应；重启确认无需重复登录。按授权范围验证退出或断开后在途请求失败，新会话只处理新请求。
3. **Mac 主控 → 官方 macOS**：按[被控端检查](official-macos.md)单独验证。设备占用时不要抢占。直连和中继按实际候选对记录，不用一条路径的成功替代另一条。
4. 停止本次测试进程，按原管理方式恢复受影响线路并复验。不要自动解绑设备。

## 构件依据

记录受验源码、构件摘要、原生架构、工具版本、应用描述类型、对端、路由和退出结果。区分合成控制面、独立浏览器和真实服务。只保留脱敏结论与计数，不记录二维码、令牌、真实设备标识、SDP 或 ICE 凭据。
