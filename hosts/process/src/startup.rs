//! 本进程的启动、资源上限和停机信号，以及它们对子进程的影响。

use crate::ipc::Receiver;
use rustix::{
    io::{FdFlags, fcntl_setfd},
    process::{Resource, Rlimit, getrlimit, setrlimit},
};
use std::{fs, os::fd::BorrowedFd};
use tokio::signal::unix::{Signal, SignalKind, signal};

/// 清除启动者遗留的、会影响子进程的状态，并让内核日志写到标准输出。在 `main` 开头调用，此时还没有
/// 其他线程和子进程。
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
    crate::log::install();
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

/// 把打开文件数的软上限提高到系统允许的最大值。每条连接至少占两个描述符，
/// macOS 图形程序的默认值只有 256。必须在启动子进程之前调用，由它们继承。
pub fn raise_file_limit() {
    let limit = getrlimit(Resource::Nofile);
    let Some(current) = limit.current else { return };
    // macOS 报告的硬上限可能高于内核实际接受的值，逐级回退。
    let ceiling = limit.maximum.unwrap_or(1 << 20).min(1 << 20);
    for target in [ceiling, 65_536, 10_240] {
        if target > current
            && target <= limit.maximum.unwrap_or(u64::MAX)
            && setrlimit(Resource::Nofile, Rlimit { current: Some(target), maximum: limit.maximum }).is_ok()
        {
            return;
        }
    }
}

/// 停机信号。要在报告就绪之前登记：此后随时可能收到信号，按默认处置会被当成异常退出。
pub struct Signals {
    interrupt: Signal,
    terminate: Signal,
}

impl Signals {
    pub fn watch() -> Self {
        Self {
            interrupt: signal(SignalKind::interrupt()).expect("无法登记 SIGINT"),
            terminate: signal(SignalKind::terminate()).expect("无法登记 SIGTERM"),
        }
    }

    /// 等到需要停机，返回写入日志的原因。`parent` 在父进程通道关闭时完成。
    pub async fn stop_requested(mut self, parent: Option<impl Future<Output = ()>>) -> &'static str {
        let disconnected = async {
            match parent {
                Some(parent) => parent.await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = self.interrupt.recv() => "SIGINT",
            _ = self.terminate.recv() => "SIGTERM",
            () = disconnected => "disconnect",
        }
    }
}

/// 受管角色在启动期间失去监管者时返回 `None`。独立角色的通道只用来通知监听结果。
pub async fn startup<T>(
    supervised: bool,
    messages: Option<&mut Receiver>,
    start: impl Future<Output = T>,
) -> Option<T> {
    let Some(parent) = messages.filter(|_| supervised) else { return Some(start.await) };
    tokio::select! {
        biased;
        () = parent.disconnected() => None,
        started = start => Some(started),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc;
    use serde_json::Value;
    use std::{io::Write, os::unix::net::UnixStream, time::Duration};
    use tokio::time::timeout;
    use wataru_base::service::listen;

    #[tokio::test]
    async fn startup_releases_the_listener_when_the_supervisor_leaves_during_lookup() {
        let ((reply, mut inbox), channel) = ipc::pair().unwrap();
        let (supervisor, mut events) = ipc::adopt(channel).unwrap();
        assert!(supervisor.send(&"network"));
        assert_eq!(inbox.recv::<String>().await.unwrap(), "network");

        let start = async {
            let bridge = listen("127.0.0.1", 0).await.unwrap();
            assert!(reply.send(&bridge.address.port()));
            std::future::pending::<()>().await;
            bridge
        };
        let leave = async move {
            let port = events.recv::<u16>().await.unwrap();
            assert!(supervisor.send(&"routes"));
            supervisor.flushed().await;
            drop(supervisor);
            port
        };
        let role = startup(true, Some(&mut inbox), start);
        let (started, port) = timeout(Duration::from_secs(3), async { tokio::join!(role, leave) })
            .await
            .expect("监管者已退出，不能继续等待监听地址解析");
        assert!(started.is_none());
        listen("127.0.0.1", port).await.unwrap();
    }

    #[tokio::test]
    async fn startup_preserves_messages_after_setup_including_an_unfinished_line() {
        let ((_reply, mut inbox), channel) = ipc::pair().unwrap();
        let mut supervisor = UnixStream::from(channel);
        supervisor.write_all(b"\"network\"\n\"routes\"\ninvalid\n\"sample\"\n\"net").unwrap();
        assert_eq!(inbox.recv::<String>().await.unwrap(), "network");
        startup(true, Some(&mut inbox), async {}).await.unwrap();
        supervisor.write_all(b"workChanged\"\n\"probe\"\n").unwrap();
        drop(supervisor);
        for expected in ["routes", "sample", "networkChanged", "probe"] {
            assert_eq!(inbox.recv::<String>().await.unwrap(), expected);
        }
        assert!(inbox.recv::<String>().await.is_none());
    }

    #[tokio::test]
    async fn a_closed_notification_channel_does_not_cancel_standalone_startup() {
        let ((_reply, mut inbox), channel) = ipc::pair().unwrap();
        drop(channel);
        assert!(inbox.recv::<Value>().await.is_none());
        let listening = startup(false, Some(&mut inbox), listen("127.0.0.1", 0)).await.unwrap().unwrap();
        assert_ne!(listening.address.port(), 0);
    }
}
