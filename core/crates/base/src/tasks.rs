//! 引擎的后台任务。
//!
//! 引擎运行在宿主的运行时里，停止后不能留下任务、监听或连接。会话和它派生的任务都登记在所属引擎的
//! 一组任务里，派生处不必知道自己属于哪个引擎。

use crate::{Abort, Fault, abort::AbortOnDrop, clock::within};
use std::time::Duration;
use tokio::{runtime::Handle, task_local};
use tokio_util::task::TaskTracker;

task_local! {
    static CURRENT: Tasks;
}

/// 一组任务。克隆指向同一组。
#[derive(Clone)]
pub struct Tasks {
    tracker: TaskTracker,
    stop: Abort,
    runtime: Handle,
}

impl Tasks {
    /// 任务都在当前运行时里执行。
    pub fn new() -> Self {
        Self { tracker: TaskTracker::new(), stop: Abort::new(), runtime: Handle::current() }
    }

    /// 派生一个任务，停止时直接丢弃。可以在运行时之外调用。
    pub fn spawn(&self, work: impl Future<Output = ()> + Send + 'static) {
        let stop = self.stop.clone();
        self.attend(async move { drop(stop.run(work).await) });
    }

    /// 派生一个负责收尾的任务。停止时不打断它，只等它自己结束。
    pub fn attend(&self, work: impl Future<Output = ()> + Send + 'static) {
        self.tracker.spawn_on(CURRENT.scope(self.clone(), work), &self.runtime);
    }

    /// 在本组的名下执行，期间派生的任务都属于本组。
    pub fn within<F: Future>(&self, work: F) -> impl Future<Output = F::Output> {
        CURRENT.scope(self.clone(), work)
    }

    /// 要求全部任务停止，不等它们结束。
    pub fn cancel(&self, reason: Fault) {
        self.stop.abort(reason);
        self.tracker.close();
    }

    /// 启动或停止到一半就被放弃时，不能留下任务。丢弃返回值即要求全部任务停止，已经交接时先解除。
    pub fn cancel_on_drop(&self, reason: Fault) -> AbortOnDrop {
        AbortOnDrop::new(self.stop.clone(), reason)
    }

    /// 要求全部任务停止，并等到它们释放资源，最多等 `limit`。返回是否已经全部结束。
    pub async fn finish(&self, reason: Fault, limit: Duration) -> bool {
        self.cancel(reason);
        within(limit, self.tracker.wait()).await.is_some()
    }
}

impl Default for Tasks {
    fn default() -> Self {
        Self::new()
    }
}

/// 当前任务所属的组。
pub fn current() -> Option<Tasks> {
    CURRENT.try_with(Tasks::clone).ok()
}

/// 在当前任务所属的组里派生，见 [`Tasks::spawn`]。不属于任何组时独立运行。
pub fn spawn(work: impl Future<Output = ()> + Send + 'static) {
    match current() {
        Some(tasks) => tasks.spawn(work),
        None => drop(tokio::spawn(work)),
    }
}

/// 同 [`spawn`]，但停止时由它自己收尾，见 [`Tasks::attend`]。
pub fn attend(work: impl Future<Output = ()> + Send + 'static) {
    match current() {
        Some(tasks) => tasks.attend(work),
        None => drop(tokio::spawn(work)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;

    /// 丢弃时记下自己。收尾工作就从这里派生。
    struct Session(Arc<Mutex<Vec<&'static str>>>, Arc<Notify>);

    impl Drop for Session {
        fn drop(&mut self) {
            let (seen, release) = (self.0.clone(), self.1.clone());
            seen.lock().unwrap().push("dropped");
            attend(async move {
                release.notified().await;
                seen.lock().unwrap().push("closed");
            });
        }
    }

    #[tokio::test]
    async fn stopping_drops_sessions_and_waits_for_their_farewell() {
        let (tasks, seen, release) = (Tasks::new(), Arc::default(), Arc::new(Notify::new()));
        let alive = Handle::current().metrics().num_alive_tasks();
        let session = Session(Arc::clone(&seen), release.clone());
        tasks.spawn(async move {
            let _session = session;
            // 会话派生的任务属于同一组。
            spawn(std::future::pending());
            std::future::pending().await
        });
        tokio::task::yield_now().await;
        let reason = || Fault::aborted("停止");
        // 收尾没有结束，如实报告还有剩余。
        assert!(!tasks.finish(reason(), Duration::from_millis(20)).await);
        assert_eq!(*seen.lock().unwrap(), ["dropped"]);
        release.notify_one();
        assert!(tasks.finish(reason(), Duration::from_secs(10)).await);
        assert_eq!(*seen.lock().unwrap(), ["dropped", "closed"]);
        assert_eq!(Handle::current().metrics().num_alive_tasks(), alive);
        // 停止之后派生的任务立即结束。
        tasks.spawn(std::future::pending());
        assert!(tasks.finish(reason(), Duration::from_secs(10)).await);
    }

    #[tokio::test]
    async fn work_outside_any_engine_still_runs() {
        let done = Arc::new(Notify::new());
        assert!(current().is_none());
        let signal = done.clone();
        spawn(async move { signal.notify_one() });
        done.notified().await;
    }
}
