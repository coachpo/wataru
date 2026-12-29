# 内核操作

- 本目录要能脱离仓库单独构建。不引用目录外的源码、夹具和资源，不加入可执行角色，也不依赖 `hosts/`；`bin/test-sdk` 会把它复制到空目录里验证。
- 定向测试在隔离容器中从仓库根执行 `bin/test-core -p <crate>`，见[内核回归表](CONTRIBUTING.md#按改动选择检查)。改动 `wataru-sdk` 的公开接口后另跑 `bin/test-sdk`。
- `core/Cargo.lock` 与 `hosts/Cargo.lock` 对进入成品的依赖必须锁定相同版本，升级依赖时两份一起更新，`bin/test-core` 会核对。
