//! 写给控制台的应答。
//!
//! 独立线程负责写标准输出。控制台暂时不读时只推迟新任务，不影响正在进行的取消和停止。

use serde_json::Value;
use std::{
    io::{self, Write},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::AcqRel},
        mpsc,
    },
    thread,
};
use tokio::sync::{Semaphore, watch};

/// 尚未写出的字节超过此值时推迟新任务。
const HIGH_WATER: usize = 64 * 1024;

#[derive(Clone)]
pub struct Output {
    lines: mpsc::Sender<Vec<u8>>,
    pending: Arc<AtomicUsize>,
    /// 当前积压；写入失败后变为 `None`。
    backlog: watch::Sender<Option<usize>>,
    /// 排空时一次只放行一个任务，避免积压的大应答同时涌入。
    turn: Arc<Semaphore>,
}

impl Output {
    pub fn start() -> Self {
        let (lines, queue) = mpsc::channel::<Vec<u8>>();
        let pending = Arc::new(AtomicUsize::new(0));
        let backlog = watch::channel(Some(0)).0;
        let (counter, state) = (pending.clone(), backlog.clone());
        let write = move || {
            let mut out = io::stdout().lock();
            for line in queue {
                if out.write_all(&line).and_then(|()| out.flush()).is_err() {
                    state.send_replace(None);
                    return;
                }
                state.send_replace(Some(counter.fetch_sub(line.len(), AcqRel) - line.len()));
            }
        };
        thread::Builder::new().name("output".into()).spawn(write).expect("无法启动输出线程");
        Self { lines, pending, backlog, turn: Arc::new(Semaphore::new(1)) }
    }

    pub fn send(&self, packet: &Value) {
        let mut line = serde_json::to_vec(packet).expect("应答都可序列化");
        line.push(b'\n');
        let queued = self.pending.fetch_add(line.len(), AcqRel) + line.len();
        self.backlog.send_if_modified(|backlog| backlog.as_mut().is_some_and(|backlog| *backlog < queued));
        self.backlog.send_modify(|backlog| *backlog = backlog.map(|_| queued));
        let _ = self.lines.send(line);
    }

    /// 等到积压回落。取消安全。
    pub async fn ready(&self) {
        let _turn = self.turn.acquire().await;
        let mut backlog = self.backlog.subscribe();
        let _ = backlog.wait_for(|backlog| backlog.is_none_or(|backlog| backlog <= HIGH_WATER)).await;
    }

    /// 控制台已关闭输出。
    pub async fn closed(&self) {
        let _ = self.backlog.subscribe().wait_for(Option::is_none).await;
    }

    /// 等到此前的应答全部写出，或输出已关闭。
    pub async fn flushed(&self) {
        let _ = self.backlog.subscribe().wait_for(|backlog| backlog.is_none_or(|backlog| backlog == 0)).await;
    }
}
