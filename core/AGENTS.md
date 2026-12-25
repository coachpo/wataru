# 内核操作

- 定向测试在隔离容器中从仓库根执行 `bin/test-core -p <crate>`。源码要整仓提供：工作区成员还在 `networking/`、`packaging/linux/manager/` 和 `tests/lab/`，规则库取自 `rules/`；只复制本目录无法构建。见[内核回归表](CONTRIBUTING.md#按改动选择检查)。
- `bin/tunnel up` 会启动同机出口和入口，不要把它当作 Linux 包的出口管理命令。维护某个角色时按[运行手册](docs/operations.md#快捷脚本)单独指定角色和状态目录。
