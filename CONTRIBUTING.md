# 开发与验证

[文档导航](docs/README.md) · [仓库指引](AGENTS.md) · [架构与协议](docs/architecture.md)

## 开发环境

网络内核采用 CommonJS 和 Node.js 内置模块。运行时为 `^24.22.1 || ^26.12.1`，无需构建或安装依赖。可选的 [Mac 入口](docs/macos.md) 使用 Swift 6 与系统框架，并内置独立仓库 [uu-transport](https://github.com/coachpo/uu-transport) 中的 `uu-client`。快捷脚本和相关测试需要 Bash 与常用命令行工具。测试证书、私钥和固定凭据位于 `test/fixtures/`，均为公开测试材料，禁止用于实际部署。

测试在一次性容器中使用源码副本，工作目录为副本根目录。默认关闭外部网络，只用回环 TCP 和 TLS。使用适用的 Docker 引擎，装有 OrbStack 时显式选择 `orbstack`，无需切换默认 context。不要挂载用户配置、凭据或状态目录。以下示例用 Bash，将 `engine` 设为实际使用的命令。

```bash
engine=(docker)
# OrbStack 环境使用 engine=(docker --context orbstack)
image=node:24-bookworm

run_tunnel_check() {
  tar --format=ustar -cf - ./*.js src/*/*.js package.json bin/tunnel tunnel.env.example \
    test/*.js test/fixtures/*.js test/fixtures/tls-*.pem |
    "${engine[@]}" run --rm --init -i --network none -w /tmp/project \
      -e HOME=/tmp -e TUNNEL_ENV=/tmp/tunnel.env -e TUNNEL_STATE_DIR=/tmp/tunnel-state \
      "$image" sh -ec 'tar xf -; exec "$@"' -- "$@"
}

run_tunnel_check node --version
run_tunnel_check npm test
```

可将 `image` 换为满足运行时范围且具备 Bash 的 Node.js 26 镜像。执行前核对实际 `node --version`。若本地镜像不符合范围，选择对应的受支持补丁版。

## 验证命令

下表列出容器内命令，可直接接在 `run_tunnel_check` 后面。按影响范围选择窄测，跨模块使用 `npm test`，覆盖 `test/*.test.js`。先验证可观察行为，再核对语法和补丁。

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

```bash
run_tunnel_check sh -ec 'for file in ./*.js src/*/*.js test/*.js test/fixtures/*.js; do node --check "$file"; done'
run_tunnel_check bash -n bin/tunnel
run_tunnel_check bash -n tunnel.env.example
git diff --check
```

`git diff --check` 在版本库根目录执行。直接运行脚本的测试必须使用独立的 `TUNNEL_ENV` 和 `TUNNEL_STATE_DIR`。隔离测试的 `server-dial-gate.js` 和 `path-role.js` 仅用于协调 DNS、接管、写队列与采样，不能作为运行配置。

`test/desktop-uu.test.js` 使用[组件替身](test/fixtures/uu-helper.js)，只验证本项目一侧。改动监管、客户端关闭流程或组件接口时，还要用 uu-transport 的[四进程检查](https://github.com/coachpo/uu-transport/blob/main/docs/testing.md#uu-client-与主机互通)验证真实的 `uu-client`、`uu-host` 和本项目两端。

## 原生控制台

Linux 容器不提供 macOS SDK。仅在获准直接进行原生验证的 Mac 上，从仓库根执行下列命令。Node 测试仍用上面的一次性容器。不要挂载真实用户配置。

```bash
bin/test-macos
bin/build-macos
codesign --verify --strict "apps/macos/.build/Simple Tunnel.app"
```

`bin/build-macos` 从 uu-transport 源码构建组件，前提和选项见[构建和打开](docs/macos.md#构建和打开)。[bin/test-macos](bin/test-macos) 使用组件替身，不需要 uu-transport。它使用临时源码副本和独立的用户目录、SwiftPM 缓存、测试凭据及回环端口，附加参数传给 Swift Testing（例如 `--filter LifecycleTests`）。需要 PATH 中有受支持的 Node。仅直接运行 SwiftPM 而未提供隔离根目录时，不会自动启动回环集成用例。默认 SDK 缺少 SwiftUI 宏插件时，两个脚本都可以用 `SDKROOT` 指定其他 SDK。普通测试不注册登录项或修改系统偏好。UI 与系统交互的检查边界见[验收记录](docs/macos-acceptance.md)。

## 持续运行检查

```bash
run_tunnel_check npm run test:soak -- A 1800
run_tunnel_check npm run test:soak -- B 1800
```

A 用两个独立 TCP 转发点表示入口和出口连接器，B 用一个独立端口映射表示本地到远端的可观察通路。两者各自启动完整角色进程。最后一个参数是负载阶段的秒数，默认 1800。每条链路单独判断，模型不模拟厂商的控制面、认证会话或路由策略。

检查保持活动和空闲连接的同时轮换 SOCKS5、CONNECT 与普通 HTTP，然后重复中断和恢复转发端口。逐字节比对载荷，检查失败与新请求的结果。输出的 `bytes` 只累计校验通过的单向载荷，`failures` 是预期的断流和不可用应答数，意外失败会使检查失败。

在相同活动连接数的采样点比较 Linux 文件描述符、活动 TCP 资源及定时器。测试角色在采样时请求 GC，同时输出堆、ArrayBuffer 及 RSS。观察多轮趋势，不能用单次采样推断内存硬上界。`process.getActiveResourcesInfo()` 只覆盖维持事件循环活动的资源。

## 内核网络损伤检查

`test/netem.js` 使用 Linux `tc netem`，只允许在专属 Docker 容器的独立网络空间运行。要求只有 `lo` 且初始根队列为 `noqueue`。工具准备容器需能下载 Debian 包，实际实验容器无外部网络。不要对宿主、共用网络空间或真实转发器施加故障。

沿用开发环境中的 `engine`，从仓库根执行。准备与实验使用同一镜像，临时卷只包含 `tc` 和相关库。

```bash
(
  set -euo pipefail
  image=node:24-bookworm
  tools=$("${engine[@]}" volume create)
  trap '"${engine[@]}" volume rm "$tools"' EXIT
  "${engine[@]}" run --init --rm -v "$tools:/tools" "$image" bash -euc '
    apt-get update -qq
    DEBIAN_FRONTEND=noninteractive apt-get install -qy --no-install-recommends iproute2
    cp -L "$(command -v tc)" /tools/
    for lib in $(ldd "$(command -v tc)" | grep -Eo "/[^ ]*/lib(bpf|mnl|xtables|elf|cap)[.][^ ]+"); do
      cp -L "$lib" /tools/
    done'
  for model in A B; do
    tar --format=ustar -cf - ./*.js src/*/*.js test/netem.js test/fixtures/tls.js test/fixtures/tls-*.pem package.json |
      "${engine[@]}" run --rm --init -i --network none --cap-add NET_ADMIN \
        -w /tmp/project -v "$tools:/tools:ro" -e LD_LIBRARY_PATH=/tools \
        -e HOME=/tmp -e TUNNEL_ENV=/tmp/tunnel.env -e TUNNEL_STATE_DIR=/tmp/tunnel-state \
        -e PATH=/tools:/usr/local/bin:/usr/sbin:/usr/bin:/bin "$image" \
        bash -euc 'tar xf -; node test/netem.js "$1"' -- "$model"
  done
)
```

实验只对选定的回环 TCP 段引入单程延迟、抖动、随机丢包、带宽变化和短时全丢包。检查队列统计、传输暂停、既有连接恢复、后续请求与实际载荷。随机事件数和耗时不适合直接作为性能差异。

## 维护原则

- 保持模块内聚，协议、配置和入口变化同步修改相应调用方、帮助、测试和[职责文档](docs/README.md)。不要加入只有某个转发厂商才能解释的协议分支。
- 测试用真实字节流和可观测结果。涉及异步竞争时优先用事件、门控和可控时钟，验证取消与正常排空两条路径。不能只检查日志或仅凭端口监听宣告代理可用。
- 覆盖授权前不得拨号、失败不得报告成功、报文不得跨目标串流、关闭不得吞掉错误。涉及连接限额时同时验证故障后的可用名额。测试应在成功和失败时清理自己创建的进程、监听、数据和临时卷。
- 普通文档只描述当前接口和用法。文档改动核对本地链接、锚点、配置示例、CLI 帮助和可执行命令。说明性注释保留不易由代码直接表达的原因与约束。
