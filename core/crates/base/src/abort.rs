//! 带原因的取消信号。
//!
//! 建链的取消原因决定日志、错误码和是否换线：应用离开、期限到、网络变更不能混为一谈。
//! 被取消的 future 直接丢弃；需要收尾的资源（TLS 通道、子进程）在各自的 `Drop` 中处理。

use crate::fault::{Fault, Result};
use pin_project_lite::pin_project;
use std::{
    fmt,
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll, ready},
};
use tokio_util::sync::{CancellationToken, WaitForCancellationFuture};

/// 克隆共享同一状态。`child` 和 `any` 得到的信号随任一来源取消，自身也可单独取消。
#[derive(Clone)]
pub struct Abort {
    /// 最后一项是自己的来源，`abort` 只作用于它。
    sources: Vec<Arc<Source>>,
}

struct Source {
    token: CancellationToken,
    reason: Mutex<Option<(u64, Fault)>>,
}

impl Default for Abort {
    fn default() -> Self {
        Self::new()
    }
}

impl Abort {
    pub fn new() -> Self {
        Self::any(&[])
    }

    pub fn child(&self) -> Self {
        Self::any(std::slice::from_ref(self))
    }

    pub fn any(parents: &[Abort]) -> Self {
        let mut sources: Vec<Arc<Source>> = Vec::new();
        for source in parents.iter().flat_map(|parent| &parent.sources) {
            if !sources.iter().any(|known| Arc::ptr_eq(known, source)) {
                sources.push(source.clone());
            }
        }
        sources.push(Arc::new(Source { token: CancellationToken::new(), reason: Mutex::new(None) }));
        Self { sources }
    }

    /// 只有第一次取消的原因有效。来源已经取消时，不再改写观察到的原因。
    pub fn abort(&self, reason: Fault) {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        if self.is_aborted() {
            return;
        }
        let own = self.sources.last().expect("信号总有自己的来源");
        // 序号只区分先后；在来源锁内取号并发布原因，唤醒顺序不影响结果。
        own.reason.lock().expect("取消原因锁").get_or_insert_with(|| (NEXT.fetch_add(1, Ordering::Relaxed), reason));
        own.token.cancel();
    }

    pub fn is_aborted(&self) -> bool {
        self.sources.iter().any(|source| source.reason.lock().expect("取消原因锁").is_some())
    }

    pub fn reason(&self) -> Option<Fault> {
        // 首次发现取消时，已经扫过的来源也可能刚好先取消了，须从头比较。
        if !self.is_aborted() {
            return None;
        }
        self.sources
            .iter()
            .filter_map(|source| source.reason.lock().expect("取消原因锁").clone())
            .min_by_key(|(order, _)| *order)
            .map(|(_, reason)| reason)
    }

    pub fn check(&self) -> Result<()> {
        self.reason().map_or(Ok(()), Err)
    }

    /// 等到取消并返回原因。
    pub fn aborted(&self) -> Aborted<'_> {
        let waits = self.sources.iter().map(|source| Box::pin(source.token.cancelled())).collect();
        Aborted { signal: self, waits }
    }

    /// 运行到完成或取消。两者同时就绪时以取消为准，已完成的结果随 future 一起丢弃。
    pub fn run<F: Future>(&self, work: F) -> Run<'_, F> {
        Run { work, aborted: self.aborted() }
    }

    /// 同 `run`，并展开内层结果。
    pub fn attempt<T, F: Future<Output = Result<T>>>(&self, work: F) -> Attempt<'_, F> {
        Attempt { run: self.run(work) }
    }
}

/// [`Abort::aborted`] 返回的 future。
pub struct Aborted<'a> {
    signal: &'a Abort,
    waits: Vec<Pin<Box<WaitForCancellationFuture<'a>>>>,
}

impl Future for Aborted<'_> {
    type Output = Fault;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Fault> {
        if self.waits.iter_mut().any(|wait| wait.as_mut().poll(cx).is_ready()) {
            return Poll::Ready(self.signal.reason().expect("已取消的来源必有原因"));
        }
        Poll::Pending
    }
}

// 这两层包装就地保存工作本体。写成 `async fn` 会把按值传入的 future 存两份，建链要套好几层，
// 体积逐层翻倍后既占内存又容易撑满线程栈。
pin_project! {
    /// [`Abort::run`] 返回的 future。
    pub struct Run<'a, F> {
        #[pin]
        work: F,
        aborted: Aborted<'a>,
    }
}

impl<F: Future> Future for Run<'_, F> {
    type Output = Result<F::Output>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        let signal = this.aborted.signal;
        if let Poll::Ready(reason) = Pin::new(this.aborted).poll(cx) {
            return Poll::Ready(Err(reason));
        }
        let result = ready!(this.work.poll(cx));
        // 工作本身也可能在这次 poll 中触发取消，交接前以已发布的原因为准。
        Poll::Ready(signal.check().map(|()| result))
    }
}

pin_project! {
    /// [`Abort::attempt`] 返回的 future。
    pub struct Attempt<'a, F> {
        #[pin]
        run: Run<'a, F>,
    }
}

impl<T, F: Future<Output = Result<T>>> Future for Attempt<'_, F> {
    type Output = Result<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.project().run.poll(cx).map(Result::flatten)
    }
}

impl fmt::Debug for Abort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Abort").field("reason", &self.reason()).finish()
    }
}

/// 离开作用域即取消，用来约束只在本次调用期间有效的后台工作。
pub struct AbortOnDrop {
    signal: Abort,
    reason: Option<Fault>,
}

impl AbortOnDrop {
    pub fn new(signal: Abort, reason: Fault) -> Self {
        Self { signal, reason: Some(reason) }
    }

    /// 工作已交接，离开时不再取消。
    pub fn release(mut self) {
        self.reason = None;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(reason) = self.reason.take() {
            self.signal.abort(reason);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reports_the_source_that_fired_first() {
        let epoch = Abort::new();
        let lifetime = Abort::new();
        let both = Abort::any(&[epoch.clone(), lifetime.clone()]);
        assert!(both.check().is_ok());
        lifetime.abort(Fault::aborted("应用离开"));
        both.abort(Fault::timed_out("到期"));
        assert_eq!(both.aborted().await.code(), "ABORT_ERR");
        assert!(!epoch.is_aborted());
        epoch.abort(Fault::new("ERR_DNS_CHANGED", "网络变更"));
        assert_eq!(both.reason(), lifetime.reason());
        assert_eq!(Abort::any(&[epoch, lifetime.clone()]).aborted().await, lifetime.aborted().await);
    }

    #[tokio::test]
    async fn cancellation_wins_over_a_ready_result() {
        let signal = Abort::new();
        let child = signal.child();
        signal.abort(Fault::aborted("先取消"));
        assert_eq!(child.run(async { 1 }).await.unwrap_err().code(), "ABORT_ERR");
    }

    #[tokio::test]
    async fn cancellation_during_the_final_poll_discards_the_result() {
        let parent = Abort::new();
        let child = parent.child();
        let released = Abort::new();
        let cancelled = Fault::aborted("调用方已离开");
        let work = async {
            parent.abort(cancelled.clone());
            AbortOnDrop::new(released.clone(), Fault::aborted("结果已释放"))
        };
        assert_eq!(child.run(work).await.err(), Some(cancelled));
        assert!(released.is_aborted());
    }

    #[tokio::test]
    async fn a_child_does_not_cancel_its_parent() {
        let signal = Abort::new();
        let guard = AbortOnDrop::new(signal.child(), Fault::aborted("离开"));
        let child = guard.signal.clone();
        drop(guard);
        assert!(child.is_aborted());
        assert!(!signal.is_aborted());
        signal.abort(Fault::timed_out("到期"));
        assert_eq!(child.check(), Err(Fault::aborted("离开")));
    }
}
