# UU 与代理内核集成验收

## 一次跑完 UU 与内核互通

按[UU 测试准备](../transports/uu/docs/testing.md)预取 UU 与[内核宿主](../hosts/Cargo.toml)两份锁文件的依赖。运行时使用[隔离变量](../.github/scripts/isolated.env)、Python 3.11+、Bash 和可用的 IPv6 回环。只用回环服务描述、合成账号与测试身份，不继承 `WATARU_UU_SIGN_KEY` 或 `WATARU_UU_APPLICATION`。

启动专用容器时使用 `--network none --add-host only-at-exit.test:127.0.0.1`，并设置 `--sysctl net.ipv4.tcp_wmem="4096 16384 65536"`，使冻结的 TURN/TCP 场景可复现。从源码副本根目录运行 `bin/test-integration`。分离构建与测试时，使用 [CI](../.github/workflows/integration.yml) 的 `core` 阶段构建，把 `wataru-core`、`wataru-lab`、`uu-client`、`uu-host` 和 `relay-fixture` 放入同一目录，只读挂载到 `/bin-test`，仍从同一份源码的根目录运行 `bin/test-integration --binaries /bin-test`。

完整的 IP 与 QUIC 检查需另按[网络实验](network-e2e.md#复现)配置 TUN、双栈转发和网络权限。保留上述名称映射和发送缓冲设置，在该容器内运行：

```bash
cc -std=c11 -O2 -Wall -Wextra -Werror networking/packet/linux/tun.c -o /tmp/wataru-tun
bin/test-integration --binaries /bin-test --tun-helper /tmp/wataru-tun --quic
```

## 四进程与受管线路

- [主控和主机](../transports/uu/tests/client.py)：检查登录与过期、上传额度、直连和 TURN 的 UDP、TCP、TLS 路径，以及停读、冻结和恢复。
- [四进程](../transports/uu/tests/four_process.py)：让真实入口经 UU 到达 TLS 出口。核对目标限制、业务方向、双栈报文和取消回收。上传流控只在双方已协商时启用。
- 用两个出口和实际 socket 区分 UU 与备用 TCP。主机退出时只切换新请求；组件重启不更换入口。HTTP 错误、响应截断或锁定线路不可用时，不得重放或转直连。

## 真实双组件、离线双线路

按[集成工作流](../.github/workflows/integration.yml)分别在独立的 `connector` 容器运行 [dual.py](../transports/uu/tests/dual.py) 的 `--route direct` 和 `--route tls`。配合 TUN 参数设置 `--dns 127.0.0.1 --add-host edge.wataru.test:127.0.0.1`，只在容器内信任合成边缘证书。

对照控制台线路、实际目标进程和请求次数。分别停止 UU 主机和 WSS 边缘，确认已交付业务只到达一次，已有 IP 会话释放设备后才重建，恢复首选线路不强迁活动会话。这里使用真实组件和回环控制面；真实设备、扫码与跨网恢复另按[现场清单](live-e2e.md)核验。
