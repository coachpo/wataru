# 离线复验

这些检查只使用工作区源码副本、项目的公开 TLS 测试材料、合成身份和可丢弃状态。**不访问 UU，不需要账号，不修改网络设置。** 测试从工作区副本根执行。Linux 使用一次性容器；有 OrbStack 时指定 `docker --context orbstack`。将 HOME、CARGO_HOME、CARGO_TARGET_DIR、TUNNEL_ENV、TUNNEL_STATE_DIR 分别指向容器内的临时路径，不挂载真实用户目录。原生 Mac 检查需单独获准。

## 环境和源码

需要 Rust/Cargo 1.100.1、rustfmt、Clippy、C 编译器、Python 3.9+、Bash、file 和相应的 readelf 或 otool。下文用 `BIN` 表示编译产物目录，示例为原生 release。使用交叉工具链时，指定 Cargo 的 `--target` 和对应链接器、标准库及可执行测试目标的运行环境，BIN 改为对应目标的 release 目录。

- 在只做依赖准备的临时容器中执行 `cargo fetch --locked --target <目标三元组>`，缓存放临时卷中。Linux 验收使用 node:24-bookworm 和官方 Rust 组件归档（对照发行清单中的 SHA-256），不需要 Docker 特权。测试及构建容器用 `--network none` 复用已准备的临时工具卷和缓存。
- 复制本项目的 Cargo.toml、Cargo.lock、crates、examples、tests、LICENSE。不要带入 target 或 dist。应用联调时另将 simple-tunnel 的 client.js、server.js、package.json、src 及其 test/fixtures 下的 tls-ca.pem、tls-server.pem、tls-server-key.pem 作为 `simple-tunnel/` 子目录复制。不要使用部署凭据或复制实际配置。
- 仅在所有检查结束后清理本次任务创建的容器、临时卷、源码副本及缓存。保留交付文件，不用真实系统服务代替测试夹具。

## 包、协议和平台

```bash
set -euo pipefail
export CARGO_NET_OFFLINE=true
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
```

- [网络依赖检查](../tests/network-only.sh)检查目标架构、依赖闭包与系统库。另检查 crates 下各 src/ 的模块声明和运行入口，确认没有桌面、桌面升级、终端、文件访问、键鼠、采集及媒体处理器。编译期检查和运行时协商检查不能互相代替。
- [纯数据协商](../crates/uu-rtc/tests/peer.rs)断言只有 application section；拒绝额外媒体段及证书不匹配。通过真实 SCTP 和 DTLS 进行 192 × 16 KiB 有序回传。
- [虚拟 NAT](../crates/uu-rtc/src/nat_tests.rs)在内存网络里建立两个不同 LAN、两个 NAT 和 STUN/TURN 服务。不强制中继，检查两端的 server-reflexive 候选、实际选中的路径及 DataChannel 数据。端点独立 NAT 走直连，对称 NAT 走中继。不要将测试地址配置到系统网卡或访问外网。
- [TURN 夹具](../crates/uu-rtc/examples/relay-fixture.rs)测试 Binding、认证分配、双向载荷及 TLS 错名拒绝；`--all-targets` 会包含 example 的测试。
- [映射测试](../crates/uu-mapping/tests/mapping.rs)覆盖双向 FIN、慢读、单槽队列、多流隔离、错误、超时、撤销、代次和排空。身份及信令夹具覆盖过期、授权失败、WSS 信任、会话隔离和心跳。

## 二进制联调

在隔离 Linux 容器的副本根执行，要求 Node `^24.22.1 || ^26.12.1`。保持 18080、18081、18082、40512、39821、8080 可供测试使用。每轮在新的临时目录签发测试身份和证书。

```bash
for mode in direct udp tcp tls; do
  python3 -IB tests/acceptance.py "$BIN" "$mode" --tunnel simple-tunnel
done
```

[进程检查](../tests/acceptance.py)通过真实 client.js → uu-client → uu-host → server.js 转发 HTTP。它校验随机实例与请求标识、目标记录、错误凭据、目标限制、业务服务首发、半关闭和并发传输。第二条独立命名服务的二进制回声测试不经过 Node。direct 还核验在途流中断、强杀后恢复、重复进程拒绝、仅信令故障时的有限排空和旧代不重放。三种 relay 模式都要求选中中继；本地中继程序只在回环地址运行。

不带 `--tunnel` 时，测试直接连接 Rust 映射，HTTP 使用随机回环端口，不启动 Node。Mac 原生回环只在获准的临时源码/状态目录中执行。Node 自身的测试按其 CONTRIBUTING.md 使用独立容器运行；原生界面按同一文档单独验证。

## Mac 到 Linux 的隔离检查

在获准的 Mac 原生临时副本中，准备 Mac release 目录（含 uu-client）和 Linux ARM64 release 目录（含 uu-host、examples/uu-fixture、examples/relay-fixture）。确认本机回环端口 18080 可用，不接管已有监听。OrbStack 中应已有 `node:24-bookworm`，夹具使用 `--pull=never --network none --rm`，不发布端口。测试脚本和二进制均取自本次受控副本。

```bash
python3 -IB tests/mac_linux.py "$MAC_BIN" "$LINUX_BIN"

# 仅在明确获准在 Mac 运行隔离 Node 客户端时执行。SIMPLE_TUNNEL 为项目源码目录。
python3 -IB tests/mac_linux.py "$MAC_BIN" "$LINUX_BIN" --tunnel "$SIMPLE_TUNNEL"
```

[跨平台夹具](../tests/mac_linux.py)只将合成身份接口、回环 WSS 和本地 TURN/TLS 的测试端点经容器标准流连接，控制消息用于发起故障及核对状态，不代转业务请求。Linux 的 8080 只在容器回环可见。不加 `--tunnel` 时，Mac 入口由 uu-client 直接监听，Linux uu-host 直连 8080，只验证 Rust 双端。

加 `--tunnel` 时，[四进程检查](../tests/four_process.py)分别复制 Node 入口和所需源码到临时目录。Mac 客户端只用公开测试 CA，Linux 服务端只用公开测试证书和测试 key；每轮生成独立的合成认证值。Mac 进程使用隔离 HOME、TUNNEL_ENV、TUNNEL_STATE_DIR，不继承真实 Node 启动选项。Mac 侧要求支持的 Node 版本及系统 lsof。

1. Mac 的 client.js 监听 18080。uu-client 选用一个固定的空闲回环端口，重连后仍在同一端口接入。Linux 的 uu-host 仅连 39821 上的 server.js，出口只允许 127.0.0.1:8080。两端 Node 的连接上限设为 1，心跳超时为 5 秒。
2. 验证第一个 HTTP 200 的实例和随机请求标识。再发一条已声明长度但尚差一个字节的响应，确认首段已到达、双端各有一条活动流后，只在 Linux 隔离容器内暂停本次测试中继。客户端必须观察到复位或明确的正文截断，超时不算成功。
3. 等两端释放旧流。中断期间先确认仍能连到 Mac 的 Node 监听，再发独立请求，断言读不到 HTTP 响应且目标无相应记录。恢复中继后，等待双端代次递增及重新选中中继，用新标识复验。检查 Linux 请求序列，排除旧业务重放。
4. 比较四个进程 PID 和排空后的文件描述符数量。输出数组 `pids` / `fds` 的顺序为 Mac Node、Mac Rust、Linux Node、Linux Rust；`generation` / `failed` / `streams` 为 Mac Rust、Linux Rust。要求仅断线流记为失败、无残留流且描述符数不高于基线。退出后验证业务端口可重新监听、状态文件清除、Mac 临时目录和容器移除，最后才报告 `passed`。

两项均为隔离的离线检查，不是网易身份、实际中继或公网互通的证明。

## 真实 UU

上述脚本都不会验证真实 UU。只有在具备合法适配契约、接入授权、专用沙箱和相应测试许可后，才可单独验证设备登记、无桌面上线、授权配对、跨网直连和实际中继、连接恢复。应保存不含身份材料的代次、路由类别和目标响应标识；不能以 loopback、合成票据或外部 TCP 映射的成功代替。
