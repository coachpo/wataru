//! 不传播关闭的 TCP 映射：一端的 FIN 或复位不会到达另一端，撤销只能依靠隧道自己的通知。

use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        TcpListener, TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    task::JoinHandle,
};

#[derive(Default)]
struct Shared {
    connections: AtomicUsize,
    hidden: AtomicUsize,
    swallowing: AtomicBool,
    lost: AtomicUsize,
}

pub struct Mapping {
    pub port: u16,
    shared: Arc<Shared>,
    task: JoinHandle<()>,
}

impl Mapping {
    pub async fn start(target: u16) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let shared = Arc::new(Shared::default());
        let state = shared.clone();
        let task = tokio::spawn(async move {
            loop {
                let near = listener.accept().await.unwrap().0;
                let far = TcpStream::connect(("127.0.0.1", target)).await.unwrap();
                state.connections.fetch_add(1, Relaxed);
                let ((near, to_near), (far, to_far)) = (near.into_split(), far.into_split());
                let state = state.clone();
                tokio::spawn(async move {
                    tokio::join!(copy(near, to_far, None, &state), copy(far, to_near, Some(&state.swallowing), &state));
                    state.connections.fetch_sub(1, Relaxed);
                });
            }
        });
        Self { port, shared, task }
    }

    /// 从现在起丢弃目标一侧发回的字节。
    pub fn swallow_replies(&self) {
        self.shared.swallowing.store(true, Relaxed);
    }

    /// 至今丢弃的字节数。
    pub fn lost(&self) -> usize {
        self.shared.lost.load(Relaxed)
    }

    /// 两端都关闭之前，连接一直算在内。
    pub fn connections(&self) -> usize {
        self.shared.connections.load(Relaxed)
    }

    /// 没有传给另一端的关闭次数。
    pub fn hidden(&self) -> usize {
        self.shared.hidden.load(Relaxed)
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// 转发一个方向，读到结束后继续占着写端，不关闭它。写端已经失效时只读不写。
async fn copy(mut from: OwnedReadHalf, mut to: OwnedWriteHalf, swallow: Option<&AtomicBool>, shared: &Shared) {
    let mut buffer = vec![0; 16 * 1024];
    let mut broken = false;
    while let Ok(count @ 1..) = from.read(&mut buffer).await {
        if swallow.is_some_and(|swallow| swallow.load(Relaxed)) {
            shared.lost.fetch_add(count, Relaxed);
        } else if !broken {
            let written: io::Result<()> = to.write_all(&buffer[..count]).await;
            broken = written.is_err();
        }
    }
    shared.hidden.fetch_add(1, Relaxed);
    // 另一端也要自行关闭，写端在两个方向都结束后才丢弃。
    while shared.hidden.load(Relaxed) < 2 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    drop(to);
}
