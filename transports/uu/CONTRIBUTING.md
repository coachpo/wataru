# UU 工作区构建与贡献

[全仓贡献规则](../../CONTRIBUTING.md)适用于本单元。这里的区别是主控和主机能分别打包，测试描述与正式描述不能互换。按[依赖与验证](docs/testing.md)准备锁定的离线依赖和独立输出目录。

## 从 TwinFerry 仓库根构建独立组件

使用 Rust 1.100.1、系统 C 编译器和链接器。Linux 打包还需要 Bash、Python 3、`readelf`、`tar` 和 `gzip`。源码默认绑定[仅回环的测试应用](crates/uu-identity/src/loopback.json)，**不能连接 UU 服务**。测试、正式构建使用独立输出目录。

```sh
# 在当前 GNU Linux 原生架构构建独立压缩包
target=$(rustc -vV | sed -n 's/^host: //p')
cargo fetch --locked --manifest-path transports/uu/Cargo.toml --target "$target"
bash transports/uu/scripts/package.sh "$target"
```

[打包脚本](scripts/package.sh) 使用固定的正式应用描述，检查架构、依赖、内置应用描述和设备卡片。压缩包位于 `transports/uu/dist/`，不提交到 Git。这是独立 UU 主机包，不是 TwinFerry 统一出口包。

```sh
# 在 Mac 上构建本机架构的 uu-client
target=$(rustc -vV | sed -n 's/^host: //p')
cargo fetch --locked --manifest-path transports/uu/Cargo.toml --target "$target"
bash transports/uu/scripts/package-macos.sh transports/uu/dist/uu-client
```

[Mac 构建脚本](scripts/package-macos.sh) 需要 Command Line Tools 和 Python 3。脚本检查最低版本为 macOS 14、只链接系统库、应用描述正确、没有构建者主目录，并使用本机临时签名。`--loopback` 生成只能连接本机合成服务的测试版本，`uu-client version --json` 的 `application` 字段区分两者。Apple 芯片本机只构建和验证原生 arm64，Intel 构件由相应的原生 CI 运行器负责，不使用翻译层。

[组件检查](../../bin/test-uu) 使用独立 Rust 工作区。[离线互通检查](../../bin/test-integration) 将当前 `uu-client` 分别与当前源码和 v0.1.0 原提交独立构建的 `uu-host` 联调。源码默认回环应用与正式包不可混用。

## 传输与素材约束

- 保持数据通道工作区的职责，不能以完整媒体引擎取代网络组件。[依赖检查](tests/network-only.sh)同时覆盖实际 ELF 和 Cargo 依赖树。
- [主机设备卡片](crates/uu-identity/README.md#主机设备卡片)的源文件是 SVG。按该页导出并核对 PNG；图片随构件嵌入，不能只改一个文件。[回环对端](tests/direct.py)校验实际提交的图片。
- 变更 [SYN / SYN_ACK 和流回收](docs/transport-contract.md)时，必须区分旧主机、当前双端和独立官方主控。不能用同一工作树构建两份主机验证历史兼容，也不能以增大测试缓冲代替目标停读时的逐流背压。
- [真实 UU 联调](docs/transport-e2e.md#真实-uu)和回环凭据分开。只向明确授权的测试端点提交操作；不要在诊断输出中保存二维码、票据、完整信令、SDP 或 ICE 凭据。
