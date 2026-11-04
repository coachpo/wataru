# 开发与贡献指南

本指南维护开发环境、验证流程和设计原则。使用与部署从 [README](README.md) 开始；组件与协议见 [架构](docs/architecture.md)，配置见 [运维](docs/operations.md)，信任边界见 [安全说明](docs/security.md)。

## 环境与准备

- [package.json](package.json) 声明 Node.js `>=18`，使用 CommonJS。该范围是项目声明，不代表每个版本和平台均已验证；本次审阅的实际环境与结果见 [审阅记录](docs/review-2026-11-04.md)。
- 项目没有第三方运行或测试依赖，也没有构建步骤；已有 Node.js 即可执行，不需要先运行 `npm install`。
- 测试使用 Node.js 内置测试运行器和本机 TCP 端口；端到端测试会启动临时 `server.js`、`client.js` 子进程。
- 快捷脚本需要 Bash、`node` 和常见 Unix 命令；直接运行 JavaScript 入口不依赖该脚本。macOS 的 launchd 示例不是跨平台验证结论。

所有命令都在仓库根目录执行。

```bash
node --version
npm --version
node server.js --help
node client.js --help
node daemon.js --help
```

本地联调可参考 [运维指南](docs/operations.md)。两端使用专门的测试口令，优先通过口令文件提供；不应使用真实部署凭据。快捷脚本会载入配置文件并操作后台进程，隔离配置和状态目录后再用于验证。

## 代码职责与修改边界

- `client.js` 负责 SOCKS5 协商与入口分流，`http-proxy.js` 负责 HTTP 逐请求路由 / CONNECT，`client-tunnel.js` 负责客户端建链的共同期限与取消；`server.js` 负责隧道接入和目标连接。不要把明文代理服务迁回服务器端。
- `tunnel.js` 是双方共用的线协议实现；协议兼容性、帧边界、记录计数器和密钥方向应在此保持一致。
- `util.js` 维护与密码学无关的 socket、DNS、配置和生命周期工具，避免在两端复制同一套逻辑。
- `daemon.js` 与 `bin/tunnel` 分别维护子进程监管和用户启停入口；直接 Node.js 命令与快捷脚本的配置行为不同，见 [运维指南](docs/operations.md)。

SOCKS5 / CONNECT 每连接一条隧道；普通 HTTP 每请求一条隧道，代理连接复用时须逐请求选择目标并保持响应顺序。安全方法组可并行，但非安全方法必须保持处理顺序，不能只排列返回的响应。修改流处理时，同时考虑握手残留字节、精确读取、背压、认证半关闭和异步错误传播；新增功能不能依赖静默丢弃数据或吞掉合法错误获得通过。

## 验证命令

| 改动范围 | 现有检查 |
| --- | --- |
| 握手、密码学、目标头、记录层、流转发 | `node --test test/tunnel.test.js` |
| 本地代理、客户端/服务端配置及进程间行为 | `node --test test/e2e.test.js` |
| 客户端建链共同期限、取消与拨号 AbortSignal | `node --test test/client-tunnel.test.js` |
| 服务端目标拨号取消、迟到连接与半关闭 | `node --test test/server-cancel.test.js` |
| HTTP 跨目标路由、请求头边界、正文与 IPv6 | `node --test test/http-proxy.test.js` |
| HTTP 响应完整性、pipeline 调度、提前响应与取消 | `node --test test/http-failure.test.js` |
| 跨模块行为或交付前的完整功能回归 | `npm test` |
| Bash 语法 | `bash -n bin/tunnel` |
| 指定 JavaScript 文件语法 | `node --check client.js`（替换为受影响文件） |
| 文档或补丁空白问题 | `git diff --check` |

`npm test` 等价于 `node --test test/tunnel.test.js test/e2e.test.js test/client-tunnel.test.js test/http-proxy.test.js test/http-failure.test.js test/server-cancel.test.js`，定义在 [package.json](package.json)。语法检查不证明运行时正确；行为改动仍需对应测试。

纯文档修改核对事实、链接、锚点和补丁即可，不要求无关的全套测试。仓库目前没有独立的文档检查器或 CI 配置；不要仅为一次文档编辑引入全仓库验证门禁。

## 现有覆盖与空白

### 协议测试

[test/tunnel.test.js](test/tunnel.test.js) 使用进程内真实 socket，覆盖：

- PSK 派生、IPv4/域名目标编码与 IPv6 目标往返。
- 1 MiB 双向转发、写侧半关闭后继续接收。
- 线路上没有测试中的明文标记、口令不一致与密文/目标头篡改拒绝。
- 拆分写入和逐字节写入时的目标头解析、非隧道流量拒绝、relay 故障传播。
- 数据 / 结束记录截断、记录边界缺少结束记录、非空 / 重复结束、结束后数据拒绝；认证半关闭后排空待读数据，两端拒绝旧版本 `0x02`。
- 背压期间远端 RST、主动错误销毁与普通销毁，当前 / 排队写入、结束回调和 `finished()` 恰好一次失败；正常 drain 后续写完整。

### 端到端测试

[test/e2e.test.js](test/e2e.test.js) 启动真实客户端与服务器进程，覆盖：

- 域名目标经服务端连接、1 MiB 双向数据、8 MiB 双向背压回归、20 条并发隧道。
- 错误口令的 SOCKS5 应答、服务器端口拒绝 SOCKS5 请求。
- HTTP 绝对地址请求、同目标 keep-alive、CONNECT、`502` 和相对地址请求 `400`。
- 握手后对端 RST 不导致客户端或服务器进程退出。
- 静默握手 / 目标状态的客户端超时返回 HTTP `504`、SOCKS5 `0x06`，并关闭远端连接。

### 建链与 HTTP 专项回归

[test/client-tunnel.test.js](test/client-tunnel.test.js) 使用真实 socket，覆盖静默握手 / 目标状态的超时、本地关闭取消、预关闭不拨号、成功建链后允许空闲，以及 `dial()` 的提前 / 同步取消；还验证同批成功状态与坏记录不能交出失败隧道、CLI 不误报成功，以及合法认证 EOF 前的完整正文仍可读取。

[test/server-cancel.test.js](test/server-cancel.test.js) 启动真实服务端，使用 [IPC 拨号门控 fixture](test/fixtures/server-dial-gate.js) 协调 DNS 和拨号完成边界，验证客户端取消不留下迟到的上游连接，合法认证半关闭仍可收到完整响应。fixture 仅由测试进程预加载，不是服务运行配置。

[test/http-proxy.test.js](test/http-proxy.test.js) 使用真实两端进程和 socket，覆盖同一代理 socket 的 A→B→A 路由与凭据 / 正文隔离、跨目标 pipeline、GET / DELETE 分块正文与双向 trailer、整块 / 拆分超长请求头拒绝、头后同批大正文、IPv6 字面量、较大响应头和较多字段、HTTP 半关闭，以及 CONNECT 建链时早到字节不丢失。

[test/http-failure.test.js](test/http-failure.test.js) 使用真实 socket 和门控隧道，覆盖后序错误不能污染或冒充前序响应、HTTP/1.0 关闭分帧截断必须成为连接错误、PUT→GET 处理顺序、安全 GET 仍可并行、提前 413 后排空上传并复用，以及关闭后排队请求不再拨号。

这些测试不等于独立密码学审计、全平台兼容认证或长期运行保证。当前测试未覆盖守护进程/快捷脚本的完整生命周期、配置文件覆盖顺序、DNS 缓存边界、日志轮转、持续运行资源上界等；历史发现与修复映射见 [审阅记录](docs/review-2026-11-04.md)。不要把功能测试通过解释成所有异常路径均已验证。

行为修复应优先在可观察边界增加现实回归测试；涉及并发时尽量用确定性事件协调。一次性文档搬迁、删除或措辞检查不应保留为源文本扫描测试。

## 设计与开发原则

以下是后续开发的默认分支，不把尚未观察的平台限制当作事实，也不替代已经接受的安全、隐私和运行要求。

当前 HTTP 响应解析选择宽松预算 `Number.MAX_SAFE_INTEGER`，并用 `maxHeadersCount=0` 避免新增字段数裁剪，以保留原透传能力；请求头仍受 16 KiB 限制。已核对本机参数校验与 [Node.js 24 解析器的整数预算实现](https://raw.githubusercontent.com/nodejs/node/v24.x/src/node_http_parser.cc#L644-L660)，但整个声明版本范围的兼容性仍为工作假设，不将数值宣称为已验证容量或内存保障。遇到官方版本限制、可复现兼容差异、资源故障或明确产品预算要求时重审，不能凭假定最坏情况先降低默认值。

1. **不确定能力先用宽松工作假设。** 平台能力、资源档位或配额尚未确认时，按较宽松能力设计并记录假设，不因猜测最坏情况提前收紧默认值。出现官方限制、实际资源耗尽或明确容量要求时重审；当前 `1024` 连接上限、`30s` 握手阶段空闲上限和默认 `15s` 拨号超时是已实现行为，不因本原则自动移除或更改。
2. **默认绝大多数请求合法。** 不额外要求产品尚不需要的滥用控制、保守限流或对抗性加固。出现实际滥用证据、明确的公开服务需求或已接受的安全要求时，再按具体边界决策；保留现有 PSK、AEAD、默认回环监听与错误处理。
3. **默认走最佳情况，最坏情况具名决策。** 在合法请求、满足前提的正常部署路径上保持实现简单；额外的最坏情况分支须说明触发观察、代价和验收标准，而非继承笼统谨慎。出现可复现故障或明确兼容性、可靠性要求时重审；这不允许忽略已支持输入的错误、半关闭或背压语义。
4. **按职责保持文件内聚与可导航。** 文件增长到职责难分、关键行为难找或局部变更难审阅时，在当前任务范围内按职责拆分。项目未规定统一行数上限；不为缩短文件制造无意义碎片或抽象。新增职责混杂、反复跨区修改等具体维护成本是重审信号。

## 文档与完成标准

- 文档使用中文，不限制项目支持的语言或目标内容。共享事实与政策按 [文档索引](docs/README.md) 的归属维护，不在多个位置重复完整规格。
- 命令、环境变量、默认值、架构和支持范围必须与源码核对；区分当前实现、历史迁移说明、建议和待确认事实。
- 修改影响协议、配置或用户行为时，同步维护相关文档和必要回归测试；不修改无关源码或工具配置。
- 完成前检查实际差异、运行相关检查并如实记录结果与未验证范围。提交、推送、发布与部署仍需相应明确授权。
