# 受控网络验收

## 复现

只在原生 Linux 一次性容器中运行。[网络工作流](../.github/workflows/networking.yml)先从 [CI Dockerfile](../.github/scripts/ci.Dockerfile) 的 `connector` 阶段准备 iproute2、nftables、libcap、[QUIC 依赖](../tests/network/quic-requirements.txt)和锁定的 cloudflared。联网准备与故障注入分开。

在仓库根的干净源码副本中执行下例。内核与测试对端先在断网容器里编译一次，放入 `wataru-lab` 卷，供各项实验共用。运行时从同一份源码的根目录读取公开 TLS 夹具、QUIC 对端和性能策略，挂载路径不必与构建时相同。专用网络空间初始只能有回环接口，不发布端口，不挂载实际配置。

```bash
set -euo pipefail
engine=(docker)
if [[ -d /Applications/OrbStack.app ]]; then engine+=(--context orbstack); fi
unset DOCKER_DEFAULT_PLATFORM
isolated=(--rm --init --network none --env-file .github/scripts/isolated.env
          -v "$PWD:/src:ro" -w /src)
tun=(--cap-add NET_ADMIN --device /dev/net/tun:/dev/net/tun:rw
     --sysctl net.ipv4.ip_forward=1 --sysctl net.ipv6.conf.all.forwarding=1)
"${engine[@]}" build --target connector -t wataru-network -f .github/scripts/ci.Dockerfile .
"${engine[@]}" run "${isolated[@]}" -v wataru-lab:/out wataru-network bash -ec '
  cargo build --locked --release --manifest-path hosts/Cargo.toml -p wataru-app -p wataru-lab
  install /build/release/wataru-{core,lab} /out/'
"${engine[@]}" run "${isolated[@]}" "${tun[@]}" -v wataru-lab:/bin-test:ro \
  --add-host only-at-exit.test:127.0.0.1 \
  wataru-network bin/test-network --binaries /bin-test
```

工作区里有未提交或被忽略的文件时，改用 [bin/source-tar](../bin/source-tar) 的输出作为构建上下文和源码副本。结束后删除 `wataru-lab` 卷。

## 最终源码复验

[完整入口](../bin/test-network)依次运行以下场景，也可只执行受影响的子命令。单独运行 `tcp`、`soak`、`performance` 或 `performance policy` 时同样需要上述 `--add-host`。除模拟受损链路或真实 TUN 外，`bridge` 也需要 `--cap-add NET_ADMIN`，以在隔离容器的回环接口上临时添加测试地址；单独运行它不需要 TUN 设备或转发。

| 子命令 | 观察点 |
|---|---|
| `tcp` | 两种 TCP 拓扑的延迟、丢包、带宽变化和短时中断，逐字节检查排空与半关闭。 |
| `bridge` | [独立的扩展实现](../tests/integration/bridge.py)经监管者、入口与出口核对本机桥的认证、按应用选路和 DNS。 |
| `packet` | [Linux TUN](linux-tun-e2e.md) 的双栈收发、设备权限、NAT 和退出回收。 |
| `weak` | 双栈 UDP 序号和正文、QUIC、IP 内层 TCP 及 DNS。分别核对两个方向的载荷，排除本机短路。 |
| `outage` | 持续全丢包后 TCP、UDP 和 IP 会话及 TUN 接口释放；网络恢复后仅用新会话，不重发已交付的请求。 |
| `performance` | 建链与回显延迟、四条流的并发吞吐。核对每段转发的连接数和出口持有的目标套接字，排除本机直连。另加 `policy` 比较分流开销，或加 `rules` 单测索引与路由投影。 |

持续采样分别用 `bin/test-network soak 1800`、`bin/test-network soak-udp 1800` 和 `bin/test-network packet 1800`；只有最后一项需要 TUN 权限。按相同工作集比较 CPU、RSS、FD 和排空结果，不用回环速率推断跨网质量。

## Cloudflare 离线互通

使用 `connector` 镜像和上述 TUN 参数，另加 `--add-host edge.wataru.test:127.0.0.1` 和 `--add-host only-at-exit.test:127.0.0.1`。按[网络工作流](../.github/workflows/networking.yml)仅在该容器生成并信任一次性证书，再运行[合成 WSS 边缘检查](transports.md#离线验证)。核对 cloudflared 的真实 TCP 通路、认证失败、UDP 及 IP 回程。这不涉及线上 Access、连接器注册或跨网认证。
