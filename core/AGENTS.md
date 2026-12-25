# 内核操作

- 定向 Node 测试从隔离副本的 `core/` 执行。复制源码要带上仓库根的 `networking/`、`rules/` 和用例所需的 `tests/`；只复制本目录不能验证分流或扩展链路。见[内核回归表](CONTRIBUTING.md#按改动选择检查)。
- `bin/tunnel up` 会启动同机出口和入口，不要把它当作 Linux 包的出口管理命令。维护某个角色时按[运行手册](docs/operations.md#快捷脚本)单独指定角色和状态目录。
