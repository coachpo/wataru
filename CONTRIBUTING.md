# 开发与贡献指南

本指南维护开发环境、验证流程和设计原则。使用从 [README](README.md) 开始；实现见 [架构](docs/architecture.md)，运行见 [运维](docs/operations.md)，信任边界见 [安全说明](docs/security.md)。

## 环境与准备

- [package.json](package.json) 声明 `^24.22.1 || ^26.12.1`，使用 CommonJS；CLI 会校验该运行时范围。实际测试版本与结果见 [审阅记录](docs/review-2026-11-04.md)，不是对所有 patch / 平台的认证。
- 无第三方运行或测试依赖、没有构建步骤，无须 `npm install`。测试只用 Node.js 内置模块及回环 TCP / TLS。
- 端到端测试启动临时角色进程；测试 fixture 提供公开的测试 CA、服务器私钥、过期证书和固定凭据，不依赖真实部署。它们只用于测试，绝不可复制到生产。
- Bash 快捷脚本需 `node`、`seq`、`tail` 等工具；直接 JS 入口不依赖该脚本。launchd 示例不代表已验证跨平台常驻。

所有命令从仓库根执行：

```bash
node --version
npm --version
node server.js --help
node client.js --help
node daemon.js --help
```

联调参考 [运维指南](docs/operations.md)，只用专门测试凭据。隔离 `TUNNEL_ENV` 和 `TUNNEL_STATE_DIR` 后再验证快捷脚本，不读取或覆盖真实 `tunnel.env`。

## 代码职责与修改边界

- `client.js` 保留本地 SOCKS5 与分流，`http-proxy.js` 保留 HTTP 路由 / CONNECT / pipeline；`client-tunnel.js` 负责共同期限与取消。
- `tls-transport.js` 负责可信 TLS 拨号和服务端工厂；证书、主机身份、ALPN 验证不允许调用方绕过。
- `tunnel.js` 维护 TLS 内 AUTH，`framed-socket.js` 维护 DATA/END 及流语义；`protocol.js` 维护应用版本、共享状态和地址编码。不要再自行实现密码记录、nonce 或口令 KDF。
- `config.js` 负责运行时、独立客户端凭据、证书与信任输入；`server.js` 只有 AUTH 和目标解析成功后才连接出口。
- `util.js` 维护 socket、DNS 和共享生命周期；`daemon.js` / `bin/tunnel` 维护监管与用户入口。

SOCKS5 / CONNECT 每连接一条传输，普通 HTTP 每请求一条。连接复用不等于固定首个目标；安全方法组可并行，非安全方法保持处理顺序。修改流处理时同时考虑精确读取、残留字节、背压、半关闭、正常排空与异常取消。TLS 不替代这些应用语义。

## 验证命令

| 改动范围 | 检查 |
| --- | --- |
| AUTH、应用帧、目标、背压、半关闭和 relay | `node --test test/tunnel.test.js` |
| 证书、TLS 版本、ALPN、TLS 拨号取消 | `node --test test/tls-transport.test.js` |
| CLI 配置、授权前副作用及 TLS 安全边界 | `node --test test/tls-security.test.js` |
| 真实角色代理与故障应答 | `node --test test/e2e.test.js` |
| 客户端共同期限、取消与接管 | `node --test test/client-tunnel.test.js` |
| 服务端目标拨号取消与迟到连接 | `node --test test/server-cancel.test.js` |
| HTTP 路由、正文、IPv6 与头部边界 | `node --test test/http-proxy.test.js` |
| HTTP 响应完整性、pipeline 与提前响应 | `node --test test/http-failure.test.js` |
| 最终跨模块集成 | `npm test` |
| 语法 / 补丁 | `node --check <文件>`、`bash -n bin/tunnel`、`git diff --check` |

完整命令定义在 [package.json](package.json)，显式包含上述八个测试文件。语法检查不证明运行时正确。纯文档修改核对事实、链接、锚点和差异即可，不要求无关全套测试；没有独立文档工具或 CI，不仅为文档修改引入验证门禁。

## 现有覆盖与空白

[test/tunnel.test.js](test/tunnel.test.js) 使用真实 TLS / socket 验证 AUTH、IPv4 / IPv6 / 域名目标、分段读取、双向流量、END 及畸形帧、截断拒绝、错误传播和正常排空；背压取消必须使当前 / 排队写入、结束回调和 `finished()` 恰好一次收尾。

原始 TCP 源正常关闭后，对端仍须排空待写 DATA 与 END；不能仅用分帧流自回显代替原始 TCP→TLS relay 的关闭回归。正常排空与 RST / 主动取消分别验证，合法半关闭后仍可收到完整响应。

END 是逻辑半关闭，不立即关闭 TLS 写侧；双向 END 完成前的 TLS EOF 必须失败。回归应分别观察应用读侧 EOF 和整个隧道 `finished()`，保证后者等待 TLS 关闭且不漏掉尾随错误；底层关闭后尚未消费的明文仍须按序排空。

[test/tls-transport.test.js](test/tls-transport.test.js) 验证可信 TLS 1.3、错误 CA / 主机名 / 过期证书、旧 TLS / ALPN / 明文拒绝、握手静默超时和取消，以及成功后移除阶段控制。

[test/tls-security.test.js](test/tls-security.test.js) 负责真实配置及授权边界；错误凭据、证书或应用协议不得产生目标连接，凭据不得出现在诊断输出中。新格式只校验 32 字节规范编码，随机熵依赖安全生成来源。

[test/e2e.test.js](test/e2e.test.js) 保留域名远端解析、1 MiB / 8 MiB 双向与背压、并发连接、SOCKS5 / HTTP、keep-alive / CONNECT、失败应答和 RST 不杀进程等真实角色回归。[客户端建链](test/client-tunnel.test.js) 与 [服务端取消](test/server-cancel.test.js) 覆盖静默阶段、提前关闭、迟到拨号与合法半关闭；取消还须覆盖先 END、再普通 / 错误销毁，以及目标已收到 FIN 后的空闲上游，确认服务端自身的入口及上游 fd 及时关闭。不要要求已收到 FIN 的外部目标必然立即观察到完整关闭。[IPC fixture](test/fixtures/server-dial-gate.js) 只协调测试进程时序，不用于服务配置。

[HTTP 功能](test/http-proxy.test.js) 与 [故障回归](test/http-failure.test.js) 保留跨目标凭据隔离、分块正文 / trailer、较大响应头、请求头限制、IPv6、关闭分帧截断、非安全方法顺序、安全方法并发、提前响应排空和 CONNECT 早到字节边界。

测试不等于独立密码学审计、全平台兼容或长期资源保证。守护进程完整生命周期、真实证书签发 / 续期、长期运行与资源上界等仍应按实际部署验证，不从回环测试推断。

行为修复优先增加可观察边界的现实回归，并尽量使用事件协调。不要保留只证明一次性搬迁 / 删除 / 措辞完成的源文本扫描测试。

## 设计与开发原则

以下默认分支不替代已接受的安全、隐私和运行要求。

HTTP 响应解析使用宽松预算 `Number.MAX_SAFE_INTEGER`、`maxHeadersCount=0` 以保留透传范围，请求头仍限 16 KiB；这些是解析配置，不是实测容量或内存保障。实际平台限制、可复现资源故障或明确产品预算要求出现时重审。

1. **不确定能力取宽松工作假设并记录。** 不因猜测最坏情况预先收紧；官方限制、资源耗尽或明确容量要求出现时重审。现有 1024 接入上限、30 秒阶段控制和默认 15 秒建链配置不因此自动更改。
2. **默认绝大多数请求合法。** 不额外添加未要求的滥用控制、保守限流或对抗性加固。出现实际证据或已接受的新要求时按边界决策；保留证书校验、独立认证、回环默认和错误传播。
3. **最佳情况为默认，最坏情况具名决策。** 额外分支需说明触发观察、代价和验收，不继承笼统谨慎；可复现故障或明确兼容 / 可靠性要求触发重审，不得忽略已支持输入、半关闭和背压。
4. **按职责保持内聚与可导航。** 职责难分、行为难找或局部变更难审阅时，在任务内按职责拆分；不设统一行数上限，不为缩短文件制造碎片。

## 完成标准

共享事实按 [文档索引](docs/README.md) 归属维护；区分当前实现、历史证据和待确认事实。影响协议、配置或行为时同步文档与必要回归。完成前审阅差异、运行相关检查并记录未验证范围；提交、推送、发布和部署仍需明确授权。
