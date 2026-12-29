//! 本地 TUN：普通用户进程里的 TCP/IP 协议栈与选路引擎。
//!
//! 协议栈从特权服务取得接口描述符，把 IP 包还原成连接；引擎决定每条新连接交给哪个本机入口、直连还是拒绝。
//! 两者都不打开设备，也不改路由。

mod engine;
mod stack;

use std::sync::Mutex;

pub use engine::subscriptions::main as validate_subscription;

/// 派生子进程与创建业务连接互斥。macOS 上新套接字要多用一次调用才设为 CLOEXEC，恰好在两步之间派生的
/// 归属查询助手会一直占着那条连接，对端等不到它结束。
static FORK: Mutex<()> = Mutex::new(());

/// 角色入口。没有参数时服务一次接管，`--preview` 与 `--validate` 各处理标准输入里的一个请求。
pub fn main(args: Vec<String>) -> ! {
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => stack::main(),
        [option @ ("--preview" | "--validate")] => engine::preview(option == "--validate"),
        _ => std::process::exit(2),
    }
}
