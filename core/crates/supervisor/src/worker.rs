//! 入口进程：派生、信号和退出。

use crate::Role;
use rustix::process::{Pid, Signal, kill_process};
use std::{io, os::unix::process::ExitStatusExt, path::Path, process::ExitStatus};
use tokio::process::{Child, Command};
use wataru_base::{Abort, Fault, ipc, process::signal_name};

/// 向尚未回收的子进程发信号。回收后 `id()` 为空，不会误伤复用同一 PID 的其他进程。
pub fn send_signal(child: &Child, signal: Signal) {
    if let Some(pid) = child.id().and_then(|pid| Pid::from_raw(pid.cast_signed())) {
        let _ = kill_process(pid, signal);
    }
}

/// 入口退出的方式。被信号终止时没有退出码。
pub struct Exit {
    pub code: Option<i32>,
    pub signal: Option<String>,
}

impl From<ExitStatus> for Exit {
    fn from(status: ExitStatus) -> Self {
        Self { code: status.code(), signal: status.signal().map(signal_name) }
    }
}

/// 运行中的入口。它的通道关闭就是要求退出，监管者被强制结束时同样成立。
pub struct Worker {
    /// 只在监管循环里回收。
    child: Child,
    pub messages: ipc::Sender,
    status: Option<ExitStatus>,
    drained: bool,
    exited: Abort,
}

impl Worker {
    /// 标准输出和标准错误继承监管者的，日志写在一起。
    pub fn spawn(
        program: &Path,
        role: Role,
        args: &[String],
        desktop: bool,
        network: bool,
    ) -> io::Result<(Self, ipc::Receiver)> {
        let ((messages, receiver), channel) = ipc::pair()?;
        let mut command = Command::new(program);
        command.arg(role.name()).args(args).stdin(channel).env(ipc::ENV, "stdin").env("WATARU_SUPERVISED", "1");
        for (name, enabled) in [("WATARU_DESKTOP", desktop), ("WATARU_NETWORK", network)] {
            if enabled {
                command.env(name, "1")
            } else {
                command.env_remove(name)
            };
        }
        let child = command.spawn()?;
        Ok((Self { child, messages, status: None, drained: false, exited: Abort::new() }, receiver))
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    pub fn signal(&self, signal: Signal) {
        send_signal(&self.child, signal);
    }

    /// 进程退出时触发，早于通道读尽。
    pub fn exited(&self) -> Abort {
        self.exited.clone()
    }

    fn record_exit(&mut self, status: ExitStatus) {
        self.status = Some(status);
        self.exited.abort(Fault::aborted("入口已退出"));
    }

    /// 仅在本次检查回收了入口时返回 true，与 wait 共用一次退出通知。
    pub fn try_wait(&mut self) -> bool {
        if self.status.is_none()
            && let Some(status) = self.child.try_wait().expect("入口只在监管循环里回收")
        {
            self.record_exit(status);
            return true;
        }
        false
    }

    /// 等到进程退出。已经报告过退出之后一直等待。
    pub async fn wait(&mut self) {
        if self.status.is_some() {
            return std::future::pending().await;
        }
        let status = self.child.wait().await.expect("入口只在监管循环里回收");
        self.record_exit(status);
    }

    /// 通道已读尽。
    pub fn drained(&mut self) {
        self.drained = true;
    }

    /// 进程退出且通道读尽才算结束：入口最后发出的往往就是退出原因。
    pub fn finished(&self) -> Option<Exit> {
        self.status.filter(|_| self.drained).map(Exit::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exits_are_reported_by_code_or_signal_name() {
        let killed = Exit::from(ExitStatus::from_raw(libc::SIGKILL));
        assert_eq!((killed.code, killed.signal.as_deref()), (None, Some("SIGKILL")));
        let failed = Exit::from(ExitStatus::from_raw(3 << 8));
        assert_eq!((failed.code, failed.signal), (Some(3), None));
    }
}
