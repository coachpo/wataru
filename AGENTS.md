# 项目代理指引

本文件适用于整个仓库。项目文档使用中文；文档入口见 [文档索引](docs/README.md)，开发流程与设计原则由 [CONTRIBUTING.md](CONTRIBUTING.md) 维护。

## 修改位置

| 需求 | 首先检查 |
| --- | --- |
| 本地 SOCKS5 协商、协议分流、代理入口 | `client.js` |
| 普通 HTTP 逐请求路由、CONNECT、HTTP 头部解析 | `http-proxy.js` |
| 客户端隧道建链、共同期限与本地关闭取消 | `client-tunnel.js` |
| 隧道接入、目标连接、服务端 DNS 接入 | `server.js` |
| 握手、密钥派生、记录层、目标编解码、隧道流 | `tunnel.js` |
| socket 工具、DNS 缓存、配置解析、监听生命周期 | `util.js` |
| 子进程监管、重启退避、PID 与信号退出 | `daemon.js` |
| 配置文件载入、一键启停、状态与日志入口 | `bin/tunnel`、`tunnel.env.example` |
| 协议不变量 / 真实进程代理行为 | `test/tunnel.test.js` / `test/e2e.test.js` |
| 建链取消 / HTTP 路由与边界回归 | `test/client-tunnel.test.js` / `test/http-proxy.test.js` |
| HTTP 错误边界、pipeline 顺序与提前响应 | `test/http-failure.test.js` |
| 服务端目标拨号取消与迟到建连 | `test/server-cancel.test.js`、`test/fixtures/server-dial-gate.js` |

关系与协议见 [架构](docs/architecture.md)，启停和配置见 [运维](docs/operations.md)，凭据与信任边界见 [安全说明](docs/security.md)。

## 必须保留的实现约束

- 运行时代码为 CommonJS，仅使用 Node.js 内置模块。不要为文档维护安装依赖或引入锁文件、工具链。
- `server.js` 只接受加密隧道；本地 SOCKS5 和 HTTP 代理由 `client.js` 同端口提供。SOCKS5 / CONNECT 每连接一条隧道；普通 HTTP 每请求一条隧道，同一代理连接可跨目标复用。不要把代理连接复用误作固定首个目标，也不要无意引入隧道多路复用或服务端明文代理。
- 当前线协议版本为 `0x03`；握手和记录层由两端共享的 `tunnel.js` 实现。不兼容变更须明确版本与两端升级要求，不能只修改一端。
- 服务端必须在成功解密、解析首个目标请求头之后才连接上游。地址头和状态字节的精确读取不能吞掉或重排后续业务数据；`readExactly()` 与流式读取互斥。
- 保留双向半关闭：写侧先发送认证结束记录再 TCP FIN，读侧仍可接收数据。只有认证结束且底层干净 EOF 才可正常结束；缺少结束记录、残余密文或结束后字节必须报错。
- 保留加解密流的背压传播和分帧续写；底层 `write()` 返回 `false` 不能导致剩余数据丢失。
- 取消或销毁背压中的写入时，移除 drain 续写监听，并恰好一次以错误完成当前写回调；排队写入、`end()` 和 `finished()` 也必须收尾。
- socket 与隧道流从创建起就有常驻 `error` 监听，包括握手完成到 `relay()` 接管的窗口。不要用同步 `try/catch` 替代异步错误监听。
- `openTunnel()` 和 SOCKS5 / HTTP 实际接管点都须排除失败或已销毁隧道；不要把合法半关闭或待读明文当成失败。HTTP 中途错误须传播为连接失败，不能用普通 FIN 掩盖关闭分帧截断，也不能向未完成响应的原始 socket 另写错误状态行。
- HTTP 安全方法组可并行，非安全方法必须隔开前后请求的处理顺序；提前响应后排空当前请求体或关闭连接，再允许复用。排队中的请求随本地关闭取消。
- 现有连接上限、握手空闲超时、拨号超时等是已实现行为；默认开发原则不构成删除或收紧它们的授权。

## 工作与验证

- 所有下列命令都在仓库根目录运行。按改动范围选择检查：协议用 `node --test test/tunnel.test.js`，客户端建链用 `node --test test/client-tunnel.test.js`，服务端取消用 `node --test test/server-cancel.test.js`，HTTP 路由用 `node --test test/http-proxy.test.js`，HTTP 故障 / 调度用 `node --test test/http-failure.test.js`，角色集成用 `node --test test/e2e.test.js`，跨模块改动用 `npm test`。完整命令和覆盖边界见 [贡献指南](CONTRIBUTING.md)。
- Bash 修改用 `bash -n bin/tunnel`；JavaScript 语法可用 `node --check <文件>`。这些检查不替代行为测试。
- `bin/tunnel up/down/restart` 会操作后台进程和状态目录；验证时使用任务专属配置与状态目录，不触碰用户正在运行的实例。
- `tunnel.env`、口令文件和用户状态目录含本地配置或真实凭据，不作为常规审阅材料读取，不覆写、不提交；使用 `tunnel.env.example` 和临时测试口令。
- 不确定的平台能力、资源档位和配额先取较宽松的工作假设并记录；默认请求合法，不添加未要求的滥用控制、保守限流或对抗性加固。默认走最佳情况，最坏情况作为具名决策；重审条件见 [设计与开发原则](CONTRIBUTING.md#设计与开发原则)。
- 按职责保持文件内聚、可导航、可审阅；需要时在任务范围内拆分，不套用统一行数上限，也不为缩短文件制造碎片。

## 文档维护

- 共享事实只保留一个权威归属，通过 [文档索引](docs/README.md) 导航；区分已实现行为、工作假设和待修复问题。
- 命令、默认值和支持范围以实际源码与 `package.json` 核对；不要把清单中的 Node.js 版本范围写成已经逐版本验证。
- 根指引已覆盖当前目录差异；只有子目录确有不同命令、职责或约束时才新增嵌套 `AGENTS.md`，不复制父级规则。
