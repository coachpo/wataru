# Mac 与 Linux 离线成品互通

使用独立打包的 [Mac Loopback 应用](macos-e2e.md)和 [GNU Linux 出口](linux-e2e.md)。两端各自使用包内的程序，不能用源码进程代替成品。

## 复现

只在明确获准的 Apple 芯片 Mac 上执行。隔离源码副本中须有 `apps/macos/.build/Wataru Loopback.app`、`dist/` 下同版本的 arm64 Linux 包和对应的 `.sha256`。先按[网络实验](network-e2e.md#复现)准备原生 `wataru-network` 镜像，含 Python 3.11+、iproute2 和锁定的 QUIC 依赖。

```bash
set -euo pipefail
engine=(docker)
if [[ -d /Applications/OrbStack.app ]]; then engine+=(--context orbstack); fi
unset DOCKER_DEFAULT_PLATFORM
test "$("${engine[@]}" info --format '{{.Architecture}}')" = aarch64
pair=$("${engine[@]}" run --rm --init -d --network none \
  --label local.wataru.pair=1 --env-file .github/scripts/isolated.env -w /tmp/pair \
  --add-host v4.pair.test:127.0.0.1 --add-host 'v6.pair.test:[::1]' \
  --cap-add NET_ADMIN --device /dev/net/tun:/dev/net/tun:rw \
  --sysctl net.ipv4.ip_forward=1 --sysctl net.ipv6.conf.all.forwarding=1 \
  wataru-network sleep 420)
trap '"${engine[@]}" stop --time 2 "$pair" >/dev/null' EXIT
python3 -IBu tests/packaging/native-pair.py "$pair"
```

## 数据实际经过哪里

[检查脚本](../tests/packaging/native-pair.py)核对专用容器标记与成品摘要，用 Linux 包新建临时身份，只把 CA 和客户端凭据交给隔离的 Mac 环境。回环转发器仅用 `docker exec -i` 传递 TLS 字节，容器不发布端口。

- 固定 TCP 走 Linux 回环目标；等待 FIN 再回传本次随机标记和完整正文，核对目标只接收一次。
- [独立 Swift 对端](../tests/packaging/PacketPeer.swift)经本机桥交付透明 TCP、UDP 和 DNS。相同问题按合成应用标识分别返回直连决定和出口解析结果。
- IP 会话核对协商 MTU、路由订阅与 Linux TUN 实际状态。双栈 DNS、TCP 和 QUIC 的双向字节应与目标记录相符，停止后释放设备。

测试报文与虚拟接口都在隔离的 Linux 网络空间生成，不能验证 Mac 系统接管、真实应用身份或跨网业务。
