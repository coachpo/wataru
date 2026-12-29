//! 本进程与子进程的状态。

use rustix::io::{FdFlags, fcntl_setfd};
use std::{fs, os::fd::BorrowedFd};

/// 清除启动者遗留的、会影响子进程的状态。在 `main` 开头调用，此时还没有其他线程和子进程。
pub fn enter() {
    // 启动者可能忽略 SIGCHLD。系统会因此自行回收子进程，无从得知它们怎样退出。
    // SAFETY: 只恢复默认处置，不登记处理函数。
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) };
    // 启动者打开的其他描述符不带进后台进程。它们长期占着管道的写端或文件锁，启动者会一直等不到释放。
    let table = if cfg!(target_os = "linux") { "/proc/self/fd" } else { "/dev/fd" };
    for entry in fs::read_dir(table).into_iter().flatten().flatten() {
        if let Some(fd) = entry.file_name().to_str().and_then(|name| name.parse().ok()).filter(|fd| *fd > 2) {
            // SAFETY: 编号刚从本进程的描述符表读出，此时没有其他线程，它不会被关闭或复用。
            let _ = fcntl_setfd(unsafe { BorrowedFd::borrow_raw(fd) }, FdFlags::CLOEXEC);
        }
    }
}

macro_rules! signal_names {
    ($($name:ident)*) => {
        /// 信号的名称，用于日志和状态。
        pub fn signal_name(signal: i32) -> String {
            $(if signal == libc::$name { return stringify!($name).into(); })*
            format!("SIG{signal}")
        }
    };
}

signal_names! {
    SIGHUP SIGINT SIGQUIT SIGILL SIGTRAP SIGABRT SIGBUS SIGFPE SIGKILL SIGUSR1 SIGSEGV SIGUSR2 SIGPIPE
    SIGALRM SIGTERM SIGXCPU SIGXFSZ SIGSYS
}
