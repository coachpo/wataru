# GNU 出口包操作

- 从仓库根执行 `bin/build-linux`；身份工具使用 `packaging/linux/identity/Cargo.toml` 和独立锁文件，UU 的 Cargo 工作区检查不包含它。
- 使用解包后的管理命令或 `lib/native-node` 启动内置 Node，不能以系统 Node 或直接运行裸 ELF 代替成品检查。按[成品验收](../../docs/linux-e2e.md)分开验证普通用户和具备专用设备权限的路径。
- [安装手册](../../docs/linux.md)和 [IP 手册](../../docs/linux-tun.md)在包内是同级文件。修改时须保留脱离仓库可读的安装、回程和恢复说明。
