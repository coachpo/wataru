# 项目代理指引

本文件适用于整个仓库。项目文档使用中文；入口见 [文档索引](docs/README.md)，开发流程与原则由 [CONTRIBUTING.md](CONTRIBUTING.md) 维护。

## 修改位置

| 需求 | 首先检查 |
| --- | --- |
| 本地 SOCKS5、协议分流、代理入口 | `client.js` |
| HTTP 逐请求路由、CONNECT、调度和错误边界 | `http-proxy.js` |
| 客户端共同建链期限、取消与交接 | `client-tunnel.js` |
| TLS 拨号、服务器工厂、证书和 ALPN 检查 | `tls-transport.js` |
| TLS 内客户端认证入口 | `tunnel.js` |
| DATA/END、精确读取、半关闭与背压 | `framed-socket.js` |
| 版本 / ALPN、地址编码及共享状态码 | `protocol.js` |
| 凭据、服务器身份、客户端信任和运行时校验 | `config.js` |
| 出口接入、目标拨号与服务器 DNS | `server.js` |
| socket 工具、DNS 缓存和监听生命周期 | `util.js` |
| 监管 / shell 启停和配置映射 | `daemon.js` / `bin/tunnel`、`tunnel.env.example` |
| 行为验证 | `test/*.test.js`；测试证书说明见 [贡献指南](CONTRIBUTING.md#环境与准备) |

关系和格式见 [架构](docs/architecture.md)，配置见 [运维](docs/operations.md)，信任边界见 [安全说明](docs/security.md)。

## 必须保留的实现约束

- CommonJS、Node.js 内置模块、无第三方运行依赖。支持已修补的 24 / 26 LTS，范围以 `package.json` 与 `config.js` 为准；不把声明范围写成逐版本验证结果。
- 只支持 TLS 1.3 与精确 ALPN `simple-tunnel/5`、AUTH `0x05`。证书链、预期主机身份和 ALPN 验证先于客户端凭据发送；不得增加 `rejectUnauthorized:false` 或旧 `/4`、自定义密码协议自动回退。不兼容变更须明确版本和两端升级要求。
- 使用标准 TLS `TLS_CHACHA20_POLY1305_SHA256`；增加套件时先核验运行时的密钥使用预算 / 更新策略，不能误套 ChaCha 与 AES-GCM 的不同界限。
- 服务器证书身份与独立 32 字节随机客户端凭据不同。格式校验不证明熵；不得恢复旧口令 KDF、指纹或自行实现密钥交换 / AEAD。
- 服务端只有在 AUTH 成功且完整解析 OPEN 目标后才拨号。服务端未启用 mTLS，不能用其 `authorized=false` 误判客户端认证结果。
- SOCKS5 / CONNECT 每连接一条 TLS 隧道；普通 HTTP 每请求一条，同一代理连接可跨目标复用。不要无意引入传输多路复用或服务端明文代理。
- DATA/END 只是 TLS 内应用分帧，长度是载荷长度。END 必须为空，表示应用方向 EOF，不立即发送 TLS FIN；只有本地 END 排空且收到对端 END 后才结束 TLS。双向 END 完成前的底层关闭是取消 / 截断；残余帧、重复 END、END 后字节都失败。不能仅凭 TLS `end` 证明认证关闭。
- 应用半关闭后仍须能取消 pending / 迟到拨号和已连接上游。正常 `finished()` 等待 TLS 关闭；关闭等待期间仍要接收并传播底层 / 分帧错误，不能被已置位的 `destroyed` 吞掉。
- 保留双向半关闭、精确读取与流式读取互斥、握手残留字节和待读正文顺序。
- `relay()` 区分正常关闭与异常取消：源端无错误且读写正常结束时，不能销毁仍在排空的对端写入 / END / `_final()`。
- 背压等待必须续写剩余数据；取消时移除 drain 监听，当前及排队 write / end / finished 恰好一次收尾。
- socket 与应用分帧流从创建起保持异步 `error` 监听。TLSWrap 或已请求写侧 shutdown 的 socket 不能用 TCP `resetAndDestroy()`；错误仍需传播为失败，不能伪装成正常 EOF。上游自身 fd 必须回收，不承诺已收到 TCP FIN 的外部目标立即观察到完整关闭。
- `openTunnel()` 与实际接管点都检查本地关闭和隧道失败，不把合法半关闭当错误。HTTP 安全方法组可并行，非安全方法隔开前后处理；提前响应后排空正文或关闭本地连接再复用。
- 保留既有 1024 接入上限、30 秒阶段空闲 / TLS 握手和默认 15 秒建链配置；默认开发原则不授权擅自删除或收紧它们。

## 工作与验证

- 所有命令从仓库根执行，按 [贡献指南](CONTRIBUTING.md#验证命令) 选窄测；跨模块改动用 `npm test`。TLS 认证变更同时检查 `test/tls-transport.test.js`、`test/tls-security.test.js`。
- JS 语法用 `node --check <文件>`；Bash 用 `bash -n bin/tunnel`。语法不替代行为测试。
- `bin/tunnel up/down/restart` 会操作后台进程；验证只用任务专属配置 / 状态目录，不触碰用户实例。
- 不读取、覆写或提交真实 `tunnel.env`、客户端凭据、服务器私钥和用户状态；使用样例及测试凭据。仓库 `test/fixtures/tls-*.pem` 是公开测试材料，绝不能用于部署。
- 共享设计默认：不确定能力先取宽松工作假设并记录；默认请求合法，不添加未要求的滥用控制、保守限流或对抗性加固。最佳情况为默认，最坏情况为具名决策；重审条件见 [贡献指南](CONTRIBUTING.md#设计与开发原则)。
- 按职责保持文件内聚与可导航，不套统一行数上限，也不为缩短文件制造碎片。
- 共享事实按 [文档索引](docs/README.md) 归属维护。只有子目录确有实质不同命令或约束时才增嵌套 `AGENTS.md`，不要复制父级规则。
