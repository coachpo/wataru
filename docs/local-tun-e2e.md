# 本地 TUN、订阅与连接中心验收

本地 TUN 将选中的 TCP 流交给已有入口；[远端 IP 隧道](linux-tun-e2e.md)的检查不能替代本页用例。

## 如何复验

按[贡献指南](../CONTRIBUTING.md#本地-tun-与订阅)准备原生 Linux 临时容器和两份锁文件依赖。测试使用 `--network none`、[隔离环境](../.github/scripts/isolated.env)及可执行临时目录。以下命令在容器内的仓库副本运行：

```bash
node --test "tests/local-tun/*.test.js"
for crate in networking/local-tun/stack networking/rule-import; do
  cargo fmt --manifest-path "$crate/Cargo.toml" --all -- --check
  cargo test --manifest-path "$crate/Cargo.toml" --locked --offline
  cargo clippy --manifest-path "$crate/Cargo.toml" --locked --offline --all-targets -- -D warnings
done
cargo build --manifest-path networking/local-tun/stack/Cargo.toml --locked --offline
stack="$CARGO_TARGET_DIR/debug/local-tun-stack"
python3 -IB networking/local-tun/stack/tests/utun.py "$stack" "$(command -v node)"
python3 -IB networking/local-tun/stack/tests/streams.py "$stack" "$(command -v node)"
```

[直连对照](../tests/local-tun/isolated-direct.py)会增加测试地址，须另用仅有回环接口的容器，加 `--network none --cap-add NET_ADMIN -e WATARU_ISOLATED_TUN=1`。带入已构建的协议栈，设置 `stack` 为其绝对路径，执行 `python3 -IB tests/local-tun/isolated-direct.py "$stack" "$(command -v node)"`。

## 交接和异常判据

- 对同一目标依次选择代理 A、代理 B、绑定接口直连、拒绝及已撤销的入口。只有被选路径可收到正文，不能重放。检查热更新、故障切换、端口重绑、半关闭和取消。
- 用合成订阅和解析器检查策略映射与 DNS 分域。更新失败保留有效快照；未经确认的新地址或未绑定策略不能生效。
- 在获准的 Mac 上用隔离构建的普通包执行 `bin/test-macos --with-local-tun --filter LocalTunRuntimeTests`，核对真实协议栈与模拟网卡的交接。另按[成品流程](macos-e2e.md)核对双栈来源归属、签名验证和匿名 XPC。PID、启动时间或租约不匹配时不得交付目标与正文。

这些检查不安装特权服务。系统授权、跨权限进程、真实路由与 DNS 恢复仅在[另行授权的独立 Mac](live-e2e.md#本地-tun-系统服务)验收。
