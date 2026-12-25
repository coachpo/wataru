# UU 工作区操作

- 组件回归从仓库根运行 `bin/test-uu`，准备本工作区的锁文件依赖；独立主机、当前主控和原版主机不能共用同名输出。单项脚本另从 `transports/uu/` 运行，按[测试准备](docs/testing.md)选择目录。
- 回环检查不要继承 `UU_SIGN_KEY` 或 `UU_TRANSPORT_APPLICATION`。打包脚本选择的正式应用不能用于合成账号登录；合成固定源的检查见[单元验收](docs/transport-e2e.md#不带任何配置的固定源包)。
