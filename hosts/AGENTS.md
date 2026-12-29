# 宿主操作

- 定向测试在隔离容器中从仓库根执行 `bin/test-core -p <crate>`，它按包名选择内核或宿主的工作区。源码要整仓提供：成员还在 `networking/`、`packaging/linux/manager/` 和 `tests/lab/`。见[宿主回归表](CONTRIBUTING.md#按改动选择检查)。
- `hosts/bin/tunnel` 在分派子命令前就用 Bash 加载环境文件，`--help` 和 `status` 也不例外。只查用法时直接阅读[快捷脚本说明](docs/operations.md#快捷脚本)；隔离验证时须同时指定独立的 `TUNNEL_STATE_DIR` 和 `TUNNEL_ENV`，只改其中一个仍可能加载真实配置。
- 在 `hosts/` 下运行 `bin/tunnel up` 会启动同机出口和入口，不要把它当作 Linux 包的出口管理命令。维护某个角色时单独指定角色和状态目录。
- 实例标识 `<仓库>/core/client.js`、`<仓库>/core/server.js` 只是字符串，对应的文件不存在。改动它们会使新版无法查询和停止仍在运行的旧实例。
