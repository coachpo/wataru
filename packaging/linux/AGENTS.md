# GNU 出口包操作

- 从仓库根执行 `bin/build-linux`；身份工具使用 `packaging/linux/identity/Cargo.toml` 和独立锁文件，UU 与内核的 Cargo 工作区检查都不包含它。管理命令 `packaging/linux/manager` 属于内核工作区，由 `bin/test-core` 检查。
- 成品检查只运行解包后的 `bin/twinferry` 和 `bin/twinferry-server`，不能用构建目录里的 `twinferry-core` 代替。后者是指向前者的符号链接，程序按启动名称选择角色，复制或改名会改变它的行为。按[成品验收](../../docs/linux-e2e.md)分开验证普通用户和具备专用设备权限的路径。
- [安装手册](../../docs/linux.md)和 [IP 手册](../../docs/linux-tun.md)在包内是同级文件，前者改名为 `README.md`。修改时须保留脱离仓库可读的系统要求、安装、升级、回程和恢复说明。
