//! 写给控制台的应答。
//!
//! 独立线程负责写标准输出。控制台暂时不读时只推迟新任务，不影响正在进行的取消和停止。

use serde_json::Value;
use std::{
    io::{self, Write},
    sync::mpsc,
    thread,
};
use tokio::sync::{Semaphore, SemaphorePermit, watch};

/// 尚未写出的字节超过此值时推迟新任务。
const HIGH_WATER: usize = 64 * 1024;

pub struct Output {
    lines: mpsc::Sender<Vec<u8>>,
    /// 写入失败后为 `None`。入队和写完都原地更新，避免排空快照覆盖新应答。
    backlog: watch::Sender<Option<usize>>,
    /// 快照包含事件窗口和全部连接，排空时不能让积压的采样同时涌入。
    snapshots: Semaphore,
}

impl Output {
    fn channel() -> (Self, mpsc::Receiver<Vec<u8>>) {
        let (lines, queue) = mpsc::channel();
        let backlog = watch::channel(Some(0)).0;
        (Self { lines, backlog, snapshots: Semaphore::new(1) }, queue)
    }

    pub fn start() -> Self {
        let (output, queue) = Self::channel();
        let backlog = output.backlog.clone();
        let write = move || write_lines(queue, io::stdout().lock(), &backlog);
        thread::Builder::new().name("output".into()).spawn(write).expect("无法启动输出线程");
        output
    }

    pub fn send(&self, packet: &Value) {
        let mut line = serde_json::to_vec(packet).expect("应答都可序列化");
        line.push(b'\n');
        self.backlog.send_modify(|pending| *pending = pending.map(|size| size + line.len()));
        let _ = self.lines.send(line);
    }

    fn can_start(pending: &Option<usize>) -> bool {
        pending.is_none_or(|size| size <= HIGH_WATER)
    }

    /// 输出积压只延后开始，不让检查、登录等长任务独占应答通道。
    pub async fn ready(&self) {
        let _ = self.backlog.subscribe().wait_for(Self::can_start).await;
    }

    /// 正常时并行采样；排过队的快照持有名额直到应答入队。取消安全。
    pub async fn snapshot_turn(&self) -> Option<SemaphorePermit<'_>> {
        let turn = match self.snapshots.try_acquire() {
            Ok(_) if Self::can_start(&self.backlog.borrow()) => return None,
            Ok(turn) => turn,
            Err(_) => self.snapshots.acquire().await.expect("快照队列始终开放"),
        };
        self.ready().await;
        Some(turn)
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

fn write_lines(queue: impl IntoIterator<Item = Vec<u8>>, mut out: impl Write, backlog: &watch::Sender<Option<usize>>) {
    for line in queue {
        if out.write_all(&line).and_then(|()| out.flush()).is_err() {
            backlog.send_replace(None);
            return;
        }
        backlog.send_modify(|pending| *pending = pending.map(|size| size - line.len()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        pin::{Pin, pin},
        task::{Context, Poll, Waker},
    };

    fn poll<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
        future.poll(&mut Context::from_waker(Waker::noop()))
    }

    #[tokio::test]
    async fn flushing_includes_replies_queued_while_writing() {
        let (output, queue) = Output::channel();
        output.send(&Value::from("first"));
        let first = queue.try_recv().unwrap();
        output.send(&Value::from("last"));
        let mut flushed = pin!(output.flushed());
        assert!(poll(flushed.as_mut()).is_pending());
        write_lines([first], io::sink(), &output.backlog);
        assert!(poll(flushed.as_mut()).is_pending(), "最后一条应答尚未写出");
        let mut bytes = vec![];
        write_lines(queue.try_iter(), &mut bytes, &output.backlog);
        assert_eq!(bytes, b"\"last\"\n");
        assert!(poll(flushed.as_mut()).is_ready());
    }

    #[tokio::test]
    async fn only_deferred_snapshots_wait_for_the_previous_reply() {
        let (output, queue) = Output::channel();
        let _ordinary = output.snapshot_turn().await;
        assert!(poll(pin!(output.snapshot_turn())).is_ready());
        let large = Value::from("x".repeat(HIGH_WATER));
        output.send(&large);
        let mut first = pin!(output.snapshot_turn());
        let mut second = pin!(output.snapshot_turn());
        let mut third = pin!(output.snapshot_turn());
        let mut other = pin!(output.ready());
        assert!(poll(first.as_mut()).is_pending());
        assert!(poll(second.as_mut()).is_pending());
        assert!(poll(third.as_mut()).is_pending());
        assert!(poll(other.as_mut()).is_pending());
        write_lines(queue.try_iter(), io::sink(), &output.backlog);
        let turn = first.await;
        assert!(poll(other.as_mut()).is_ready(), "其他任务只等积压回落");
        assert!(poll(second.as_mut()).is_pending(), "首个等待者还没有交付应答");
        output.send(&large);
        drop(turn);
        assert!(poll(second.as_mut()).is_pending(), "大应答使积压再次超过水位");
        write_lines(queue.try_iter(), io::sink(), &output.backlog);
        let turn = second.await;
        assert!(poll(third.as_mut()).is_pending(), "第二个等待者也要等到应答入队");
        output.send(&Value::from("small"));
        drop(turn);
        assert!(poll(third.as_mut()).is_ready());
    }
}
