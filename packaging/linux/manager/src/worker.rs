//! 组件进程：派生、日志、就绪信号与退出。

use crate::{
    cloudflared,
    command::spawn_failed,
    package::{Package, Role},
    settings::Settings,
    uu,
};
use rustix::process::{Pid, Signal, getpid, getppid, kill_process, set_parent_process_death_signal};
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    fs::File,
    io::Write,
    os::unix::process::ExitStatusExt,
    process::{ExitStatus, Stdio},
    time::Duration,
};
use tokio::{
    process::{Child, Command},
    select,
    sync::mpsc,
};
use wataru_base::{
    Result,
    clock::{iso_now, within},
};
use wataru_process::{
    files::{create_dir, open_log},
    ipc, signal_name,
};

/// 要求停止之后，超过此时长仍未退出则强制结束。
const GRACE: Duration = Duration::from_secs(7);

/// 组件的一次变化。
#[derive(Debug, PartialEq)]
pub enum Event {
    /// 出口已在实际绑定的地址上监听。
    Listening(Listening),
    /// 连接器已解析令牌并进入启动流程。
    Started,
    /// 连接器就绪接口的本机端口。
    Metrics(u16),
    /// 组件给出的失败原因。
    Refused(&'static str),
    Exited(Exit),
}

/// 实际绑定的地址，不是配置中的写法。
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Listening {
    pub host: String,
    pub port: u16,
}

/// 最近一次退出。`code` 与 `signal` 恰有一个为空。
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Exit {
    pub code: Option<i32>,
    pub signal: Option<String>,
    pub at: String,
}

/// 出口经父子通道报告的消息，只关心监听成功。
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Message {
    #[serde(rename_all = "camelCase")]
    Listening { bound_address: String, port: u16 },
}

/// 运行中的组件进程。
pub struct Worker {
    child: Child,
    log: File,
    events: mpsc::UnboundedReceiver<Event>,
    status: Option<ExitStatus>,
    /// 出口以通道断开作为监管者消失的信号，必须一直持有。
    _channel: Option<ipc::Sender>,
}

impl Worker {
    /// 必须在与监管者同寿命的主线程上调用，见 [`die_with`]。
    pub fn spawn(package: &Package, settings: &Settings, role: Role) -> Result<Self> {
        let log = open_log(&package.log(role))?;
        let (report, events) = mpsc::unbounded_channel();
        let mut command = match role {
            Role::Server => package.command(role, "wataru-server"),
            Role::Uu => uu::command(package, settings, "run"),
            Role::Cloudflare => cloudflared::command(package, settings),
        };
        command.stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log.try_clone()?).kill_on_drop(true);
        let mut channel = None;
        match role {
            Role::Server => {
                let ((sender, receiver), theirs) = ipc::pair()?;
                command.args(settings.server_args(package)).stdin(theirs).env(ipc::ENV, "stdin");
                tokio::spawn(listen(receiver, report.clone()));
                channel = Some(sender);
            }
            Role::Uu => die_with(getpid(), &mut command, Signal::TERM),
            Role::Cloudflare => {
                create_dir(&package.connector_home())?;
                die_with(getpid(), command.stderr(Stdio::piped()), Signal::TERM);
            }
        }
        let mut child = command.spawn().map_err(spawn_failed(&command))?;
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(cloudflared::follow(stderr, log.try_clone()?, report));
        }
        let mut worker = Self { child, log, events, status: None, _channel: channel };
        worker.note(format_args!("启动 pid={}", worker.pid().expect("刚派生的进程尚未回收")));
        Ok(worker)
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    /// 等待下一次变化。放弃等待不会丢失变化。
    ///
    /// 进程退出并且输出读尽之后才报告退出：最后几行往往就是退出原因。
    pub async fn next(&mut self) -> Event {
        loop {
            select! {
                biased;
                Some(event) = self.events.recv() => return event,
                status = self.child.wait(), if self.status.is_none() => {
                    self.status = Some(status.expect("组件只在这里回收"));
                }
                else => break,
            }
        }
        let status = self.status.expect("输出读尽之后才会到这里");
        let exit = Exit { code: status.code(), signal: status.signal().map(signal_name), at: iso_now() };
        let code = exit.code.map_or("null".to_owned(), |code| code.to_string());
        self.note(format_args!("退出 code={code} signal={}", exit.signal.as_deref().unwrap_or("null")));
        Event::Exited(exit)
    }

    /// 要求退出并等到进程回收、输出读尽。
    pub async fn stop(&mut self) -> Exit {
        self.signal(Signal::TERM);
        if let Some(exit) = within(GRACE, self.exited()).await {
            return exit;
        }
        self.kill();
        self.exited().await
    }

    pub fn kill(&self) {
        self.signal(Signal::KILL);
    }

    async fn exited(&mut self) -> Exit {
        loop {
            if let Event::Exited(exit) = self.next().await {
                return exit;
            }
        }
    }

    /// 已回收的进程没有 PID，信号不会误发给复用它的其他进程。
    fn signal(&self, signal: Signal) {
        if let Some(pid) = self.pid().and_then(|pid| Pid::from_raw(pid.cast_signed())) {
            let _ = kill_process(pid, signal);
        }
    }

    /// 组件同时在写这份日志，每行必须一次写完。
    fn note(&mut self, message: fmt::Arguments<'_>) {
        let _ = self.log.write_all(format!("{} [wataru] {message}\n", iso_now()).as_bytes());
    }
}

async fn listen(mut channel: ipc::Receiver, events: mpsc::UnboundedSender<Event>) {
    while let Some(Message::Listening { bound_address, port }) = channel.recv().await {
        let _ = events.send(Event::Listening(Listening { host: bound_address, port }));
    }
}

/// 监管者被强制结束时，要求常驻组件释放账号和连接器，直接终止一次性查询。
///
/// 内核按派生组件的线程而不是进程发出这个信号，因此只能从主线程派生。
pub fn die_with(manager: Pid, command: &mut Command, signal: Signal) {
    let bind = move || {
        // 执行组件之前，子进程仍沿用监管者的信号处理函数，信号会被它吞掉。
        // SAFETY: 只恢复默认处置，不安装处理函数。
        unsafe { libc::signal(libc::SIGTERM, libc::SIG_DFL) };
        set_parent_process_death_signal(Some(signal))?;
        if getppid() != Some(manager) {
            // 监管者已经先一步结束，不会再有信号，也没有人接收这里的错误。返回错误会使标准库中止子进程，
            // 把监管者内存中的凭据转储到磁盘。
            // SAFETY: 立即结束，不运行继承来的退出处理。
            unsafe { libc::_exit(1) };
        }
        Ok(())
    };
    // SAFETY: 闭包在派生后的子进程中、exec 之前运行，只发起系统调用，不分配内存也不取锁。
    unsafe { command.pre_exec(bind) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use tokio::signal::unix::{SignalKind, signal};

    #[test]
    fn exits_are_named_like_the_signals() {
        assert_eq!([libc::SIGKILL, libc::SIGTERM, 64].map(signal_name), ["SIGKILL", "SIGTERM", "SIG64"]);
    }

    /// 派生之后、执行之前监管者就可能消失，无论哪一刻都不能留下组件。
    #[tokio::test]
    async fn a_component_does_not_run_once_its_manager_is_gone() {
        let _handler = signal(SignalKind::terminate()).unwrap();
        let component = |manager| {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", "exit 7"]);
            die_with(manager, &mut command, Signal::TERM);
            command
        };
        assert_eq!(component(getpid()).status().await.unwrap().code(), Some(7));
        // 绑定之前已经消失：安静地结束。派生本身返回错误，就说明子进程曾试图报告。
        let gone = Pid::from_raw(i32::MAX).unwrap();
        assert_eq!(component(gone).status().await.unwrap().code(), Some(1));
        // 绑定之后才消失：信号在执行组件之前到达。
        let mut command = component(getpid());
        let signalled = || kill_process(getpid(), Signal::TERM).map_err(io::Error::from);
        // SAFETY: 闭包只发起系统调用。
        unsafe { command.pre_exec(signalled) };
        assert_eq!(command.status().await.unwrap().signal(), Some(libc::SIGTERM));
    }
}
