# Wataru 代理内核

本目录是一组 Rust 库，在你自己的程序里运行本地代理入口或远端出口。入口在一个端口上接受 SOCKS5、HTTP 和 CONNECT，运行中可以更换出口，监听地址和已有连接不变；出口验证客户端凭据后替它访问目标，默认提供 TCP 转发和能力探测，[单目标 UDP 与 IP 隧道](../docs/packet.md)分别启用。

它只引用目录内的源码和资源，可以单独复制、构建和测试。命令行程序、后台监管和 UU、Cloudflare 组件在[宿主](../hosts/README.md)一侧。日常使用请安装 [Wataru.app](../apps/macos/docs/operations.md) 和 [Linux 出口包](../docs/linux.md)。

## 作为依赖使用

需要 Rust 1.100 或更高版本和 C 编译器。在 `Cargo.toml` 中引用：

```toml
[dependencies]
wataru-sdk = { path = "/path/to/core/crates/sdk" }
```

默认同时启用入口和出口。只需要一端时关闭默认特性，再选 `client` 或 `server`，两者互不带入对方的依赖。

- **本地入口**：没有任何远端出口也能启动，由本机直接访问目标。[最小示例](crates/sdk/examples/entry.rs)用 `cargo run -p wataru-sdk --example entry -- 127.0.0.1:57724` 运行。
- **多个出口**：[外部工程](tests/consumer/src/main.rs)在一个进程里运行两个身份不同的出口和一个入口，演示签发身份、收发、运行中切换、规则判断和释放。
- **业务配置**：[`Configuration`](crates/config/src/lib.rs) 可以从 JSON 读取，不含凭据和本机路径以外的运行状态。引擎不读取其中的身份文件，由调用方加载后放进 `Settings::identities`，缺少会用到的身份时启动失败。

接口约定写在 [`wataru-sdk`](crates/sdk/src/lib.rs) 的模块文档里，`cargo doc -p wataru-sdk --no-deps --open` 可以查看。引擎不登记信号、不派生程序、不改系统设置，停止后监听、连接和任务都已释放。唯一的例外是出口的 IP 隧道：宿主给出虚拟网卡组件的路径后，每个 IP 会话启动一次该组件。

## 构建与测试

在本目录执行，不需要仓库的其他部分：

```bash
cargo build --locked
cargo test --locked
```

[模块与边界](ARCHITECTURE.md) · [贡献与不变量](CONTRIBUTING.md) · [TCP 协议](docs/tcp.md) · [安全边界](../docs/security.md)
