# macOS 原生操作

- 普通本地构建与已安装的普通版共用当前用户的数据目录，打开时可能加载真实配置、自动启动入口或恢复接管。不得在日常用户环境直接打开普通构件做隔离预览。[Loopback](CONTRIBUTING.md#开发与回环构建) 使用独立的应用数据目录，但不隔离其他网络通路或本地 TUN 系统服务。
- 在获准的 Mac 上从仓库根用 `bin/test-macos`；不要直接用未注入运行夹具的 `swift test` 代替，否则需要真实内核的用例会被跳过。先按锁文件取得内核依赖。见[验证边界](CONTRIBUTING.md#验证边界)。
- 验证应用与本地 TUN 实栈交接时，先在本轮隔离副本中构建普通包，再运行 `bin/test-macos --with-local-tun --filter LocalTunRuntimeTests`。不带 `--with-local-tun` 时使用刚从源码构建的内核。
- 涉及本机通道时，包级检查必须包含 SwiftPM 之外的独立 Swift 进程；两个包的检查参数不同。不要把本地签名产物当作系统扩展部署输入。
