# GNU Linux 出口包验收

按[构建说明](../CONTRIBUTING.md#gnu-linux-构建)准备锁定的 Rust 依赖和 cloudflared。在原生构建容器的断网源码副本运行 `bin/build-linux`。用不同的临时容器检查成品；测试依据是解包后实际运行的程序，不使用源码构建的管理器。

## 常规成品

以 arm64 为例。将包和同名 `.sha256` 只读挂载到 `/packages`，使用[Linux CI](../.github/workflows/linux.yml)的 `linux-verify` 环境和隔离变量，指定 `--rm --init --network none --user 65534:65534`。从解包、安装到卸载均以普通用户执行，脚本拒绝 root。

```bash
file="wataru-v$(cat VERSION)-linux-arm64.tar.gz"
(cd /packages && sha256sum --strict --check "$file.sha256")
python3 -IB tests/packaging/linux.py "/packages/$file"
```

[成品脚本](../tests/packaging/linux.py)检查归档布局、权限、ELF 架构、内置版本、cloudflared 摘要、[第三方许可证声明](runtime.md#第三方许可证声明)、命令链接与用户服务文件。首次创建、轮换和恢复身份后，核对证书名、指纹和客户端参数；信任错误不能提交配置。用独立 TLS 对端比对 TCP 半关闭后的响应及跨帧 UDP 报文。停止、崩溃重启和卸载都不能接管其他进程或删除身份。amd64 还用同一份压缩包在 `linux-debian13` 容器复跑常规验包，两个环境都不能带 Rust 工具链。

## IP 出口

另用专用容器，以 root 执行测试脚本来设置 helper 的文件能力，管理命令仍以普通用户执行。初始仅有回环接口，添加 `NET_ADMIN`、`/dev/net/tun` 和双栈转发，准确参数见 [Linux CI](../.github/workflows/linux.yml)。

```bash
python3 -IB tests/packaging/linux-ip.py "/packages/wataru-v$(cat VERSION)-linux-arm64.tar.gz"
```

[IP 脚本](../tests/packaging/linux-ip.py)先验证缺少权限时的失败，再只给包内 helper 授予文件能力。核对普通用户监管、按需建卡、MTU 协商、双栈回包及设备释放。转发和 NAT 见[内核数据面](linux-tun-e2e.md)；systemd 登录、重启恢复或真实线路须在[获准环境](live-e2e.md)另验。
