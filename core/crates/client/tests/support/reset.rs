//! 在同一次轮询中验证应用复位与交接的顺序。

use std::{os::fd::AsFd, sync::Mutex, time::Duration};
use tokio::net::TcpStream;
use wataru_base::sock;

/// 只让独立的 I/O 驱动确认复位已到，不取走错误，也不给入口分发就绪通知的机会。
pub fn reset_now(app: TcpStream, local: &TcpStream) -> impl Fn() + Send + Sync + 'static {
    let witness = local.as_fd().try_clone_to_owned().unwrap();
    let pair = Mutex::new(Some((app, witness)));
    move || {
        let (app, witness) = pair.lock().unwrap().take().unwrap();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async {
                let witness = TcpStream::from_std(witness.into()).unwrap();
                sock::reset(app, false);
                tokio::time::timeout(Duration::from_secs(10), sock::broken(&witness)).await.expect("未收到复位");
            });
        })
        .join()
        .unwrap();
    }
}
