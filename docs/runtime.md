# 内置组件与构建来源

> **读取时机**：变更内置 cloudflared、下载校验、内核构建参数、构建目标、Rust 依赖或随包的许可证声明之前
> **适用路径**：`packaging/runtime/**`、`packaging/licenses/**`、`packaging/macos/build-core.sh`、`core/Cargo.toml`、`core/Cargo.lock`、`hosts/Cargo.toml`、`hosts/Cargo.lock`、`transports/uu/Cargo.lock`、`core/resources/rules/database.json`、`tests/packaging/runtime.py`、`tests/packaging/licenses.py`、`bin/build-macos`、`bin/build-linux`

应用和 Linux 软件包自带运行所需的程序，最终用户不必安装构建工具。只有 cloudflared 取自外部发行，由 [lock.json](../packaging/runtime/lock.json) 锁定，其余都从仓库源码构建。

| 程序 | 来源 |
|---|---|
| 内核。应用内为 `wataru-core`，Linux 包内为 `bin/wataru` 和指向它的 `bin/wataru-server` | [hosts/Cargo.toml](../hosts/Cargo.toml) 工作区的 `wataru-app`，链接 [core](../core/Cargo.toml) 的各个库 |
| `uu-client`、`uu-host` | [UU 工作区](../transports/uu/README.md) |
| `wataru-tun` | [TUN 组件](../networking/packet/linux/tun.c) |
| `cloudflared` | Linux 使用官方二进制，macOS 从同版官方源码构建 |
| `LocalTunService`、`LocalTunOwner` | [SwiftPM](../apps/macos/Package.swift)，前者是特权网络服务，后者以普通用户查询连接归属 |

随包内核和 UU 组件的发行版本必须与仓库根目录的 [VERSION](../VERSION) 一致。升级时同步更新[内核](../core/Cargo.toml)、[宿主](../hosts/Cargo.toml)和 [UU](../transports/uu/Cargo.toml) 三个工作区的版本及锁文件。运行时内核仍按 [`control` 机器接口版本](../transports/uu/docs/configuration.md)判断主控是否兼容。

## 内核

- 使用 Rust 1.100.1，按 `hosts/Cargo.lock` 离线编译。`core/Cargo.lock` 只用于单独构建和测试内核，两份锁文件里进入成品的依赖须一致，由 [bin/test-core](../bin/test-core) 核对。[Mac 打包脚本](../bin/build-macos)会先按锁文件取得依赖，[Linux 打包脚本](../bin/build-linux)要求事先预取，见[构建说明](../CONTRIBUTING.md#gnu-linux-构建)。
- 公共根证书来自锁文件中的 `webpki-roots`，[内置规则快照](../core/resources/rules/database.json)也在编译时嵌入。更新其中任何一项都要重新构建，不会随系统信任库变化。
- Linux 成品在 Debian Bookworm 的[构建镜像](../.github/scripts/ci.Dockerfile)中产出，动态依赖只有 glibc 和 `libgcc_s`，要求 glibc 2.34 及以上。改用更新的镜像可能抬高这个下限，须用 `readelf -V` 核对包内全部程序，并同步[安装手册](linux.md)。
- macOS 版内核由 [build-core.sh](../packaging/macos/build-core.sh) 构建，最低系统版本为 14.0。签名标识为 `<应用标识>.wataru-core`，[系统扩展](../apps/macos/Extensions/FlowTransfer.swift)按它排除 Wataru 自己的流量，改名须两边同步。[验包脚本](../packaging/macos/verify.py)拒绝任何放宽强化运行时的内置程序。
- 本地 TUN 协议栈与选路、规则订阅和推荐方案都是内核的角色，以普通用户运行，不要给它们授予网络管理权限。
- 带 `fixture-site` 特性的内核在链路检查中信任公开的测试 CA，只供测试使用，验包脚本会拒绝它进入应用。

## cloudflared 的在线准备与离线复用

两个打包脚本共用 [fetch.py](../packaging/runtime/fetch.py)。构建机需要 Python 3.9+，联网准备还需要 [curl 7.71+](https://curl.se/docs/manpage.html#--retry-all-errors) 和系统 CA；编译 Darwin 目标还需要 tar。输出是新目录或空目录中的一个可执行文件 `cloudflared`，不携带编译器或用户配置。

从仓库根执行。用 `python3 -IB packaging/runtime/fetch.py --native-arch` 确认本机架构。arm64 构建机可预取 `darwin arm64` 或 `linux arm64`，Linux x86_64 构建机可预取 `linux amd64`。脚本在读取缓存前检查目标平台和架构。下例用于一次性 arm64 构建环境，缓存与输出目录分开。

```bash
export WATARU_RUNTIME_CACHE=/tmp/wataru-runtime
python3 -IB packaging/runtime/fetch.py linux arm64 /tmp/preflight
```

后续组装可只读挂载同一缓存，在无外部网络的容器中执行：

```bash
export WATARU_RUNTIME_CACHE=/tmp/wataru-runtime
export WATARU_RUNTIME_OFFLINE=1
python3 -IB tests/packaging/runtime.py linux arm64
python3 -IB packaging/runtime/fetch.py linux arm64 /tmp/helpers
```

每次使用都校验 SHA256；校验失败不会覆盖缓存、执行文件或换用 PATH 中的其他程序。离线时只需要缓存中版本子目录下对应的 `cloudflared-平台-架构` 二进制，缺失即报错。不指定缓存时只在本次构建的临时目录中准备组件。

## 锁定与核验

- Linux 的 cloudflared 直接使用 [Cloudflare 发布的二进制和校验值](https://github.com/cloudflare/cloudflared/releases/tag/2026.12.2)，不执行系统安装或自更新。
- 本版官方 Darwin 预编译文件要求 macOS 15.0，不符合应用的 14.0 最低版本。使用[同一发布提交](https://github.com/cloudflare/cloudflared/tree/73fc76dfd2d2af8e9714d0b31fbb81b95e4f40df)的未修改源码和其 `go.mod` 指定的 [Go 1.27.5](https://go.dev/dl/) 构建；Go 1.27 [支持 macOS 13 及以上](https://go.dev/doc/go1.27#darwin)。不修改 Mach-O 的系统版本字段。打包时的签名独立于本步骤。
- Darwin 缓存未命中时校验下载的源码和 Go 归档，通过 `GOPROXY`（默认 `https://proxy.golang.org`，也可使用完整的 `file://` 模块镜像）获取上游 `go.sum` 固定的依赖，在临时目录用纯 Go 内部链接。关闭自动切换工具链和工作区继承。版本及包管理标记采用上游 [Makefile](https://github.com/cloudflare/cloudflared/blob/73fc76dfd2d2af8e9714d0b31fbb81b95e4f40df/Makefile) 的参数；产物的签名前 SHA256 也必须与清单一致。缓存命中后不再调用 Go。

升级时同步核对 cloudflared 的 CLI 参数、日志文本、Go 工具链版本、最低系统版本和[许可证声明](#第三方许可证声明)。cloudflared 没有机器接口：[Mac 守卫](../hosts/transports/src/cloudflare/guard.rs)按输出文本识别登录提示和连接失败，[Linux 连接器管理](../packaging/linux/manager/src/cloudflared.rs)按日志文本和 `/ready` 应答判断就绪，文本变化后这些状态就无法识别。分别核对上游文件摘要、在 arm64 上复现 Darwin 构建并更新签名前摘要，不能把校验失败时打印的值直接当作可信更新。验证脚本必须在对应系统和 CPU 上运行；它会检查缓存缺失、篡改、输出目录冲突、ELF 或 Mach-O 架构及 macOS 最低版本，并实际运行 `cloudflared --version`。此检查不能替代真实线路验收。

## 第三方许可证声明

两个平台的包都带有 `THIRD-PARTY-LICENSES.txt`，Linux 在软件包根目录，应用在 `Contents/Resources`。它列出每个程序实际链接的组件、许可证和原文，由 [notices.py](../packaging/licenses/notices.py) 在打包时生成，验包时用同一脚本核对。

Rust 依赖按锁文件、目标平台和启用的特性解析，不含过程宏和只用于构建、测试的依赖。原文取自 Cargo 已经下载的源码包，既有单独的许可证文件，也有只写在源码注释里的许可和版权声明。离线构建本来就需要这些输入，所以生成时不联网，也不增加构建工具，依赖升级后声明随下一次构建更新。没有采用 cargo-about：它需要另外安装，[离线时不使用人工补充的说明](https://embarkstudios.github.io/cargo-about/cli/generate/index.html)，也不覆盖标准库、cloudflared 和规则数据。

构建现场没有的原文登记在 [packaging/licenses](../packaging/licenses/)：

| 文件 | 内容 | 更新 |
|---|---|---|
| [rust.txt](../packaging/licenses/rust.txt) | Rust 标准库和随它链接的 crate | 升级工具链后运行 `python3 -IB packaging/licenses/update.py rust`，需要 `rust-src` 组件 |
| [cloudflared.txt](../packaging/licenses/cloudflared.txt) | cloudflared、Go 标准库和各平台链接的模块 | 升级 cloudflared 后运行 `python3 -IB packaging/licenses/update.py cloudflared`，脚本用本机架构的 Go 工具链列出所有目标的依赖。升级 Go 时从[官方清单](https://go.dev/dl/)同步更新 macOS arm64、Linux arm64 和 amd64 的归档摘要 |
| [reviewed.txt](../packaging/licenses/reviewed.txt) | 人工核对过的组件，以及发布包没有带上的原文，开头写明了各项原因 | 对应组件换版本后重新核对 |
| [rules.txt](../packaging/licenses/rules.txt) | 编入内核的规则数据及其上游 | 更换数据源或转换方法时人工核对 |

以下情况构建失败：

- 组件没有许可证信息，或者没有附原文，只写链接也算没有。
- 只能选用 [originals.py](../packaging/licenses/originals.py) 尚未登记的许可证，或者原文提到 GPL、MPL、Commons Clause 等需要留意的条款而没有人工核对。
- 登记的版本与锁文件、工具链或 cloudflared 自带的模块清单不符。

验包时按当前版本、本机架构和规则来源重建声明头部，核对依赖、登记内容和正文的摘要。声明缺失、与这些输入不符、被改动或没有列出从程序里读得出的成分，都会失败。Go 程序自带完整的模块清单，Rust 程序只读得出一部分 crate，其余依靠生成时的解析。

出现新的许可证或限制条款时先核对原文，由用户决定能否接受，再登记到 `originals.py` 或 `reviewed.txt`。脚本认不出没有写明来源的代码和数据，新增或升级含 C、汇编代码、数据表的组件，以及自称改写自其他项目的组件时，要人工核对。Swift 代码目前没有第三方依赖，引入时须先扩展脚本。

glibc、`libgcc_s` 和 macOS 系统库由目标系统提供，不随包分发，不在声明中。
