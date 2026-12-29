//! 后台监管：进程生命周期、控制通道、事件记录与启动交接。
//!
//! 监管者是独立于命令行和控制台的后台进程，看管一个入口（`client` 或 `server` 角色）。桌面会话的监管者
//! 还看管线路组件，并填写实例、代次和事件的归属。命令行与控制台凭状态目录里的 PID 文件和套接字找到它，
//! 这套协议在新旧版本之间共用。

mod attribution;
mod channel;
mod cli;
mod command;
mod instance;
mod journal;
mod launch;
mod messages;
mod session;
mod supervisor;
#[cfg(test)]
mod testing;
mod work;
mod worker;

pub use command::{Command, command};
pub use launch::{Launch, launch};
pub use work::{Exit, Setup, Work};

use serde_json::Value;
use std::path::PathBuf;
use wataru_base::Result;
use wataru_process::{log, raise_file_limit};

/// 内核可执行文件与对外标识。
#[derive(Clone)]
pub struct Kernel {
    /// 监管者、入口和线路守卫都是这个文件的不同角色。
    pub program: PathBuf,
    /// 内核目录。控制请求用 `<目录>/client.js` 或 `<目录>/server.js` 标识入口：旧版监管者只认这两个字符串，
    /// 改动它们就无法查询和停止仍在运行的旧实例。文件不必存在。
    pub directory: PathBuf,
    /// 生成一份本机桥身份，含私钥。
    pub identity: fn() -> Value,
}

/// `daemon` 角色：在前台或后台监管一个入口，或查询、停止已有的监管者。
pub fn main(kernel: Kernel, args: Vec<String>) -> ! {
    run(cli::run(kernel, args))
}

/// `supervise` 角色：由 [`launch`] 派生的桌面监管进程。
pub fn hosted(kernel: Kernel) -> ! {
    run(launch::hosted(kernel))
}

/// 只用一个线程。子进程都从主线程派生：Linux 的父进程死亡信号跟随派生它的线程，macOS 上另一线程
/// 恰好同时派生会继承尚未设好 CLOEXEC 的描述符，使父子通道的断开无法被发现。
fn run(role: impl Future<Output = Result<i32>>) -> ! {
    log::guard_panics();
    raise_file_limit();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("无法创建运行时");
    match runtime.block_on(role) {
        Ok(code) => log::exit(code),
        Err(fault) => log::fail(fault),
    }
}

/// 受监管的进程：本地入口，或出口。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Client,
    Server,
}

impl Role {
    /// 角色名，也是状态目录里各文件的前缀。
    fn name(self) -> &'static str {
        match self {
            Self::Client => "client",
            Self::Server => "server",
        }
    }

    /// 事件和错误里的称呼。
    fn title(self) -> &'static str {
        match self {
            Self::Client => "客户端",
            Self::Server => "网络出口",
        }
    }

    /// 入口标识的文件名部分。
    fn file(self) -> &'static str {
        match self {
            Self::Client => "client.js",
            Self::Server => "server.js",
        }
    }
}

impl Kernel {
    fn entry(&self, role: Role) -> String {
        self.directory.join(role.file()).to_string_lossy().into_owned()
    }
}
