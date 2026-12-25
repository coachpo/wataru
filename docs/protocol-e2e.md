# 协议兼容与取消验收 · 2026-12-24

在 OrbStack 独立 Linux arm64 容器内使用公开测试证书和凭据。测试容器为 `--network none`；历史版本从 TwinFerry 本地 Git 对象取出，不读取旧工作树。

[独立克隆记录](history-e2e.md#独立开发副本)只覆盖新旧客户端互通和所列桥接子集。其余故障注入结果为当时的隔离工作树样本。

## 双向兼容

[兼容用例](../tests/integration/compatibility.js)在 Node.js 26.15.1 上通过 2/2 项。原版是 `simple-tunnel` 5.0.0，提交 `a55fe83182269b6cacee4f7c778f04aef53c67a3`。每个方向都运行实际客户端和服务端进程，预载的测试夹具仅让合成域名在出口解析。

| 入口 → 出口 | 结果 |
|---|---|
| TwinFerry → 原版 | v6 SOCKS5、CONNECT、HTTP POST、固定 TCP 同时收发；v7 UDP、IP、探测分别明确返回 `ERR_TUNNEL_CAPABILITY` |
| 原版 → TwinFerry | 新出口同时支持 v6 和 v7，原客户端继续按 v6 收发上述四类业务 |

四路分别使用不同的 2 MiB 载荷，逐字节比对完整回包。TCP 回显目标只接到三条连接，HTTP 目标只接到一个请求。两侧进程同在一个网络空间，仅以成功访问回环地址无法证明固定映射走了出口。因此还让出口显式拒绝对应的固定目标，验证入口未返回业务数据、目标没有新增连接，排除静默改成本机拨号。

## 取消与回收

Node.js 26.15.1 的协议、取消、背压、固定入口与故障恢复定向回归通过 **235/235**，无跳过或取消。这是下列命令的覆盖范围，不是整个产品的验收总数。

[服务端和转发实验](../core/test/packet.test.js)把中间映射两端的 TCP 连接分开，转发字节但不传递 FIN、错误或关闭。

- 让真实 TLS 对端完成 v6 或 v7 AUTH 校验但暂不发回成功应答，撤销客户端。两端均能结束，远端未收到 OPEN 首字节或应用 END。另测 v7 客户端仅在认证成功后通知选路器，回调内取消时只发送 CANCEL。
- 等 v6 出口收到完整 OPEN、目标解析已开始后取消。出口的在途拨号报 `ABORT_ERR`；随后交还被扣住的解析结果，目标仍无访问。
- v7 取消已启动的 UDP 及 IP 管道时，先确认资源确实存在，再查出口活动资源归零。IP 管道替身只测消息边界和回收，不能证明真实虚拟接口可用。

修复前，两种 AUTH 等待与 v6 RESULT 等待均复现 `test timed out after 4000ms`。已协商 TLS 的握手撤销改用有期限的关闭通知，v6 不补应用 END；已认证的 v7 仍用专用取消帧。回归中还定位到上一会话延后的 TLS 关闭回调通过全局计时器清理函数影响下一组受控时钟，改为释放所持有的定时器对象。固定入口写队列的原始超时与排空断言保留。

[独立字节向量](../core/test/packet-client.test.js)检查版本、身份、截断、非法能力、过早关闭和排队取消。详细格式见[线上协议](packet.md)。实际 Linux 接口和 QUIC 另见[受控网络验收](network-e2e.md)。这些检查不证明公网 UU 或 Cloudflare 可用，也不代替 Apple 系统扩展的原生验收。

## 本机通道与出口隔离

[本机桥用例](../core/test/bridge.test.js) 10/10、[身份及换代](../core/test/bridge-identity.test.js) 2/2 通过。不同证书和无 ALPN 的端点都不能取得一字节令牌；错误、提前结束或附带多余字节的认证应答不能取得目标信息。入口收到错误令牌、提前 JSON 或不足 32 字节时，目标访问数为零。强制结束受管 worker 后，原通道配置可连接重拉的 worker；停止再启动整个后台后，旧令牌被拒绝。控制快照不包含私钥。

对生成的回环叶证书以 `openssl verify -purpose sslserver -verify_ip 127.0.0.1 -x509_strict -check_ss_sig -trusted /tmp/leaf /tmp/leaf` 检查成功。证书仅用于 [local-2 协议](control.md#系统扩展) 的当次信任评估，不更改系统证书存储。独立 Swift 进程与包内 Node 的实际结果见[跨包验收](native-pair-e2e.md)。

## 复现

在仓库根执行。下列检查均在容器内完成；仅兼容脚本需要 `legacy/`。实际使用隔离的 Debian Bookworm 环境，`/usr/local` 只读挂载[官方 v26.15.1](https://nodejs.org/dist/v26.15.1/) Linux arm64 发行目录。下例使用相同平台、系统与运行时版本的镜像。所用 `node-v26.15.1-linux-arm64.tar.xz` 经官方清单核验，SHA256 为 `47740c479c839dec174bfffccda8207540211c4d33031759fa168472f2fa6420`。

```bash
set -eo pipefail
{
  git archive --prefix=legacy/ a55fe83182269b6cacee4f7c778f04aef53c67a3 -- \
    client.js server.js src test/fixtures/path-role.js package.json
  COPYFILE_DISABLE=1 tar --format=ustar -cf - \
    core/src core/*.js core/package.json core/test core/bin/tunnel core/tunnel.env.example \
    networking rules/database.json tests/network tests/integration/compatibility.js
} | docker --context orbstack run --rm --init -i --network none -w /tmp/project \
  -e HOME=/tmp/user -e TUNNEL_ENV=/tmp/test.env -e TUNNEL_STATE_DIR=/tmp/state \
  -e XDG_STATE_HOME=/tmp/xdg node:26.15.1-bookworm bash -ec '
    tar --ignore-zeros -xf -
    node -v
    node --test tests/integration/compatibility.js
    cd core
    node --test test/bridge*.test.js
    node --test test/packet*.test.js test/tls-transport.test.js test/tls-security.test.js \
      test/tunnel.test.js test/server-cancel.test.js test/client-tunnel.test.js \
      test/fixed-forward.test.js test/http-failure.test.js test/recovery.test.js
  '
```
