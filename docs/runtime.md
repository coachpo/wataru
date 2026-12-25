# 内置运行时

> **读取时机**：变更内置运行时、下载校验或构建目标之前
> **适用路径**：`packaging/runtime/**`、`tests/packaging/runtime.py`、`bin/build-macos`、`bin/build-linux`

[Mac](../bin/build-macos) 与 [Linux](../bin/build-linux) 打包脚本共用 [fetch.py](../packaging/runtime/fetch.py) 和 [lock.json](../packaging/runtime/lock.json)。构建机需要 Python 3.9+，联网准备还需要 [curl 7.71+](https://curl.se/docs/manpage.html#--retry-all-errors) 和系统 CA；编译 Darwin 目标还需要 tar。最终用户不必安装这些构建工具。预取输出是新目录或空目录中的两个独立可执行文件 `node` 与 `cloudflared`，不会携带 npm、编译器或用户配置。

运行时预取不包含本地 TUN 栈和规则解析器。这两个程序分别从[栈锁文件](../networking/local-tun/stack/Cargo.lock)和[导入器锁文件](../networking/rule-import/Cargo.lock)构建。特权服务与普通身份查询工具由 [SwiftPM](../apps/macos/Package.swift) 生成，按[Mac 组装要求](../apps/macos/CONTRIBUTING.md)分别签名。不要给栈、解析器或身份工具授予网络管理权限。

## 在线准备与离线复用

从仓库根执行。下例用于一次性 ARM64 构建环境，缓存与输出目录分开。`python3 -IB packaging/runtime/fetch.py --native-arch` 输出 `arm64` 或 `x86_64`。获取脚本在读取缓存之前检查目标 CPU，拒绝跨架构获取以及 [macOS 转译进程](https://developer.apple.com/documentation/apple-silicon/about-the-rosetta-translation-environment)。在 ARM64 上可预取 `linux arm64` 或 `darwin arm64` 供同架构目标使用；Intel 目标 `linux amd64` 和 `darwin x64` 分别由原生 Intel CI 构建、验收。

```bash
export TWINFERRY_RUNTIME_CACHE=/tmp/twinferry-runtime
python3 -IB packaging/runtime/fetch.py linux arm64 /tmp/preflight
```

后续组装可只读挂载同一缓存，在无外部网络的容器中执行：

```bash
export TWINFERRY_RUNTIME_CACHE=/tmp/twinferry-runtime
export TWINFERRY_RUNTIME_OFFLINE=1
python3 -IB tests/packaging/runtime.py linux arm64
python3 -IB packaging/runtime/fetch.py linux arm64 /tmp/helpers
```

每次使用都校验 SHA256；校验失败不会覆盖缓存、执行文件或换用 PATH 中的其他程序。离线时只需要缓存中版本子目录下的 Node.js 归档及对应的 `cloudflared-平台-架构` 二进制，缺失即报错。不指定缓存时只在本次构建的临时目录中准备组件。Rust 依赖单独按项目构建指引准备。

## 锁定与核验

- Node.js 使用 [v26.15.1 LTS 官方发行归档和 SHA256 清单](https://nodejs.org/en/blog/release/v26.15.1)，Linux 使用 GNU 构建。只提取本机架构的 `bin/node`。
- Linux 的 cloudflared 直接使用 [Cloudflare 发布的二进制和校验值](https://github.com/cloudflare/cloudflared/releases/tag/2026.12.2)，不执行系统安装或自更新。
- 本版官方 Darwin 预编译文件要求 macOS 15.0，不符合应用的 14.0 最低版本。使用[同一发布提交](https://github.com/cloudflare/cloudflared/tree/73fc76dfd2d2af8e9714d0b31fbb81b95e4f40df)的未修改源码和其 `go.mod` 指定的 [Go 1.27.5](https://go.dev/dl/) 构建；Go 1.27 [支持 macOS 13 及以上](https://go.dev/doc/go1.27#darwin)。不修改 Mach-O 的系统版本字段。打包时的签名独立于本步骤。
- Darwin 缓存未命中时校验下载的源码和 Go 归档，通过 `GOPROXY`（默认 `https://proxy.golang.org`，也可使用完整的 `file://` 模块镜像）获取上游 `go.sum` 固定的依赖，在临时目录用纯 Go 内部链接。关闭自动切换工具链和工作区继承。版本及包管理标记采用上游 [Makefile](https://github.com/cloudflare/cloudflared/blob/73fc76dfd2d2af8e9714d0b31fbb81b95e4f40df/Makefile) 的参数；产物的签名前 SHA256 也必须与清单一致。缓存命中后不再调用 Go。

升级时同步核对 Node.js 运行时范围、cloudflared CLI 参数、Go 工具链版本和最低系统版本。分别核对上游文件摘要、在对应架构复现 Darwin 构建并更新签名前摘要，不能把校验失败时打印的值直接当作可信更新。验证脚本必须在对应系统和 CPU 上运行；它会检查缓存缺失、篡改、输出目录冲突、ELF 或 Mach-O 架构及 macOS 最低版本，并实际运行两个组件的 `--version`。此检查不能替代真实线路验收。
