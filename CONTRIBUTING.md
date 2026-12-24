# TwinFerry 开发和验证

[仓库指引](AGENTS.md) · [产品文档](docs/README.md) · [六层数据路径](docs/routing.md) · [验收索引](docs/acceptance/README.md)

## 工作区和环境

从仓库根执行命令。开发与兼容检查需要完整 Git 历史和 `legacy/uu-transport/v0.1.0` 标签；运行不需要旧仓。内核使用 CommonJS、Node.js `^26.15.1` 和内置模块，不需要 npm 安装。UU 使用 Rust 1.100.1 和独立 Cargo.lock；Linux 身份工具有自己的 manifest 和锁文件。Mac 应用与系统扩展使用 Swift 6 / SwiftPM，最低部署版本为 macOS 14。构建脚本和集成检查还使用 Bash、Python 3 和 C 工具链。

使用专属一次性容器、只读源码挂载或源码副本，临时产物和缓存不要写回工作区。装有 OrbStack 时显式使用 `docker --context orbstack`，否则沿用当前 context。依赖准备与实际断网检查分离。只用 `core/test/fixtures/` 的公开测试材料和测试时生成的身份；不得挂载私人配置、真实 `tunnel.env`、账号目录或服务凭据。测试时隔离 HOME、XDG_STATE_HOME、TUNNEL_ENV、TUNNEL_STATE_DIR 等位置。网络故障、TUN 和路由只在独立 Linux 网络空间实验。检查完成清理本次创建的容器、临时卷和镜像。

## 验证命令

对源码副本运行。例如在 Bash 中执行：

```bash
set -eo pipefail
engine=(docker)
if [[ -d /Applications/OrbStack.app ]]; then engine+=(--context orbstack); fi
unset DOCKER_DEFAULT_PLATFORM
image=node:26.15.1-bookworm
run_core() {
  COPYFILE_DISABLE=1 tar --format=ustar -cf - \
    bin/test-{core,policy,dns} core/{*.js,package.json,src,test,bin/tunnel,tunnel.env.example} \
    networking rules tests/{policy,dns} |
    "${engine[@]}" run --rm --init -i --network none -w /tmp/project \
      --env-file .github/scripts/isolated.env "$image" \
      bash -ec 'tar xf -; node --version; exec "$@"' -- "$@"
}
run_core bin/test-core
run_core bin/test-policy
run_core bin/test-dns
```

打包、CI 和原生测试锁定 [Node.js 26.15.1 LTS](packaging/runtime/lock.json)，不以其他系列代验。内核跨模块回归为 `npm --prefix core test`，等价于 `bin/test-core`。以下是单项检查，在容器副本中先 `cd core`，避免只检查语法或把模拟服务当作真实网络。

| 验证范围 | 命令 |
| --- | --- |
| TLS 入口、拨号、证书、ALPN 与授权前副作用 | `node --test test/tls-transport.test.js test/tls-security.test.js` |
| AUTH、控制帧、截断、背压与双向关闭 | `node --test test/tunnel.test.js` |
| 建链、取消、目标交接与 DNS | `node --test test/client-tunnel.test.js test/server-cancel.test.js test/dns.test.js` |
| 固定 TCP 入口、出口目标限制、自指、半关闭与映射恢复 | `node --test test/fixed-forward.test.js` |
| HTTP 逐请求路由、并发顺序、停顿、提前响应和 CONNECT | `node --test test/http-proxy.test.js test/http-failure.test.js` |
| 真实角色进程、代理协议和大流量 | `node --test test/e2e.test.js` |
| 两种 TCP 通路的身份、故障、恢复、资源和慢读行为 | `node --test test/recovery.test.js` |
| 后台启动、状态、退出、退避与重启 | `node --test test/supervision.test.js` |
| 本地控制桥与实例交接 | `node --test test/desktop-control.test.js test/desktop-supervision.test.js` |
| 内置 UU 组件的预检、启动顺序、崩溃与断线恢复、失败归因、登录和停止 | `node --test test/desktop-uu.test.js` |
| 代理及固定建链检查、事件、流量与排空 | `node --test test/desktop-probe.test.js test/desktop-metrics.test.js` |
| 单文件语法 | `node --check client.js`、`bash -n bin/tunnel`、`bash -n tunnel.env.example` |
| 多线路入口、学习、切网与按应用真实落点 | `node --test test/routing.test.js test/route-selection.test.js test/bridge.test.js` |
| 组件退出、会话恢复和诊断归因 | `node --test test/transports*.test.js` |
| UDP、IP、能力协商与主动取消 | `node --test test/packet*.test.js` |

`bin/test-policy` 验证规则、双栈投影和数据库；`bin/test-dns` 含内核 DNS 队列测试与真实进程解析路径。旧端的 TCP 兼容和解析分别见[协议复现](docs/acceptance/protocol.md#复现)、[DNS 复现](docs/acceptance/dns.md#复现)。Git 工作区另查 `git diff --check`、`git diff --cached --check`。

### UU 和四进程

按[离线环境说明](transports/uu/docs/testing.md)准备锁定的 Rust 依赖、回环主控端、合成房间和旧主机。以下在临时 Linux 副本内执行，Cargo 输出设置为独立临时位置：

```bash
bin/test-uu
bin/test-integration
```

前者包含如下检查和回环二进制、样例构建以及 ELF 依赖核对：

```bash
cargo fmt --manifest-path transports/uu/Cargo.toml --all -- --check
cargo clippy --locked --manifest-path transports/uu/Cargo.toml --workspace --all-targets -- -D warnings
cargo test --locked --manifest-path transports/uu/Cargo.toml --workspace --all-targets
```

后者从标签独立构建旧主机，不能以当前源码替代。若容器不带 Git 或 Rust，使用 [integration.yml](.github/workflows/integration.yml) 的 `--binaries` 输入。加入 `--tun-helper` 和 `--quic` 必须先具备专用设备、网络权限和相应依赖。新旧主机在上传窗口方面的差异见 [UU 验收](docs/acceptance/uu.md)。Rust 默认应用描述只连接本地实验环境；发行包不用于合成账号登录。

### 网络、恢复和资源

- [bin/test-network](bin/test-network) 运行 tc netem、真实 Linux TUN、UDP、QUIC、长时中断与性能测试。按[容器说明](docs/acceptance/network.md#复现)准备复现环境。单独检查 Linux 虚拟接口可运行 `tests/network/linux-lab`，它自动在独立容器中准备工具和执行测试。
- `bin/test-network performance policy` 对照单线路使用策略后的入口；`performance rules` 检查真实规则表的冷加载、热查询与双栈投影。TCP 两种模型各自使用一或两个中间转发器，不替代真实 UU 和 cloudflared。
- `bin/test-network soak 1800`、`soak-udp 1800`、`packet 1800` 按固定工作集持续统计。区分实际载荷和重传，比较相同工作集下的 CPU、RSS、FD 和往返耗时。测试桥只负责投递系统侧字节，不能代替实际 Apple 网络接管。
- [Cloudflare 隔离检查](docs/transports.md#离线验证)使用官方程序和本地 WSS。不得为复测而连接线上账号或修改本机信任。

## GNU Linux 构建

只在原生 GNU Linux 容器中构建当前架构，禁止交叉编译和转译运行。准备 Rust、cc、readelf、Python 3.11+、Bash、curl、tar、gzip 和 sha256sum。固定运行时文件和 Go 源码校验见[运行时说明](packaging/runtime/README.md)。本地示例为 arm64，amd64 交给[原生 CI](.github/workflows/linux.yml)。使用已隔离的工作目录，准备阶段：

```bash
target=aarch64-unknown-linux-gnu
cargo fetch --locked --target "$target" --manifest-path transports/uu/Cargo.toml
cargo fetch --locked --target "$target" --manifest-path packaging/linux/identity/Cargo.toml
TWINFERRY_RUNTIME_CACHE=/cache python3 -IB packaging/runtime/fetch.py linux arm64 /tmp/preflight
```

保留临时缓存，在离线源码副本中：

```bash
export CARGO_NET_OFFLINE=true TWINFERRY_RUNTIME_CACHE=/cache TWINFERRY_RUNTIME_OFFLINE=1
bin/build-linux arm64
```

将成品只读挂载到没有预装 Node 的临时验证容器，在仓库副本运行 `python3 -IB tests/packaging/linux.py /packages/twinferry-v1.0.0-linux-arm64.tar.gz`。另在有 TUN 和 NET_ADMIN 的专用空间运行 `tests/packaging/linux-ip.py`。具体参数见 [linux.yml](.github/workflows/linux.yml)。不要以测试权限配置真实出口。

## 原生控制台

仅在明确获准的 Mac 上运行。Linux 容器不能验证 Apple SDK、SwiftUI、签名或系统服务。使用临时用户目录、源码副本和公开测试材料；测试夹具使用与锁定清单一致的原生 Node，成品包运行不需要它。Apple 芯片上只构建和验证 arm64，x64 由[原生 Intel CI](.github/workflows/macos.yml)负责，不使用 Rosetta。

```bash
bin/test-macos
bin/build-macos --loopback --dmg
bash tests/packaging/macos.sh "apps/macos/.build/TwinFerry Loopback.app"
```

`bin/test-macos --filter CaptureTests` 可窄测。两种应用的包级测试均在临时目录编译独立 Swift 通道客户端。另可按[跨包检查](docs/acceptance/native-pair.md)在原生 arm64 上核对真实 Linux TUN 与包内 Mac 后台的双栈互通。正式签名、扩展安装、系统网络设置、真实账号、提交公证和远程发布均不属于这些检查。详见[原生构建](docs/build-macos.md)和[工作流](docs/ci.md)。

## 维护原则

协议变化同步更新调用方、配置、帮助、行为测试和中文说明。控制协议按实际状态更新 UI，不从进程存在、DNS 缓存或历史验收推测连接成功。改动监管、传输或策略时保留“不能发生”的验证：授权前零访问、强制规则不降级、失败不伪报、错误请求不重放，取消和排空都能释放资源。
