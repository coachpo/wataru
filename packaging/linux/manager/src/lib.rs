//! GNU Linux 出口的管理命令：安装、配置与服务管理。
//!
//! `twinferry` 命令本身是短命进程。`start` 派生的后台进程或前台的 `run` 是监管者，看管出口、内置 UU 与
//! cloudflared 三个组件，并经状态目录中的套接字应答其他命令。出口和后台监管者都是本软件包的同一个
//! 可执行文件，其余组件是独立程序。

mod check;
mod cli;
mod cloudflared;
mod command;
mod control;
mod doctor;
mod files;
mod install;
mod options;
mod package;
mod service;
mod settings;
mod setup;
mod startup;
mod supervisor;
#[cfg(test)]
mod testing;
mod uu;
mod worker;

use std::io::{self, Write};
use twinferry_base::{Fault, Result};

/// `start` 派生的后台监管者的角色名，后接可选的组件名。
const MANAGER: &str = "manager";

/// `twinferry` 命令，`args` 不含程序名。
///
/// 可执行文件须位于软件包的 `bin/twinferry`，软件包根目录由它的真实路径推出。
pub fn main(args: Vec<String>) -> ! {
    if let Some((first, rest)) = args.split_first()
        && first == MANAGER
    {
        worker(rest.to_vec());
    }
    let package = startup::enter(&args).unwrap_or_else(|fault| fail(&fault));
    run(cli::run(package, args))
}

/// 后台监管进程，只能由 `twinferry start` 派生。`main` 收到对应的角色名时转到这里。
pub fn worker(args: Vec<String>) -> ! {
    run(control::hosted(args))
}

/// 只用一个线程，组件都从主线程派生：父进程死亡信号跟随派生组件的线程，不是进程。
fn run(work: impl Future<Output = Result<i32>>) -> ! {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("无法创建运行时");
    match runtime.block_on(work) {
        Ok(code) => std::process::exit(code),
        Err(fault) => fail(&fault),
    }
}

fn fail(fault: &Fault) -> ! {
    let _ = writeln!(io::stderr(), "twinferry: {fault}");
    std::process::exit(1);
}
