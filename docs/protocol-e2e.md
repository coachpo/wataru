# 协议兼容与取消验收

变更线上协议、认证、取消或中继时重跑。自己与自己互通不能证明兼容，对端必须是另一份独立实现。

- **最近通过提交**：`af58a9ad05adc5241d2f2c5fe67d0d81a79b5e5a`。2026-12-25 UTC，Colima 虚拟机中的原生 Linux arm64 容器，`--network none`，Rust 1.100.1，公开测试证书和凭据。
- 与 Node.js 对端互通的部分使用提交 `a2967b0` 的旧内核（26.15.1）和更早的原版 simple-tunnel 5.0.0（提交 `a55fe83182269b6cacee4f7c778f04aef53c67a3`）。它们是历史程序，只在一次性容器里运行，不属于本仓库的工具链。与 5.0.0 的双向检查由 [CI](ci.md) 每次执行，与旧内核的对照只在验收时进行。

## 双向兼容

| 入口 → 出口 | 检查 | 结果 |
|---|---|---|
| 现行 → 原版 5.0.0 | v6 的 SOCKS5、CONNECT、HTTP POST、固定 TCP 同时收发各 2 MiB；v7 的 UDP、IP、探测分别得到 `ERR_TUNNEL_CAPABILITY` | 通过。另以 20 秒短测做重连、断线与故障循环：90 次业务逐字节一致，24 次注入的故障都明确失败，没有重放 |
| 原版 5.0.0 → 现行 | 出口同时支持 v6 和 v7，原客户端按 v6 收发上述四类业务 | 通过，短测结果同上 |
| 现行 → 1.0.0 旧内核 | 旧内核的协议、取消、背压、固定入口、故障恢复、监管和诊断用例，把入口换成现行内核 | 114/118 |
| 1.0.0 旧内核 → 现行 | 同上，把出口换成现行内核 | 68/82 |
| 独立 Python 实现 ↔ 现行 | [wire.py](../tests/integration/wire.py) 逐字节核对两种协议的 AUTH、OPEN、RESULT、DATA、END、心跳和取消，任意分段、粘包和半关闭 | 通过，由 `bin/test-core` 执行 |

与原版互通时四路分别使用不同的载荷，逐字节比对完整回包。TCP 回显目标只接到三条连接，HTTP 目标只接到一个请求。两侧进程同在一个网络空间，仅以成功访问回环地址无法证明固定映射走了出口，因此还让出口显式拒绝对应的固定目标，验证入口未返回业务数据、目标没有新增连接。

旧用例由旧内核的测试进程驱动，只把被测角色换成现行内核，按实际启动过它的用例计数；只在测试进程内调用旧模块的用例不计入。被测程序就是受验提交的发行构建（SHA-256 `5b18bdc185c08fa8e2b44c72f2321198b3cb9e86cc840e29610296f0205566f9`），链路检查一组另用信任公开测试 CA 的 `fixture-site` 构建。

没有通过的 18 项都不涉及线上行为。其中 16 项依赖注入旧进程的钩子：统计、扣住或替换域名解析，扣住 TLS 写队列；另外 2 项检查 Node.js 可执行文件被替换。对应的行为由 [server](../core/crates/server/tests/)、[tunnel](../core/crates/tunnel/tests/) 和 [routing](../networking/routing/tests/routing/) 的用例直接验证。

## 取消与回收

由 `bin/test-core` 中 [tunnel](../core/crates/tunnel/tests/)、[server](../core/crates/server/tests/) 和 [client](../core/crates/client/tests/) 的用例覆盖：

- 对端完成 AUTH 校验但暂不应答时撤销客户端，两端都能结束，远端没有收到 OPEN 首字节或应用 END。v7 客户端在认证成功后取消，只发送 CANCEL。
- 出口收到完整 OPEN、目标解析已开始后取消，在途拨号以取消结束；随后交还被扣住的解析结果，目标仍无访问。
- v7 取消已启动的 UDP 及 IP 会话时，先确认资源确实存在，再查出口活动资源归零。真实虚拟接口的回收见 [Linux IP 出口](linux-tun-e2e.md)。
- 数据之后紧跟复位时，接收方先看到完整内容，再看到对端真正的结局：先正常结束的仍是正常结束。经隧道和直连、上行和下行都检查。
- 对端先完整结束自己的方向再关闭 TLS 时，已经收到的数据和拒绝状态仍须交付，不能被随后的截断覆盖；没有结束标志的关闭必须作为截断报告。

这些检查不证明公网 UU 或 Cloudflare 可用，也不代替 Apple 系统扩展的原生验收。

## 本机通道与出口隔离

`bin/test-network bridge` 用[独立的 Python 扩展](../tests/integration/bridge.py)经完整的监管者、入口与出口核对[本机桥](control.md#系统扩展)，全部通过：

- 令牌截断时直接断开，不回任何内容；令牌不符或与请求同批到达得到 `01`。三种情况目标访问数都为零。
- 同一目标按应用标识走不同的路，以实际套接字的进程归属核对。指定线路失败时不换线、不直连。
- 等待授权、目标或 DNS 应答时扩展离开，立即撤销对端。
- 强制结束受管入口后，原连接信息可用于重拉的入口；停止再启动整个后台后全部更换。
- 代理的 DNS 由出口查询并缓存，切网后重查；出口失败时不得许可直连。

证书仅用于当次信任评估，不更改系统证书存储。独立 Swift 进程的结果见[跨包验收](native-pair-e2e.md)。

## 复现

`bin/test-core` 和 `bin/test-network bridge` 按[验证命令](../CONTRIBUTING.md#验证命令)运行。

与原版对照时，原版源码取自本仓库历史，只需要一个带 Node.js 的一次性容器。先构建发布版内核与 `twinferry-lab`，把目录记作 `$binaries`，从干净的检出执行：

```bash
set -eo pipefail
mkdir -p /tmp/legacy
git archive a55fe83182269b6cacee4f7c778f04aef53c67a3 -- client.js server.js src | tar -xf - -C /tmp/legacy
docker run --rm --init --network none --env-file .github/scripts/isolated.env \
  --cap-add NET_ADMIN --add-host only-at-exit.test:127.0.0.1 \
  -v "$PWD:/src:ro" -v "$binaries:/bin-test:ro" -v /tmp/legacy:/legacy:ro -w /src \
  node:26.15.1-bookworm bash -ec '
    export TWINFERRY_CORE=/bin-test/twinferry-core
    node=$(command -v node)
    for check in interop "soak B 20"; do
      TWINFERRY_LAB_SERVER="$node /legacy/server.js" /bin-test/twinferry-lab $check
      TWINFERRY_LAB_CLIENT="$node /legacy/client.js" /bin-test/twinferry-lab $check
    done
  '
```

[interop](../tests/lab/src/interop.rs) 让四种入口同时收发大块内容，核对出口的拒绝不会被入口绕过、旧出口拒绝新能力，并经出口做双栈 DNS 查询；`soak` 另外反复断线重连。`TWINFERRY_LAB_CLIENT` 和 `TWINFERRY_LAB_SERVER` 分别替换入口和出口的启动命令，其余步骤和断言不变。程序以清空的环境启动，因此要写绝对路径。
