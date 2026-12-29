# Wataru 内核宿主

本目录把[代理内核](../core/README.md)组装成唯一的可执行文件 `wataru-core`：命令行角色、后台监管、UU 与 Cloudflare 组件、控制台适配器和规则下载。[Mac 应用](../apps/macos/ARCHITECTURE.md)内置它，[Linux 软件包](../docs/linux.md)里的 `wataru` 和 `wataru-server` 也是它。日常使用请直接安装这两种成品，不必单独运行以下程序。

## 从源码运行 TCP 代理

1. 在完整的 Wataru 工作树中，用 [Rust](Cargo.toml) 1.100 或更高版本和 C 编译器从仓库根构建：

   ```bash
   cargo build --locked --release --manifest-path hosts/Cargo.toml -p wataru-app
   ```

   入口和出口是同一个可执行文件 `hosts/target/release/wataru-core` 的不同角色。下文两个终端均先从仓库根执行 `cd hosts`。

2. 按[身份与凭据](docs/identity.md)准备出口证书、可信 CA 和独立客户端凭据。示例用私有 CA、证书 DNS 名 `exit.wataru.test` 和同机回环。不要使用仓库中的公开测试材料部署服务。
3. 分机运行时，请先确认[传输线路](../docs/transports.md)能把入口端的 TCP 连接送到出口监听点。已有[端口映射](docs/port-mapping.md)或[外部 Cloudflare 转发器](docs/cloudflare.md)时，将下方 `--server` 改成入口实际拨号地址；`--server-name` 则必须匹配出口证书。

出口终端：

```bash
D="$HOME/.wataru/identity"
target/release/wataru-core server --cert-file "$D/server-chain.pem" --key-file "$D/server-key.pem" --token-file "$D/client.token"
```

入口终端：

```bash
D="$HOME/.wataru/identity"
target/release/wataru-core client --server 127.0.0.1:57723 --server-name exit.wataru.test --ca-file "$D/ca.pem" --token-file "$D/client.token"
```

应用连接 `127.0.0.1:57724` 即可使用 SOCKS5、普通 HTTP 或 HTTPS CONNECT。用 `curl --noproxy "" --socks5-hostname 127.0.0.1:57724 https://example.com/` 传递域名，再对照出口目标记录和响应。更多检查、后台启停和超时设置见[运行手册](docs/operations.md)。

## 入口与路径

- **手动代理**：未指定 `--policy-file` 时，`client` 角色将目标交给出口解析和连接。要对普通代理请求按[分流规则](../docs/policy.md)选择直连或代理，追加 `--policy-file /absolute/path/policy.json`。命令行只配置一条锁定的 TCP 线路，不管理 UU 或 Cloudflare 进程，也不能在运行中更换出口；多个出口和线路由[桌面端](../docs/routing.md)配置。
- **固定 TCP**：指定 `--target 127.0.0.1:8080` 后，本地端口不再接受代理协商；目标是**出口机**上的服务，任何分流策略都不会将其改为本机直连。客户端选定目标不能代替服务端的 `--allow-target`。见[完整示例](docs/port-mapping.md#固定-tcp-映射)。
- 两种入口默认只绑定回环，不验证本地使用者。SOCKS5 只接受 TCP CONNECT，不实现 BIND 或 UDP ASSOCIATE。每条 SOCKS5、CONNECT 和固定 TCP 连接、每个普通 HTTP 请求独立建链；不重放已经交接的业务。
- [系统代理、透明代理和 TUN](../apps/macos/docs/capture.md)不是命令行监听开关。透明流使用系统提供的目标与应用信息；Packet Tunnel 按系统目的路由决定接管范围，已接管的 IP 包送往真实 [Linux IP 出口](../docs/linux-tun.md)。各方式的解析位置详见 [DNS](../docs/dns.md)。

## 模块

[Cargo 工作区](Cargo.toml)除本目录的模块外，还有 [networking](../networking/) 中的本地 TUN 与规则订阅、[Linux 管理命令](../packaging/linux/manager/)和只供测试的 [tests/lab](../tests/lab/)。它与 [UU 工作区](../transports/uu/Cargo.toml)分开锁定依赖：升级这里的依赖不连带重新验收 UU，GPL 的 UU 代码也不链接进来。下表的 crate 名均为 `wataru-` 加模块名，「建立在」省略间接依赖，**粗体**是内核模块。

| 模块 | 职责 | 建立在 |
|---|---|---|
| [process](process/src/lib.rs) | 实例记录与归属、父子通道、文字日志的输出、启动时遗留状态的清理 | **base** |
| [roles](roles/src/lib.rs) | `client`、`server` 角色的参数、环境变量和事件上报，桌面入口的会话，出口身份目录的签发与核对 | process、**client**、**server** |
| [transports](transports/src/lib.rs) | 内置 UU 与 cloudflared 组件的监管、线路状态和外层归因 | process、**config** |
| [supervisor](supervisor/src/lib.rs) | 后台监管、控制通道、事件记录、启动交接和运行中切换 | roles、transports |
| [fetch](fetch/src/lib.rs) | 规则更新使用的 HTTPS 下载 | **policy**、**http1**、**tls** |
| [control](control/src/lib.rs) | 控制台适配器：预检、启动、切换和出口的管理 | supervisor、fetch |
| [rule-import](../networking/rule-import/src/lib.rs) | 解析 Clash 与 Mihomo 的规则文件，不访问网络和其他文件 | — |
| [rule-sources](../networking/rule-sources/src/lib.rs) | 订阅下载，推荐规则的快照与更新 | fetch |
| [local-tun](../networking/local-tun/src/lib.rs) | 本地 TUN 的用户态协议栈与选路引擎 | rule-sources、**dns** |
| [manager](../packaging/linux/manager/src/lib.rs) | GNU Linux 出口的安装、配置和服务管理 | roles、transports |
| [app](app/src/main.rs) | 可执行文件，按角色分派 | control、manager、local-tun、rule-import |

transports 和 supervisor 不读取隧道凭据，也不经手业务字节。UU 与 cloudflared 分别提供到出口的回环 TCP 端点，使用独立的外层授权。传输状态经父子通道提供给入口进程；单个辅助进程退出时只重建该组件，不更换本地代理监听。组件的共享、停用和[随线路释放](../docs/transports.md#组件的生命周期)由[线路池](transports/src/pool.rs)负责。

角色由第一个参数选择；Linux 软件包中的同一个文件按程序名充当管理命令和出口。`daemon` 角色和 [bin/tunnel](bin/tunnel) 负责进程监管、就绪控制和启动配置，不处理业务字节。`local-tun`、`subscription` 和 `recommended` 由 Mac 应用启动，[理由](../docs/adr/0008-local-tun-roles.md)另述。[macOS 控制台](../apps/macos/Package.swift)通过 `desktop` 角色的[适配器](control/src/adapter.rs)管理本地入口，加 `--role server` 时管理本机网络出口，见[本地接口与数据口径](../docs/control.md)。

处理命令行差异时先区分[选项解析](roles/src/cli.rs)与[环境变量](roles/src/config.rs)。排查监听状态或日志丢失时先看[角色外壳](roles/src/shell.rs)与[日志出口](process/src/log.rs)，不要从展示文本反推握手完成。

[身份与凭据](docs/identity.md) · [运行手册](docs/operations.md) · [配置模板](tunnel.env.example) · [端口映射](docs/port-mapping.md) · [手动 Cloudflare](docs/cloudflare.md) · [贡献与回归](CONTRIBUTING.md)
