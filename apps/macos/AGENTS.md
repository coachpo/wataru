# macOS 原生操作

- 在获准的 Mac 上从仓库根用 `bin/test-macos`；不要直接用未注入运行夹具的 `swift test` 代替。先让 PATH 中的原生 Node 与锁定版本一致。见[验证边界](CONTRIBUTING.md#验证边界)。
- 涉及本机通道时，包级检查必须包含 SwiftPM 之外的独立 Swift 进程；两个包的检查参数不同。不要把本地签名产物当作系统扩展部署输入。
