# 内核操作

- 定向 Node 测试从隔离副本的 `core/` 执行。复制源码要带上仓库根的 `networking/`、`rules/` 和用例所需的 `tests/`；只复制本目录不能验证分流或扩展链路。见[内核回归表](CONTRIBUTING.md#按改动选择检查)。
- `core/bin/tunnel` 在分派子命令前就用 Bash 加载环境文件，`--help`、`status` 和调用该脚本的 npm 命令也不例外。只查用法时直接阅读[快捷脚本说明](docs/operations.md#快捷脚本)；隔离验证时须同时指定独立的 `TUNNEL_STATE_DIR` 和 `TUNNEL_ENV`，只改其中一个仍可能加载真实配置。
- 在 `core/` 下运行 `bin/tunnel up` 会启动同机出口和入口，不要把它当作 Linux 包的出口管理命令。维护某个角色时单独指定角色和状态目录。
