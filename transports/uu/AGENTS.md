# UU 工作区操作

- 从仓库根运行 `bin/test-uu`。单项脚本从 `transports/uu/` 运行，按[测试准备](docs/testing.md)准备锁定依赖和独立输出目录。
- 回环检查不要继承 `WATARU_UU_SIGN_KEY` 或 `WATARU_UU_APPLICATION`。打包脚本选择的正式应用不能用于合成账号登录；合成固定源的检查见[单元验收](docs/transport-e2e.md#不带任何配置的固定源包)。
