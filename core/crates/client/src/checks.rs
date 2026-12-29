//! 链路检查与它经过的本机连接之间的对应关系。
//!
//! 检查像普通应用一样连接本地入口。检查侧在连接前登记自己的四元组，入口接入时按四元组认出它，
//! 不必等待首字节，也不影响普通业务。检查只推进自己的进度，不进入业务统计。

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex, OnceLock},
};
use tokio::sync::watch;
use wataru_base::{Abort, Fault, clock::Tick, fault::Text};
use wataru_tunnel::{Channel, link};

/// 接入侧报告的一步进度。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Progress {
    /// 等待组件和实际拨号时可能使用不同代次。更新路径本身不产生新的阶段。
    Route {
        route_id: Option<String>,
        component_generation: Option<u64>,
    },
    Stage(&'static str),
    /// `result` 是出口返回的 RESULT 状态。
    Failed {
        stage: Text,
        code: String,
        result: Option<u8>,
    },
    /// 固定 TCP 检查只等目标接通，不收发应用数据。
    Connected,
}

/// 检查侧接收进度的方式。
type Observer = Box<dyn Fn(Progress) + Send + Sync>;

/// 一项进行中的检查，由检查侧和接入侧共同持有。
pub struct Check {
    observer: Observer,
    /// 检查结束时中止仍未收尾的接入侧会话。
    signal: Abort,
    deadline: Tick,
    /// 每项只交接一次。直连随会话释放，只有隧道还需要等独立的 TLS 驱动。
    upstream: OnceLock<Option<link::Observer>>,
    finished: watch::Sender<bool>,
}

impl Check {
    /// 检查和接入分属两个任务。不能等检查侧重新获得调度后才发现分项已经到期。
    pub(crate) fn pending(&self, deadline: Tick) -> (Abort, Tick) {
        (self.signal.child(), self.deadline.min(deadline))
    }

    /// 同步交给检查侧。返回之后发生的断开、取消和采样，都晚于这一步。
    pub(crate) fn report(&self, progress: Progress) {
        (self.observer)(progress);
    }

    /// 在报告接通之前登记本项专属的上游。
    pub(crate) fn hand_over(&self, channel: &Channel) {
        self.upstream.get_or_init(|| match channel {
            Channel::Tunnel(tunnel) => Some(tunnel.observer()),
            Channel::Tcp(_) => None,
        });
    }

    /// 运行接入侧会话，等本地连接和专属隧道都释放后才通知检查侧。
    pub async fn supervise(&self, session: impl Future<Output = ()>) {
        let outcome = self.signal.run(session).await;
        if let Some(Some(tunnel)) = self.upstream.get() {
            // 双向 END 后丢弃会话只会让驱动继续等待 TLS 关闭，检查撤销时不能等满存活期限。
            if let Err(reason) = outcome {
                tunnel.destroy(reason);
            }
            tunnel.closed().await;
        }
        self.finished.send_replace(true);
    }
}

type Key = (SocketAddr, SocketAddr);
/// 检查本身，以及接入时用来通知检查侧的开关。
type Waiting = HashMap<Key, (Arc<Check>, watch::Sender<bool>)>;

/// 等待接入的检查。键为（检查侧地址，入口地址）。
#[derive(Clone, Default)]
pub struct Checks(Arc<Mutex<Waiting>>);

/// 检查侧持有的登记。丢弃时撤销登记并中止接入侧会话。
pub struct Registration {
    checks: Checks,
    key: Key,
    check: Arc<Check>,
    claimed: watch::Receiver<bool>,
}

fn canonical(address: SocketAddr) -> SocketAddr {
    SocketAddr::new(address.ip().to_canonical(), address.port())
}

impl Checks {
    /// 登记一条即将发起的连接。`local` 必须已经绑定。`observer` 在接入侧的任务里执行，不能阻塞。
    /// 接入随分项的 `signal` 取消，不必等待登记释放；迟到的连接仍可认领，但不会启动会话。
    pub fn register(
        &self,
        local: SocketAddr,
        entry: SocketAddr,
        signal: &Abort,
        deadline: Tick,
        observer: impl Fn(Progress) + Send + Sync + 'static,
    ) -> Registration {
        let check = Arc::new(Check {
            observer: Box::new(observer),
            signal: signal.child(),
            deadline,
            upstream: OnceLock::new(),
            finished: watch::channel(false).0,
        });
        let key = (canonical(local), canonical(entry));
        let (claim, claimed) = watch::channel(false);
        self.0.lock().expect("检查登记锁").insert(key, (check.clone(), claim));
        Registration { checks: self.clone(), key, check, claimed }
    }

    /// 接入侧按四元组认领检查。普通业务返回 `None`。
    pub fn claim(&self, peer: SocketAddr, entry: SocketAddr) -> Option<Arc<Check>> {
        let mut waiting = self.0.lock().expect("检查登记锁");
        if waiting.is_empty() {
            return None;
        }
        let (check, claim) = waiting.remove(&(canonical(peer), canonical(entry)))?;
        claim.send_replace(true);
        Some(check)
    }
}

impl Registration {
    /// 等到入口接入这条连接。
    pub async fn claimed(&mut self) {
        let _ = self.claimed.wait_for(|claimed| *claimed).await;
    }

    /// 是否已经交接过上游。目标 TLS 或 HTTP 失败时，出口可能仍占着名额。
    pub fn handed_over(&self) -> bool {
        self.check.upstream.get().is_some()
    }

    /// 立即中止接入侧会话。
    pub fn abort(&self) {
        self.check.signal.abort(Fault::aborted("检查已结束"));
    }

    /// 等到接入侧会话结束并释放隧道。
    pub async fn finished(&self) {
        let _ = self.check.finished.subscribe().wait_for(|finished| *finished).await;
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.checks.0.lock().expect("检查登记锁").remove(&self.key);
        self.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(text: &str) -> SocketAddr {
        text.parse().unwrap()
    }

    #[tokio::test]
    async fn only_the_registered_connection_is_claimed_once() {
        let checks = Checks::default();
        let (local, entry) = (address("127.0.0.1:50000"), address("127.0.0.1:57724"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let signal = Abort::new();
        let mut registration =
            checks.register(local, entry, &signal, Tick::now(), move |step| log.lock().unwrap().push(step));
        assert!(checks.claim(address("127.0.0.1:50001"), entry).is_none());
        // 双栈监听看到的是映射地址。
        let check = checks.claim(address("[::ffff:127.0.0.1]:50000"), address("[::ffff:127.0.0.1]:57724")).unwrap();
        registration.claimed().await;
        assert!(checks.claim(local, entry).is_none());
        check.report(Progress::Stage("AUTH"));
        assert_eq!(*seen.lock().unwrap(), [Progress::Stage("AUTH")]);
        assert!(!registration.handed_over());
        drop(registration);
        assert!(check.signal.is_aborted());
        assert!(!signal.is_aborted());
    }

    #[tokio::test]
    async fn an_unclaimed_registration_leaves_nothing_behind() {
        let checks = Checks::default();
        let (local, entry) = (address("127.0.0.1:50000"), address("127.0.0.1:57724"));
        drop(checks.register(local, entry, &Abort::new(), Tick::now(), |_| {}));
        assert!(checks.claim(local, entry).is_none());
    }
}
