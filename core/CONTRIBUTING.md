# 内核贡献与回归

在[全仓隔离环境](../CONTRIBUTING.md#验证命令)从仓库根执行 `bin/test-core`。跨模块改动必须运行此套件：格式、静态检查、除分流与 DNS 外的全部测试，以及内核与[独立协议实现](../tests/integration/wire.py)的双向互通。分流和 DNS 分别由 `bin/test-policy`、`bin/test-dns` 检查。给出参数时 `bin/test-core` 只运行 `cargo test`，不能代替完整套件。源码要整仓提供，不要只复制内核目录：工作区成员还在上层的 `networking/`、`packaging/linux/manager/` 和 `tests/lab/`，规则库取自 `rules/`。手工双端脚本和成品管理器有不同的环境文件与归属规则。

## 内核不变量

- **独立建链。** 每条 SOCKS5、CONNECT 和固定 TCP 连接、每个普通 HTTP 请求独立建链，不重放业务数据。代理目标域名交出口解析；固定 TCP 是出口侧目标，不做业务策略分流。拨号地址与证书身份独立，转发器不参与认证。[单次建链](crates/tunnel/src/open.rs)不重试；[换线](../networking/routing/src/connect.rs)只发生在目标还没有被访问时。
- **一条隧道一个驱动任务。** [link.rs](crates/tunnel/src/link.rs) 的驱动任务独占 TLS 连接，读、写、心跳和关闭互不等待，应用侧停读或停写不影响对端判断存活。上层只经 `Tunnel` 交换应用字节，同一方向同时只能有一处等待。
- **结束必须完整。** 双向 END 都完成后，TLS 结束才算正常关闭，其余提前结束都是截断，必须报错。整批解码合法后才公布 END，END 后只允许空心跳。等待 TLS 关闭期间仍传播错误、取消和超时。服务端 TLS 握手完成前的 FIN 要及时回收。
- **丢弃即取消。** 双向 END 未完成时丢弃 `Tunnel` 就是取消：送出已经排队的数据，再在 TLS 内通知对端，绝不补发 END；对端停读、写不出去时直接断开。取消原因由 [Abort](crates/base/src/abort.rs) 传递，被取消的 future 直接丢弃，需要收尾的资源在各自的 `Drop` 里处理。取消与结果同时就绪时以取消为准；[期限](crates/base/src/clock.rs)与结果同时就绪时以结果为准。
- **取消安全。** 会被 `select!` 丢弃后重来的分支，只能放中途丢弃也不留半截进度的等待；[Tunnel](crates/tunnel/src/link.rs) 的 `read`、`take`、`writable`、`write` 和 [Tcp](crates/tunnel/src/channel.rs) 的 `read` 都满足。`Tunnel::read_exact` 和 `Tcp::write` 会丢失进度，只能用在随后放弃整条连接的分支。
- **发送按 TLS 记录对齐。** [frame.rs](crates/tunnel/src/frame.rs) 把发送的 DATA 载荷限制为 16381 字节，连同帧头恰好装满一条 TLS 记录。帧只能整批交给 TLS，因此库内发送缓冲不设上限，积压由 `link.rs` 的水位控制，写入后必须 flush。接收端不能依赖这种对齐。
- **队列占满不等于对端阻塞。** 被唤醒的任务要等当前任务让出线程才能运行，突发数据会先占满队列。不能反压来源的 [UDP 回包](crates/tunnel/src/packet/udp.rs)先停读，把积压留在系统的接收缓冲里，持续占满才整包丢弃。写给应用的数据按记录大小[分段](crates/tunnel/src/channel.rs)，攒成大段会妨碍 Linux 为慢读的应用放大接收窗口。
- **心跳不代替业务进展。** 心跳发送与接收计时独立。主动停读期间不判断对端静默，由 TCP 写入、半关闭或 HTTP 进展期限约束，心跳不能刷新这些期限。静默检查排在读取之后，停顿恢复时已经到达的数据优先。期限和心跳只用 [clock.rs](crates/base/src/clock.rs)：标准库与 tokio 的时钟在 macOS 睡眠期间停走。
- **关闭方式表达完整性。** 数据不完整的 TCP 以 RST 关闭，写侧已经结束的只能普通关闭；两者由 [sock.rs](crates/base/src/sock.rs) 的 `reset` 区分。接收缓冲非空时直接关闭也会触发 RST，对端可能读不到刚写出的内容，因此最后的应答用 `finish` 发送，隧道发出取消通知后先读空已到达的数据再释放。因背压停读时，另用 `broken` 等待对端复位：它不把 FIN 当成取消，也不取走系统记录的错误，剩余的数据和连接的结局由读取如实报告。一端失效后，它送达的数据先[交付](crates/tunnel/src/relay.rs)给另一端，再取消两端。
- **迟到结果不外泄。** 未交接的连接随 future 丢弃；无人等待的[解析](crates/base/src/resolve.rs)结果不写缓存，也不交给其他请求。会话返回后才归还[名额](crates/base/src/service.rs)，未排空的上游仍占出口名额。
- **HTTP 按序应答。** 普通 HTTP 按请求路由，安全方法组有限并行，其他方法独占。前序正文及响应决定后序请求和 CONNECT 能否开始。提前响应后排空剩余上传或关闭连接。错误行不能混入未完成的报文。一条本地连接的读取、处理和写出都在[同一个任务](crates/client/src/http.rs)里推进，返回时它占用的上游已经释放。
- **错误码是契约。** [Fault](crates/base/src/fault.rs) 的 `code` 跨进程、跨语言使用，不随底层库改名。证书、协议、认证和目标错误不能映射成[线路故障码](../networking/routing/src/faults.rs)，否则会触发自动换线。
- **派生子进程的角色只用一个线程。** [监管者](crates/supervisor/src/lib.rs)、[控制台适配器](crates/control/src/adapter.rs)和 [Linux 管理器](../packaging/linux/manager/src/lib.rs)的子进程都从主线程派生：Linux 的父进程死亡信号跟随派生它的线程；macOS 上另一线程同时派生会继承尚未设为 CLOEXEC 的描述符，父子通道断开就无法被发现。UU 和 TUN 组件把标准输入关闭当作停止信号，而 tokio 等待子进程退出前会先关闭仍由它持有的标准输入，因此派生后要立即取出。`local-tun` 的协议栈和引擎分属两个线程，引擎派生归属工具、协议栈新建套接字时持有[同一把锁](../networking/local-tun/src/lib.rs)。入口的通道读尽后才[处理退出](crates/supervisor/src/worker.rs)，最后一条消息往往就是退出原因。启动者遗留的状态由可执行文件在入口处[统一清除](crates/base/src/process.rs)：忽略 SIGCHLD 会让子进程的退出无从得知，多余的描述符会被后台实例长期占着。

## 按改动选择检查

| 验证范围 | 命令 |
| --- | --- |
| 地址、选项、配置、解析、拨号、自指与名额 | `bin/test-core -p twinferry-base` |
| 证书、主机身份、ALPN、握手期限与授权前副作用 | `bin/test-core -p twinferry-tls` |
| AUTH、控制帧、截断、取消、心跳与双向关闭 | `bin/test-core -p twinferry-tunnel --test session` |
| 双向转发的背压、半关闭、复位与无进展期限 | `bin/test-core -p twinferry-tunnel --test relay` |
| 出口目标限制、解析、取消、名额与排空 | `bin/test-core -p twinferry-server --test tcp` |
| UDP、IP、能力协商与主动取消 | `bin/test-core -p twinferry-tunnel -p twinferry-server` |
| 固定 TCP 与 SOCKS5 入口、目标先发数据、建链期限与取消 | `bin/test-core -p twinferry-client --test streams` |
| HTTP 报文解析、定界与重新生成 | `bin/test-core -p twinferry-http1` |
| HTTP 逐请求路由、并发顺序、停顿、提前响应和 CONNECT | `bin/test-core -p twinferry-client --test http --test http_pipeline --test http_failures` |
| 代理及固定建链检查、事件与流量 | `bin/test-core -p twinferry-client --test checks --test http_checks --test http_events` |
| 多线路选择、学习、切网、DNS 与直连落点 | `bin/test-core -p twinferry-routing` |
| 后台启动、状态、退避、重启、控制通道与实例交接 | `bin/test-core -p twinferry-supervisor` |
| 内置组件的预检、登录、崩溃恢复、停止与失败归因 | `bin/test-core -p twinferry-transports` |
| 控制台适配器、启动预检和 `bin/tunnel`，使用完整可执行文件 | `bin/test-core -p twinferry-app` |
| 规则下载的 TLS 信任、重定向与中断 | `bin/test-core -p twinferry-fetch` |
| 本地 TUN 的规则、策略组、订阅匹配、名称还原、直连解析与来源核验 | `bin/test-core -p twinferry-local-tun` |
| 订阅下载、推荐规则的快照与更新 | `bin/test-core -p twinferry-rule-sources` |
| 规则文件的解析与上限 | `bin/test-core -p twinferry-rule-import` |
| 用户态协议栈的双栈、背压、复位、健康切换与会话结束，使用完整可执行文件 | [本地 TUN 与订阅](../CONTRIBUTING.md#本地-tun-与订阅) |
| 本机桥的认证、按应用落点、撤销、换代与 DNS | `bin/test-network bridge`，先满足[隔离要求](../CONTRIBUTING.md#网络恢复和资源) |
| 两种 TCP 通路在延迟、丢包和中断下的恢复 | `bin/test-network tcp`，先满足[隔离要求](../CONTRIBUTING.md#网络恢复和资源) |
| 脚本语法 | `bash -n core/bin/tunnel`、`bash -n core/tunnel.env.example` |

本机桥变更另按[独立进程验证](../apps/macos/CONTRIBUTING.md#验证边界)核对 Swift 对端；旧客户端与出口的互通不能只靠同一版本的两端自测。
