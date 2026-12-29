//! 线路租约：谁还在使用一条线路。
//!
//! 快照和经线路建立的连接各持有一份。配置变化后，旧线路上的连接仍要正常结束，因此宿主不能随快照一起停止
//! 传输组件，要等到最后一份租约释放。

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};

/// 一条线路的标识：线路 ID，以及宿主给这组参数编的号。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LineID {
    pub route_id: String,
    /// 见 [`RouteStatus::line`](wataru_config::RouteStatus::line)。
    pub number: u64,
}

/// 线路不再被使用时的通知。可能在任何任务里执行，不能阻塞。
pub type Released = Arc<dyn Fn(&LineID) + Send + Sync>;

/// 使用一条线路的凭证。
pub struct Lease {
    id: LineID,
    released: Released,
}

impl Drop for Lease {
    fn drop(&mut self) {
        (self.released)(&self.id);
    }
}

/// 全部线路的租约。同一条线路先后出现在几份快照中时共用一份。
pub(crate) struct Leases {
    released: Released,
    known: Mutex<HashMap<LineID, Weak<Lease>>>,
}

impl Leases {
    pub fn new(released: Released) -> Self {
        Self { released, known: Mutex::default() }
    }

    pub fn take(&self, id: LineID) -> Arc<Lease> {
        let mut known = self.known.lock().expect("线路租约锁");
        known.retain(|_, lease| lease.strong_count() > 0);
        if let Some(lease) = known.get(&id).and_then(Weak::upgrade) {
            return lease;
        }
        let lease = Arc::new(Lease { id: id.clone(), released: self.released.clone() });
        known.insert(id, Arc::downgrade(&lease));
        lease
    }

    /// 仍在使用的线路。
    pub fn active(&self) -> Vec<LineID> {
        let known = self.known.lock().expect("线路租约锁");
        known.iter().filter(|(_, lease)| lease.strong_count() > 0).map(|(id, _)| id.clone()).collect()
    }
}
