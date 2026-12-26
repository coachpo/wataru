# 内核操作

- 定向测试在隔离容器中从仓库根执行 `bin/test-core -p <crate>`。源码要整仓提供：工作区成员还在 `networking/`、`packaging/linux/manager/` 和 `tests/lab/`，规则库取自 `rules/`；只复制本目录无法构建。见[内核回归表](CONTRIBUTING.md#按改动选择检查)。
- `core/bin/tunnel` 在分派子命令前就用 Bash 加载环境文件，`--help` 和 `status` 也不例外。只查用法时直接阅读[快捷脚本说明](docs/operations.md#快捷脚本)；隔离验证时须同时指定独立的 `TUNNEL_STATE_DIR` 和 `TUNNEL_ENV`，只改其中一个仍可能加载真实配置。
- 在 `core/` 下运行 `bin/tunnel up` 会启动同机出口和入口，不要把它当作 Linux 包的出口管理命令。维护某个角色时单独指定角色和状态目录。
