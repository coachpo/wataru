# Wataru 开发和验证

[仓库操作规则](AGENTS.md) · [架构与专题](ARCHITECTURE.md) · [验收索引](docs/product-e2e.md)

## 工作区和环境

从仓库根执行命令。Rust 代码使用 1.100.1，分为三个各有 Cargo.lock 的工作区：

- [core](core/Cargo.toml)：代理内核，只引用自己目录内的内容，可以[单独构建和使用](core/README.md)。
- [hosts](hosts/Cargo.toml)：可执行文件、后台监管、传输组件和控制台适配器，还包含[本地 TUN](networking/local-tun/)、[规则订阅](networking/rule-sources/)、[Linux 管理命令](packaging/linux/manager/)和只供测试的 [tests/lab](tests/lab/)。它依赖内核，反过来不成立。
- [transports/uu](transports/uu/Cargo.toml)：UU 组件，以 GPL 授权，代码不得链接进前两者。

Mac 应用与系统扩展使用 Swift 6 / SwiftPM，最低部署版本为 macOS 14。构建脚本和集成检查还使用 Bash、Python 3 和 C 工具链。

使用专属一次性容器、只读源码挂载或源码副本，临时产物和缓存不要写回工作区。装有 OrbStack 时显式使用 `docker --context orbstack`，否则沿用当前 context。依赖准备与实际断网检查分离。只用 `core/test/fixtures/` 和各模块 `tests/fixtures/` 里的公开测试材料，以及测试时生成的身份；不得挂载私人配置、真实 `tunnel.env`、账号目录或服务凭据。测试时隔离 HOME、XDG_STATE_HOME、TUNNEL_ENV、TUNNEL_STATE_DIR 等位置。网络故障、TUN 和路由只在独立 Linux 网络空间实验。检查完成清理本次创建的容器、临时卷和镜像。

随包的 cloudflared 由 [lock.json](packaging/runtime/lock.json) 锁定版本和摘要。只构建和验证本机架构：macOS 仅限 arm64，GNU Linux 支持 arm64 和 amd64。不能用转译或交叉编译代验。产品和自有组件统一以 [VERSION](VERSION) 为准，改动时同步 [core/Cargo.toml](core/Cargo.toml)、[hosts/Cargo.toml](hosts/Cargo.toml)、[transports/uu/Cargo.toml](transports/uu/Cargo.toml) 和锁文件，打包会核对。协议与线路能力分别协商。

## 设计与实现

- 工程质量优先于实施速度和工作量。不为节省时间或减少改动而牺牲正确性、可维护性或必要的验证。
- 已确立的组件职责、数据访问范围、控制方向、状态归属、契约和凭据模型是设计前提。存在不改变这些边界的可行方案时优先采用。确需改变时，明确受影响的约束及现有边界无法满足需求的原因，作为独立决策提出。
- 仅实现当前需求和已接受约束所必需的功能。保留已确认适用的安全、隐私和运营义务。新增强制要求的适用性由用户确认。
- 默认基于正常使用场景和乐观假设设计，信任已有契约、内部不变量和框架保证。只有明确且高置信度的证据表明存在具体风险时，才增加额外的校验、检查、错误处理、回退、冗余或防御机制。
- 不因业务主题自行增加需求、滥用防护、保守限制或对抗性加固。
- 修复经证实的根本原因，覆盖请求范围内所有受影响位置。避免局部补丁、临时绕行和重复实现。
- 优先复用适用的代码和依赖。仅为解决具体问题引入新的抽象、层次或特例。
- 优先沿用项目中适用的工程约定，参考与项目实际版本相符的官方指导。升级和新项目采用当前指导。
- 按职责组织源文件。项目没有明确大小限制时，不自行设置行数上限，不仅为缩短文件而拆分。
- 设计和审查公共 API 时，从调用方角度评估可发现性、防误用能力、错误处理、配置和演进能力。
- 注释解释不显而易见的理由、不变量、安全约束或外部系统的特殊行为，不复述代码或记录变更历史。公共 API 文档描述其契约。
- 改动不夹带无关清理。任务结束前移除本次创建的临时文件和调试代码。

## 设计前提

- 不预设尚未确定的运营主体、运营地点或首发市场。
- 不围绕假想的计费档位或配额设计。默认采用官方支持的限制最少的选项，不例行估算用量或检查配额。实际限制决定需求可行性时，在获授权的目标环境中验证。
- 评估技术可行性时，仅就已明确的外部约束说明具体依据、实际影响和未核实部分。限制使需求无法实现时，说明技术阻塞和恢复条件。

### 跨单元约束

- 接管、目标识别、分流、默认出口、线路和出口身份分别维护。入口策略由 [policy](core/crates/policy/) 解释，配置怎样运行由 [config](core/crates/config/) 得出；[本地 TUN 适配](networking/local-tun/)复用已有匹配、分类和 DNS 组件，规则预览须走相同的决策逻辑，不能在 Swift 再实现一套规则或运行计划。固定 TCP 目标始终由出口解析和拨号，线路端点和诊断不走普通业务分流。
- 更换默认出口、线路和规则不重启入口，不迁移已有连接，也不重放请求。候选先完成认证再发布，失败时原来的路径不变；只有入口确认之后，监管者和控制台才更换各自记录的配置。本机直连是用户的选择，不是代理失败后的去处。见[选路与切换](docs/routing.md)。
- [Mac 网络出口](apps/macos/docs/exit.md)与本地代理有各自的身份、监听、监管者、状态和日志，启停互不影响。服务器私钥只留在出口的身份目录里，不进入备份、导出、应答和日志。
- [TCP](core/docs/tcp.md#线上协议) 和[数据报](docs/packet.md)使用 TLS 1.3、`TLS_CHACHA20_POLY1305_SHA256` 和 AUTH `0x01`。按用途只提出 `wataru/tcp-1` 或 `wataru/packet-1`，不得降级。变更套件时核对记录用量和 KeyUpdate 支持。
- 校验证书链、预期服务器身份和 ALPN 后才能发送独立客户端凭据。服务器仅在认证成功且完整解析 OPEN 后访问目标。服务端不用 mTLS，TLS 握手完成不代表客户端已通过应用认证。本机桥使用独立 `wataru/local-1`；核对本代证书后再提交令牌，收到单字节确认前不发目标信息。变更本机桥要验证独立 Swift 进程，不能只依赖 SwiftPM 测试宿主。
- 内置 UU 只提供本机回环上的 TCP 字节流。组件不得获得隧道凭据或私钥，断线由组件自己恢复，进程退出由监管者恢复，不另建重连循环。UU 会话、路径和本地端口的变化不改变配置版本。
- 远端 IP 隧道在接管之前配置系统路由，接管后的包只送往真实出口；不能用 Packet Tunnel 做本地代理、内容过滤或 DNS 拦截器。透明代理和 DNS 是独立 Provider。禁止在未授权的主机上启用扩展或改动系统网络。
- [本地 TUN](docs/local-tun.md)与现行系统接管互斥。系统服务只管理已核验的临时接口、限域路由与 DNS；传输、订阅、规则执行和应用识别不提权。不得向服务开放命令或用户自选路径。只在已确认的同代代理监听上交付业务，缺少身份、归属或权限时不能猜测、直连或借用其他入口。
- 自动换线限同一身份、新建连接且无业务数据交接，证书、认证、目标和 HTTP 错误不得视为传输故障。更换出口只能由用户发起，或由写明出口的规则决定。锁定和强制规则不能被故障处理或临时学习绕过。跨入口选择仅限用户明确绑定的目标和组；外部规则不能修改组成员、接管范围、账号或更新权限。控制、检查、代理与 TUN 统计按[计量边界](apps/macos/docs/connections.md#统计边界)区分。
- [入口与线路](docs/transports.md)分开验证：按入口核对监听、实例和实际流量。UU 远程和 Cloudflare 的内置组件由所属入口监管；通用 TCP 只拨指定地址，不接管外部进程。直连出口与复用已有映射须分别验证，不按名称、地址或端口推断提供方或上游。验证同设备切换时先释放原主控；不要用另一条线路成功代替目标线路成功。
- 内核的交接、背压与半关闭按[内核贡献指南](core/CONTRIBUTING.md#内核不变量)核对。进程归属、状态版本、未确认操作及计量遵守[控制契约](docs/control.md)；按[安全边界](docs/security.md)隔离配置、授权、签名材料和诊断数据。引擎不得改变宿主进程，进程和组件的约束见[宿主贡献指南](hosts/CONTRIBUTING.md#宿主不变量)。

## 兼容与迁移

- 默认不保留向后兼容性。仅在用户明确要求或经验证仍需支持的调用方、升级、恢复或其他契约确实依赖时，保留兼容层、别名、回退、双路径或格式转换。
- 获准替换实现时，同步更新受影响的调用方、配置、派生契约、测试和文档，在授权范围内移除过时实现，只保留一个当前实现。

升级不会停止仍在运行的旧后台，新版要能查询和停止它，旧版也要能停止新版启动的后台，回退才走得通。因此[监管者](hosts/supervisor/src/lib.rs)的入口标识沿用 `client.js` 和 `server.js`，[系统扩展的放行名单](apps/macos/Extensions/FlowTransfer.swift)和[来源识别](apps/macos/Sources/LocalTunOwner/ProcessIdentity.swift)保留旧内核的 `.node`。它们只是标识，不对应包内的文件。旧监管者不认识运行中切换，以 `ERR_ACTION` 回应，控制台随后询问是否重启。

### 数据迁移

- 只有非生产数据受影响且没有保留要求时，可直接切换表结构或数据，不为保留可丢弃的数据引入分阶段迁移、回填、双读双写或数据转换。
- 用户或项目明确要求保留的数据，按实际保留和兼容要求设计迁移及验证方式。
- 已确认尚无生产部署，且无升级、恢复或保留义务依赖迁移历史时，可在获准修改迁移的任务中重写、合并或重新生成基线。仅凭未发现生产部署证据不能认定满足这些条件。
- 出现新的生产部署配置、部署作业、生产环境文件或其他实质性证据时，重新核对迁移基线的适用条件。
- 已有生产部署时，不改写或合并已发布的迁移。本地数据可丢弃不构成删除迁移历史的依据。部署事实的更新本身不改变现行迁移政策。

用户保存的配置、身份、UU 授权与运行归属是不同的数据。更新软件包不得覆盖用户身份或接管未归属的进程。应用的配置格式带版本号，旧格式在首次改写前保留原件，更高的版本拒绝载入而不覆盖，见[配置格式](apps/macos/docs/migration.md#配置格式)。应用只恢复[完整配置备份](apps/macos/docs/backup.md)，不迁入程序路径、登录项注册和未完成事务；保留原始资料及回退途径。验证[托管身份迁移](apps/macos/docs/migration.md#解除对外部身份文件的依赖)时同时核对当前、待处理和回退配置，原件不可用后须用新连接复验。

## 验证改动

- 使用能充分覆盖受影响行为的最小范围现有检查。仅在用户或项目要求、较窄检查不足时运行完整套件。
- 仅因相关变更、失败或未解决的重大问题重复或扩大检查。复用结果前确认代码、配置、环境及其他相关前提仍然适用。
- 验证必须直接覆盖所声称的属性。
- 不为通过测试而削弱断言、隐藏真实错误、删除必要行为或针对测试输入特判。预期行为有意改变时，同步更新对应测试。
- 优先在可观察的行为边界上复用已有覆盖，不写只复述实现或仅提高覆盖率的测试。
- 修复可在行为边界上复现的缺陷时，补充或完善能够在修复前失败的回归测试。
- 测试结果应当确定，不依赖执行顺序。除被测对象本身涉及外部集成外，不依赖外部服务。并发测试优先使用确定性的协调机制。
- 一次性编辑、删除和清理通过审查或临时检查验证，不留下专用测试。持久测试应验证可观察契约，包括禁止发生的行为。

不能用进程存在、DNS 缓存或历史验收推测连接成功。改动监管、传输或策略时，保留授权前零访问、强制规则不降级、失败不伪报、请求不重放，以及取消和排空后可回收的断言。网络扩展的编译、设置对象和替身不能代替真实系统接管。

### 端到端验收

- 根据验收文档中各场景的有效记录选择重跑范围。优先以“已评估至”的提交为比较基点，没有时使用最近通过的提交。
- 使用 `git diff <比较基点> <受验提交>` 检查相关改动，结合用户流程、契约、部署配置、运行环境和测试夹具判断影响。没有通过记录的场景视为受影响。新增行为缺少覆盖时补充场景。
- 影响范围无法可靠界定，或环境、工具链变化影响整个验收范围时，运行完整验收。
- 未受影响且原有证据仍适用的场景可沿用原结论，将“已评估至”更新为受验提交，保留最近通过的提交及执行证据。
- 场景通过后，记录受验提交的完整 SHA、环境或部署标识、结果及必要证据，移除该场景的“已评估至”。
- 失败、受阻或未验证的场景保留原通过记录和“已评估至”，注明本轮状态及缺少的条件。
- 从未提交的工作区构建得到的结果可以记录，但不更新通过提交和“已评估至”。
- 记录的提交从当前分支不可达时，可改指默认分支上经核实差异不影响该场景的提交，并注明依据。无法确定等价提交时，移除不可达的“已评估至”，不可达的最近通过记录按无有效通过记录处理。
- 每个场景只保留当前有效的验收结论。不得将沿用的结论表述为本轮实际执行的结果。项目要求追溯的旧版证据、失败反例与配对性能基线单独保留，必须标明当时的工作树或构件，不能计入当前通过。

## 验证命令

只在准备镜像时联网，检查在断网容器中进行。[bin/source-tar](bin/source-tar) 只取没有被忽略的文件，工作树里真实的 `tunnel.env`、凭据和构建产物不会进入镜像层或容器；构建产物写入容器内的 `/build`。在 Bash 中执行：

```bash
set -eo pipefail
engine=(docker)
if [[ -d /Applications/OrbStack.app ]]; then engine+=(--context orbstack); fi
unset DOCKER_DEFAULT_PLATFORM
bin/source-tar | "${engine[@]}" build --target core -t wataru-core -f .github/scripts/ci.Dockerfile -
run_core() {
  bin/source-tar | "${engine[@]}" run -i --rm --init --network none --env-file .github/scripts/isolated.env \
    -w /work wataru-core bash -ec 'tar -xf -; exec "$@"' -- "$@"
}
run_core bin/test-core
run_core bin/test-policy
run_core bin/test-dns
run_core bin/test-sdk
```

跨模块回归为 `bin/test-core`：检查内核与宿主的格式、Clippy、锁文件是否一致和除分流规则、DNS 外的全部测试，再用[独立的 Python 协议实现](tests/integration/wire.py)双向核对线上字节。给出参数时只运行 `cargo test`，按包名选择工作区，例如 `bin/test-core -p wataru-tunnel`。窄范围命令见[内核回归表](core/CONTRIBUTING.md#按改动选择检查)和[宿主回归表](hosts/CONTRIBUTING.md#按改动选择检查)。

`bin/test-sdk` 检查内核能否脱离本仓库使用：只复制 `core/`，在空目录里构建、测试、运行示例，再由工作区之外的工程收发真实流量。

`bin/test-policy` 验证规则、双栈投影、数据库和在线更新；`bin/test-dns` 验证 DNS 报文、应答缓存和直连解析。按策略选择解析位置属于选路，由 `bin/test-core` 覆盖。独立进程检查见[协议复现](docs/protocol-e2e.md#复现)和 [DNS 复现](docs/dns-e2e.md#复现)。Git 工作区另查 `git diff --check`、`git diff --cached --check`。

### 本地 TUN 与订阅

选路引擎、订阅、推荐规则和规则解析的用例属于 `bin/test-core`，单独运行时用 `bin/test-core -p wataru-local-tun -p wataru-rule-sources -p wataru-rule-import`。用例会执行合成的归属助手，临时目录须允许执行。

协议栈另用真实 IP 帧检查：测试经私有数据报套接字充当虚拟网卡，不创建设备，也不改网络设置。在同一断网容器内执行：

```bash
cargo build --locked --manifest-path hosts/Cargo.toml -p wataru-app
python3 -IB networking/local-tun/tests/utun.py "$CARGO_TARGET_DIR/debug/wataru-core"
python3 -IB networking/local-tun/tests/streams.py "$CARGO_TARGET_DIR/debug/wataru-core"
```

[直连落点](tests/local-tun/isolated-direct.py)需要给网络空间增加地址，只在独立容器里运行，准备及隔离限制见[专项验收](docs/local-tun-e2e.md)。不要借用在用代理、系统网卡或登录状态。

### UU 和四进程

[UU 工作区指南](transports/uu/CONTRIBUTING.md)说明从源码构建两种独立程序。准备[锁定依赖和回环描述](transports/uu/docs/testing.md)，按[四进程验收](docs/uu-e2e.md#一次跑完-uu-与内核互通)在临时 Linux 副本内执行，Cargo 输出设置为独立临时位置：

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

它还会构建内核和[测试对端](tests/lab/)，须一并预取 `hosts/Cargo.toml` 的锁文件依赖。若测试容器不带 Rust，使用 [integration.yml](.github/workflows/integration.yml) 的 `--binaries` 输入。加入 `--tun-helper` 和 `--quic` 必须先具备专用设备、网络权限和相应依赖。UU 源码默认的应用描述只连接本地实验环境；发行包不用于合成账号登录。官方主控连接自建主机与内置主控连接官方被控端是两个互通方向。[独立浏览器和自建主机](transports/uu/docs/testing.md)的检查不能替代[官方被控端现场验收](transports/uu/docs/official-macos.md)。

### 网络、恢复和资源

- [bin/test-network](bin/test-network) 运行 tc netem、本机扩展桥、真实 Linux TUN、UDP、QUIC、长时中断与性能测试。按[容器说明](docs/network-e2e.md#复现)准备复现环境。单独检查 Linux 虚拟接口可运行 `tests/network/linux-lab`，它自动在独立容器中准备工具和执行测试。
- `bin/test-network performance policy` 对照单线路使用策略后的入口；`performance rules` 检查真实规则表的冷加载、热查询与双栈投影。TCP 两种模型各自使用一或两个中间转发器，不替代真实 UU 和 cloudflared。
- `bin/test-network soak 1800`、`soak-udp 1800`、`packet 1800` 按固定工作集持续统计。区分实际载荷和重传，比较相同工作集下的 CPU、RSS、FD 和往返耗时。测试桥只负责投递系统侧字节，不能代替实际 Apple 网络接管。
- [Cloudflare 隔离检查](docs/transports.md#离线验证)使用官方程序和本地 WSS。不得为复测而连接线上账号或修改本机信任。

## GNU Linux 构建

只在原生 GNU Linux 容器中构建当前架构，禁止交叉编译和转译运行。准备 Rust、cc、readelf、Python 3.11+、Bash、curl、tar、gzip 和 sha256sum。随包程序的来源和 cloudflared 的校验见[内置组件说明](docs/runtime.md)。本地示例为 arm64，amd64 交给[原生 CI](.github/workflows/linux.yml)。使用已隔离的工作目录，准备阶段：

```bash
target=aarch64-unknown-linux-gnu
cargo fetch --locked --target "$target" --manifest-path hosts/Cargo.toml
cargo fetch --locked --target "$target" --manifest-path transports/uu/Cargo.toml
WATARU_RUNTIME_CACHE=/cache python3 -IB packaging/runtime/fetch.py linux arm64 /tmp/preflight
```

保留临时缓存，在离线源码副本中：

```bash
export CARGO_NET_OFFLINE=true WATARU_RUNTIME_CACHE=/cache WATARU_RUNTIME_OFFLINE=1
bin/build-linux arm64
```

将成品和同名的 `.sha256` 只读挂载到不含 Rust 工具链的临时验证容器。常规验包用 `docker run --user 65534:65534`，在仓库副本运行 `python3 -IB tests/packaging/linux.py "/packages/wataru-v$(cat VERSION)-linux-arm64.tar.gz"`。另在有 TUN 和 NET_ADMIN 的专用空间运行 `tests/packaging/linux-ip.py`。具体参数见 [linux.yml](.github/workflows/linux.yml)。不要以测试权限配置真实出口。

## 原生控制台

仅在明确获准的 Apple 芯片 Mac 上运行。Linux 容器不能验证 Apple SDK、SwiftUI、签名或系统服务。使用临时用户目录、源码副本和公开测试材料。

在获准环境按锁文件取得内核与宿主的依赖后，从根运行 `bin/test-macos`，可用 `--filter CaptureTests` 窄测。按 [Mac 贡献指南](apps/macos/CONTRIBUTING.md#验证边界)分别构建普通及 Loopback 版本，覆盖独立 Swift 进程的握手。构建普通包后用 `bin/test-macos --with-local-tun --filter LocalTunRuntimeTests` 验证应用与实栈交接；不要将伪接口、离屏视图或匿名 XPC 结果标为真实特权接管。再按[跨包检查](docs/native-pair-e2e.md)验证包内 Mac 后台与真实 Linux TUN 的互通。系统接管、正式签名、公证与远程发布不属于离线包测。

## 文档

- 对已有内容执行删除测试，对新增内容执行必要性测试。删除或不写这一条后，读者或执行者会具体做错什么，或会失去哪项无法从仓库其他权威来源获得的必要信息？无法回答的内容不新增，已有内容列为删除候选。
- 不复述读者默认就会执行的做法，不记录没有实际诱因的否定声明。存在容易导致错误判断的具体诱因时，在诱因所在位置说明约束及原因。
- 对话中的纠正和一次性说明默认只作用于当前任务。只有会持续影响后续工作的事实或约束通过必要性测试后，才写入文档或 `AGENTS.md`。
- 普通文档描述当前状态，直接更新或删除过时内容，不记录变更经过。CHANGELOG、ADR、约束登记和验收记录按各自的历史记录约定处理。
- 文档保留项目目标、职责与契约边界、决策理由、领域语义、操作及验收方法、故障恢复、已知限制、未决工程事项和必要的演进策略。
- 不复述代码、配置或 schema 已能表达的实施细节。链接权威来源，保留其中无法查到的约束、理由、限制和恢复方法。
- 外部链接限于公开权威资料、项目自有的主机和代码仓库（含私有仓库）及本地开发地址。受限材料、会话、临时分享链接或仓库外本机路径承载的必要事实写入正文。

项目文档使用中文。更新配置、帮助、行为测试及说明时保留必要的诊断日志，不写入敏感材料。示例的原始命令、协议名称、日志和错误文本按实际输出保留。

### 多单元文档

跨单元的职责、契约和流程写在仓库根目录。只涉及一个单元的内容写在该单元目录。跨层通过链接引用，不重复维护正文。

### ADR 编号

多个 ADR 目录共用全仓唯一编号。新 ADR 使用全仓下一个可用编号。

## 界面文案

- 删除一句话若不会让用户做错事，也不会丢失同屏其他位置找不到的必要信息，就不保留。同一事实只说一次，放在最接近相关操作的位置。
- 只有会影响用户理解或行动时才显示提示。空区块和未启用功能仅在需要引导、说明状态或提供操作入口时展示。
- 不向用户解释与其操作无关的数据模型、校验顺序、内部配置、标识或算法。标签足够清楚时不另加控件说明。
- 精简文案时保留必要的操作确认、同屏唯一展示的值及承担实际功能的文字。

## 提交约定

- 每个提交围绕一个独立的工程目的，包含相关实现、测试和必要文档，保持可独立审查。不同目的的改动分别提交。
- 使用 [Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/)，格式为 `<type>: <description>`。类型为 `feat`、`fix`、`chore`、`refactor`、`docs`、`test`、`build`、`ci` 或 `perf`。仅在有助于理解时使用 `<type>(<scope>): <description>`。
- 描述反映实际差异，使用英文小写祈使语气，末尾不加句号。主题尽量不超过 72 个字符。
- 按提交环境要求提供英文正文；无法仅从主题和差异判断原因时，说明问题及其影响、解决思路和必要的兼容或迁移要求。主题与正文之间空一行，不重复罗列文件和代码差异。
- 破坏性变更在类型或作用域后的冒号前添加 `!`，或使用 `BREAKING CHANGE:` 页脚，说明不兼容的行为及必要的迁移步骤。

## 拉取请求（PR）

- 标题沿用项目提交主题格式，类型和描述概括整体变更。
- 正文使用英文，按以下顺序组织，省略没有内容的部分。
  - `Summary` 用一至三句话说明改动及原因。
  - `Changes` 列出主要变更。明确指出数据模式、迁移、配置、环境变量和公共 API 的变化。破坏性变更以 `**Breaking:**` 开头。
  - `Testing` 列出实际运行的命令及结果。未运行检查时写 `Not tested`。与本次改动无关的失败也应说明失败项及现象。
  - `Notes` 仅写审查者需要了解的限制、合并后的手动步骤或需重点审查的事项。
- 根据实际分支差异、提交及验证证据撰写正文。只在分支名、提交或请求提及时引用关联议题。不推断工期、工作量或人员安排。
