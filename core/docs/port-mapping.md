# 通过端口映射工具部署

[文档导航](../ARCHITECTURE.md) · [身份与凭据](identity.md) · [运行手册](operations.md)

入口是 Mac、出口是运行 `uu-host` 的 Linux 时，[内置 UU 远程](../../docs/transports.md#uu-远程)会自动建立这条通路，不需要按本文手动建立映射。本文用于命令行入口，以及由 UU 官方客户端或其他工具建立映射的情况。Mac 控制台连接已有映射时，UU 官方客户端建立的选「UU 远程 → 外部客户端」，其他工具建立的选「通用 TCP」。

使用能把远端 TCP 服务映射到入口电脑的工具即可。两台电脑均无需 Cloudflare 账户、Tunnel 或 cloudflared。选择无需给出口配置公网入站端口的转发方式。

转发工具连接两个隧道端点；入口模式决定本机应用怎么用。下文先说明代理模式。若应用只需访问指定的远端服务，改用[固定 TCP 映射](#固定-tcp-映射)示例，不要同时启动两套示例。

```text
入口应用 → 127.0.0.1:40513 客户端
             ↓
           127.0.0.1:40512 映射工具的本地端口
             ↓ 远程 TCP 映射
出口       127.0.0.1:39821 服务端 → 目标
```

## 准备两台电脑

- 两端均按[源码入口](../README.md#从源码运行-tcp-代理)构建内核。运行内核的终端先从仓库根执行 `cd core`，用 `target/release/twinferry-core version` 检查。
- 按[身份与凭据](identity.md)准备 `$HOME/.simple-tunnel/identity`。示例使用私有 CA 和 `exit.tunnel.test`。使用自己的证书时替换预期身份，使用公共 CA 签发的证书时省略 `--ca-file`。
- 选好三个端口。示例值可以独立替换，入口两个端口必须彼此不同且可用。出口电脑需要能访问应用的目标。

| 位置 | 示例 | 必须匹配的设置 |
| --- | --- | --- |
| 出口 TLS 服务 | `127.0.0.1:39821` | 服务端的 `--host`、`--port` 与映射规则的目标地址、目标端口 |
| 入口映射端口 | `127.0.0.1:40512` | 工具的本地端口与客户端的 `--server` |
| 入口应用代理 | `127.0.0.1:40513` | 客户端的 `--host`、`--port` 与应用的代理地址 |

## 在出口启动服务端

```bash
D="$HOME/.simple-tunnel/identity"
target/release/twinferry-core server --host 127.0.0.1 --port 39821 \
  --cert-file "$D/server-chain.pem" --key-file "$D/server-key.pem" \
  --token-file "$D/client.token"
```

等待 `隧道服务器已监听 127.0.0.1:39821`。出口映射程序和服务端同机时，规则里的 `127.0.0.1` 指向出口电脑自身。若使用独立的映射主机，应让它能访问服务端绑定的受信任内网地址，并同步修改规则，避免暴露公网监听。

## 建立映射

### 使用网易 UU 远程

使用 UU 官方 Mac 客户端时，Linux 可以运行软件包内的 [uu-host](../../docs/linux.md#uu)，不需要桌面。保持出口设备在线，在入口电脑操作。授权主控端也能映射出口设备可达的其他 TCP 服务；内层 `--allow-target` 不能限制这些独立映射。

1. 进入“我的设备”，选择运行服务端的出口电脑。在设备详情的“更多”中打开“端口映射”。
2. 添加一条 TCP 映射，名称可填 `TwinFerry`。本地端口填 `40512`，目标地址填 `127.0.0.1`，目标端口填 `39821`。保存并启用。
3. 等待设备显示已连接、映射规则显示成功。**保持端口映射面板打开**。恢复时检查设备在线状态、面板和规则开关，再验证实际代理请求。参见 [UU 主机与主控端](../../transports/uu/README.md)。

### 使用其他映射工具

在工具中选择远端设备和 TCP 服务，建立从入口 `127.0.0.1:40512` 到出口 `127.0.0.1:39821` 的转发。工具若分配了其他可达地址，请将下一步的 `--server` 换为实际地址。需要独立、有序、双向的 TCP 字节流，不能在流中插入 HTTP 头或终止 TwinFerry 的 TLS。按工具的使用方式保持映射可用。

映射规则仅指向出口 TLS 服务。不要映射入口的无认证代理端口，也无需在映射工具中导入 TwinFerry 的私钥、CA 或凭据。

## 在入口启动客户端

```bash
D="$HOME/.simple-tunnel/identity"
target/release/twinferry-core client --host 127.0.0.1 --port 40513 --server 127.0.0.1:40512 \
  --server-name exit.tunnel.test --ca-file "$D/ca.pem" \
  --token-file "$D/client.token" --connect-timeout 45000
```

`--server-name` 是出口证书里的身份，与映射地址独立。这里给跨网建链留出 45 秒。看到 `本地代理（SOCKS5/HTTP）已监听 127.0.0.1:40513` 后，把应用代理配置为该地址。

## 检查和运行

在入口另一终端验证三类代理。可改用出口确实能访问的测试站点。检查命令退出码、响应内容和出口日志里的目标。

```bash
curl -fsS --noproxy "" --max-time 75 --socks5-hostname 127.0.0.1:40513 https://example.com/
curl -fsS --noproxy "" --max-time 75 --proxy http://127.0.0.1:40513 http://example.com/
curl -fsS --noproxy "" --max-time 75 --proxy http://127.0.0.1:40513 https://example.com/
```

- 前台角色用 Ctrl+C 停止，重新执行启动命令即可重启。停用专属链路时，先停客户端，再停用对应映射规则和专属服务端。无需退出其他远程会话。
- 映射失效时，先确认出口监听、映射方向、目标地址、本地端口占用和设备在线状态。工具显示映射成功只说明它自己的检测结果。证书、认证和目标故障见[运行手册](operations.md)。
- 相同端口恢复可用后，直接发起新请求。若工具重新分配了地址或端口，修改客户端 `--server` 并重启客户端。映射工具的空闲期限、重连行为和无人值守能力取决于实际产品和配置。

## 固定 TCP 映射

假设 Linux 上的 HTTP 服务只监听 `127.0.0.1:8080`。要在 Mac 上通过 `127.0.0.1:18080` 直接使用它，应用不必设置 SOCKS5 或 HTTP 代理。两端沿用[准备阶段](#准备两台电脑)的身份配置。

```text
Mac    应用 → 客户端 127.0.0.1:18080 → 转发入口 127.0.0.1:40512
                                         ↓ 透明 TCP
Linux  服务 127.0.0.1:8080 ← 服务端 127.0.0.1:39821 ← 转发出口
```

**出口**：用 `--allow-target` 把此服务端限制为一个目标。这里的回环地址指 Linux 本机。

```bash
D="$HOME/.simple-tunnel/identity"
target/release/twinferry-core server --host 127.0.0.1 --port 39821 --allow-target 127.0.0.1:8080 \
  --cert-file "$D/server-chain.pem" --key-file "$D/server-key.pem" \
  --token-file "$D/client.token"
```

**转发层**：需要一条已就绪的 `40512 → 39821` 通路，外层目标是服务端的端口，不是业务端口 `8080`。可以用[建立映射](#建立映射)中的任一种方式，也可以在 Mac 终端单独运行 [uu-client](../../transports/uu/docs/configuration.md#uu-client) 连接 Linux 上的 `uu-host`。将 `DEVICE_ID` 替换成设备列表返回的值：

```bash
uu-client login
uu-client devices
uu-client run --device DEVICE_ID --target 127.0.0.1:39821 --listen 127.0.0.1:40512
```

**入口**：用 `--target` 指定出口连接的业务目标。`--server` 指向本地转发工具，`--server-name` 仍填写出口证书身份。

```bash
D="$HOME/.simple-tunnel/identity"
target/release/twinferry-core client --host 127.0.0.1 --port 18080 --target 127.0.0.1:8080 \
  --server 127.0.0.1:40512 --server-name exit.tunnel.test \
  --ca-file "$D/ca.pem" --token-file "$D/client.token" --connect-timeout 45000
```

也可在 [Mac 控制台](../../apps/macos/docs/operations.md#入口与分流)选择「固定 TCP 映射」。配合「UU 远程」线路时，把出口端点设为 `127.0.0.1:39821` 即可，不需要上面的转发层命令。两种方式选一种。固定目标不参加业务分流，不启用系统代理、透明代理或 TUN。客户端固定目标只控制本入口如何发送 OPEN，不能替代[服务端的目标限制](../../docs/security.md#身份与授权)。

**验收**：以下假设目标测试服务的 `/probe/<标识>` 会回显请求标识及当前实例标识，并记录请求。先在 Linux 本机确认服务及实例标识，再在 Mac 上使用每次不同的标识：

```bash
ID=$(uuidgen)
echo "$ID"
curl --noproxy '*' -fsS --max-time 75 "http://127.0.0.1:18080/probe/$ID"
```

核对响应的实例标识及 Linux 服务日志中的同一请求。仅当使用专属测试映射时，可停用该映射做对照：新请求应失败，目标应无对应记录；恢复后用新标识复验。端口监听、出口 TLS 验证或固定目标建链成功都不能代替应用响应。非 HTTP 服务使用该服务自己的客户端验证；隧道不改写应用地址、Host、证书名称或重定向。
