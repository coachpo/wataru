//! 用户态协议栈。只处理交给它的接口描述符，从不打开设备或更改路由。

mod activity;
mod events;
mod flows;
mod packet;
mod policy;
mod session;

use crate::engine::{Config, Engine};
use policy::{Interfaces, Policy};
use rustix::process::{Pid, getppid};
use std::{
    io::{self, BufReader, Write},
    os::fd::AsFd,
    path::PathBuf,
    process::exit,
};
use tokio::{
    runtime::Builder,
    signal::unix::{SignalKind, signal},
    time::{Duration, timeout},
};
use wataru_base::sock::raise_file_limit;

fn invalid() -> io::Error {
    io::Error::other("invalid local tunnel session")
}

/// 服务一次接管，直到控制台离开、租约过期或收到停止信号。
pub fn main() -> ! {
    end_on_panic();
    raise_file_limit();
    let session = Builder::new_current_thread().enable_all().build().and_then(|runtime| runtime.block_on(run()));
    match session {
        Ok(()) => exit(0),
        Err(_) => fail(),
    }
}

/// 任何一个线程或任务出现意外，都结束整个会话。原因可能含有目标或路径，不输出。
fn end_on_panic() {
    std::panic::set_hook(Box::new(|_| fail()));
}

fn fail() -> ! {
    let _ = writeln!(io::stderr(), "local-tun: session unavailable");
    exit(1);
}

async fn run() -> io::Result<()> {
    let owner = getppid().filter(|pid| *pid != Pid::INIT).ok_or_else(invalid)?;
    let mut stop = signal(SignalKind::terminate())?;
    let path = std::env::var_os("WATARU_LOCAL_TUN_CONFIG_PATH").ok_or_else(invalid)?;
    let file = session::private_file(&PathBuf::from(path))?;
    let mut config: Config = serde_json::from_reader(BufReader::new(file))?;
    let mut session = session::Session::open(owner, config.lease_path.take())?;
    let interfaces = Interfaces::new(&config);
    let device = packet::Device::new(io::stdin().as_fd().try_clone_to_owned()?)?;
    let (events, writer) = events::Events::open(config.activity)?;
    let reports = events.clone();
    let (engine, thread) = Engine::start(config, move |event| reports.report(&event))?;
    let mut writing = None;
    let result = tokio::select! {
        _ = stop.recv() => Ok(()),
        r = async {
            let policy = Policy::new(engine, interfaces, events);
            let startup = async {
                timeout(Duration::from_secs(10), thread.ready).await.map_err(|_| invalid())?.map_err(|_| invalid())?;
                packet::build()
            };
            let (stack, runner, dns, tcp) = session.prepare(startup).await?;
            io::stdout().write_all(b"{\"ready\":true}\n")?;
            // 就绪标志必须是第一行，此后才开始输出事件。
            writing = Some(tokio::spawn(writer));
            tokio::select! {
                error = session.expired() => Err(error),
                r = runner => r,
                r = device.serve(stack, tcp, dns, policy) => r,
            }
        } => r,
    };

    // 引擎的句柄已随上面的任务丢弃，它的线程随即结束，并终止归属查询助手。
    let _ = timeout(Duration::from_secs(1), thread.stopped).await;
    if let Some(writing) = writing {
        let _ = timeout(Duration::from_millis(100), writing).await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::process::Command;

    /// 引擎线程出现意外，等同于会话失败：立即以 1 退出，标准错误只有固定的一句。
    #[test]
    fn a_failure_inside_the_engine_ends_the_session_without_details() {
        const NAME: &str = "stack::tests::a_failure_inside_the_engine_ends_the_session_without_details";
        const INNER: &str = "WATARU_TEST_INNER";
        if std::env::var_os(INNER).is_some() {
            end_on_panic();
            let config = json!({ "entries": [], "defaultEntry": "reject", "networks": ["192.0.2.0/24"] });
            let config = serde_json::from_value(config).unwrap();
            let runtime = Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async {
                let (engine, thread) = Engine::start(config, |event| panic!("private {event}")).unwrap();
                thread.ready.await.unwrap();
                engine.tcp("192.0.2.1:52000".parse().unwrap(), "192.0.2.2:443".parse().unwrap()).await;
            });
            exit(0);
        }
        let inner = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture"])
            .env(INNER, "1")
            .output()
            .unwrap();
        assert_eq!(inner.status.code(), Some(1));
        assert_eq!(String::from_utf8(inner.stderr).unwrap(), "local-tun: session unavailable\n");
    }
}
