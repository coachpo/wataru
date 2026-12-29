# 宿主贡献与回归

跨模块改动从仓库根执行 `bin/test-core`，它同时检查内核与宿主，见[内核贡献指南](../core/CONTRIBUTING.md)。宿主只组装内核、管理进程和文件，业务规则、选路和协议的改动应当落在内核里。

## 宿主不变量

- **派生子进程的角色只用一个线程。** [监管者](supervisor/src/lib.rs)、[控制台适配器](control/src/adapter.rs)和 [Linux 管理器](../packaging/linux/manager/src/lib.rs)的子进程都从主线程派生：Linux 的父进程死亡信号跟随派生它的线程；macOS 上另一线程同时派生会继承尚未设为 CLOEXEC 的描述符，父子通道断开就无法被发现。UU 和 TUN 组件把标准输入关闭当作停止信号，而 tokio 等待子进程退出前会先关闭仍由它持有的标准输入，因此派生后要立即取出。`local-tun` 的协议栈和引擎分属两个线程，引擎派生归属工具、协议栈新建套接字时持有[同一把锁](../networking/local-tun/src/lib.rs)。
- **最后一条消息先于退出。** 入口的通道读尽后才[处理退出](supervisor/src/worker.rs)，最后一条消息往往就是退出原因。启动者遗留的状态由可执行文件在入口处[统一清除](process/src/startup.rs)：忽略 SIGCHLD 会让子进程的退出无从得知，多余的描述符会被后台实例长期占着。
- **入口确认之后才算切换。** [监管者](supervisor/src/session.rs)先准备组件和候选，收到入口的 `applied` 之后才更换自己记录的配置，进程重启时使用最后确认的那一份。提交之后入口退出，结果就是未知，不能替它断定成功或失败。
- **组件跟随线路，不跟随配置。** 线路标识、出口和承载参数都没有变化时，切换沿用[线路池](transports/src/pool.rs)里的组件；其余组件等内核报告线路不再使用才停止。同一份 UU 登录目录同时只能有一个组件使用，不能为了切换结束正在承载连接的会话。
- **身份只整套更换。** [签发](roles/src/identity.rs)只在新目录进行，不在原地改写。应答和事件只给出证书、CA 和凭据的位置，不提到私钥，也不输出凭据内容。
- **实例标识不变。** 状态目录、PID 文件名、控制套接字和 `client.js`、`server.js` 标识在新旧版本之间共用，见[控制契约](../docs/control.md#请求和归属)。

## 按改动选择检查

| 验证范围 | 命令 |
| --- | --- |
| 选项、环境变量、角色外壳、身份签发与核对 | `bin/test-core -p wataru-roles` |
| 实例记录、父子通道与日志输出 | `bin/test-core -p wataru-process` |
| 后台启动、状态、退避、重启、控制通道、实例交接，以及运行中切换 | `bin/test-core -p wataru-supervisor` |
| 内置组件的预检、登录、共享、释放、崩溃恢复、停止与失败归因 | `bin/test-core -p wataru-transports` |
| 控制台适配器、启动预检、本机网络出口和 `bin/tunnel`，使用完整可执行文件 | `bin/test-core -p wataru-app` |
| 规则下载的 TLS 信任、重定向与中断 | `bin/test-core -p wataru-fetch` |
| 本地 TUN 的规则、策略组、订阅匹配、名称还原、直连解析与来源核验 | `bin/test-core -p wataru-local-tun` |
| 订阅下载、推荐规则的快照与更新 | `bin/test-core -p wataru-rule-sources` |
| 规则文件的解析与上限 | `bin/test-core -p wataru-rule-import` |
| Linux 出口的安装、升级、配置与服务管理 | `bin/test-core -p wataru-manager` |
| 用户态协议栈的双栈、背压、复位、健康切换与会话结束，使用完整可执行文件 | [本地 TUN 与订阅](../CONTRIBUTING.md#本地-tun-与订阅) |
| 脚本语法 | `bash -n hosts/bin/tunnel`、`bash -n hosts/tunnel.env.example` |
