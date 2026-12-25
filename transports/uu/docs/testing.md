# 离线验证和真实联调

## 依赖、构建和单元测试

在一次性 Linux 容器的源码副本中执行。安装有 OrbStack 时使用 `docker --context orbstack`。准备 Rust 1.100.1（含 rustfmt 和 Clippy）、系统 C 工具链、Python 3.10+、OpenSSL 和 `readelf`。只将容器内的临时卷用于依赖和构建产物；隔离 `HOME`、`XDG_STATE_HOME`、`TUNNEL_ENV` 和 `TUNNEL_STATE_DIR`，不要挂载用户状态目录。

从 TwinFerry 仓库根执行。准备依赖之后在无外网容器（`--network none`）内检查：

```sh
target=$(rustc -vV | sed -n 's/^host: //p')
cargo fetch --locked --manifest-path transports/uu/Cargo.toml --target "$target"
# 以下在离线容器内执行
bin/test-uu
```

[bin/test-uu](../../../bin/test-uu) 默认输出到 `transports/uu/target/`，可用绝对路径 `CARGO_TARGET_DIR` 指定临时卷。它清除应用描述和签名参数覆盖，使用默认的合成应用，检查格式、Clippy（警告视为错误）、整个工作区和全部目标的测试、两端及样例编译、依赖树和实际 ELF。只在本机原生架构构建、运行；其他架构交由相应的原生 CI 运行器，不使用翻译层。

## 选择验证层

- 只改身份、房间、RTC 或映射流，先在本工作区验证对应 crate。涉及独立主控、主机或设备卡片时，按[单元互通](transport-e2e.md)核对独立 Chromium 和两版主机；慢读与时延对照见[上传压力](legacy-upload-e2e.md)。
- 变更主机基线、内核协议、运行监管或多线路时，从仓库根执行[四进程与双线路检查](../../../docs/uu-e2e.md#一次跑完-uu-与内核互通)。需要主线完整历史，以及内核和旧版主机的锁文件依赖；外部构建目录不能以相同的主机文件冒充新旧两个版本。
- 合成服务、面向真实服务的构件和用户授权互不替代。离线验证只能用回环版和每次独立创建的测试身份；真实联调的分工和条件见[现场检查](transport-e2e.md#真实-uu)。

### 单项检查的目录

[独立端到端验收](transport-e2e.md)中的单项命令从 `transports/uu/` 目录执行。编译使用默认回环描述、离线锁文件和临时构建目录：

```sh
cd transports/uu
unset UU_SIGN_KEY UU_TRANSPORT_APPLICATION
export CARGO_NET_OFFLINE=true
```

仅在明确授权后可做 Mac 原生检查。macOS 没有网络命名空间，隔离依靠源码默认的合成应用，它只连接回环地址。需要链接 OpenSSL 1.1.1 及以上的 Python 3.10+，系统自带的 `openssl` 即可生成测试证书。使用独立的 `HOME` 和临时目录。`frozen` 和 Linux TUN 只能在容器中运行。

[RTC 检查](../crates/uu-rtc/tests/viewer.rs)和[映射检查](../crates/uu-mapping/tests/viewer.rs)分别覆盖证书指纹、消息边界、背压和会话更换。合成服务不能证明与真实 UU 服务或官方客户端的互通。
