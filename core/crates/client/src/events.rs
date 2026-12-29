//! 发给监管者的事件。
//!
//! 事件只用于展示和归因，不能影响代理：通道拥塞时丢弃新事件，恢复后补记丢失的条数。

use serde_json::{Map, Value, json};
use std::sync::{Arc, Mutex};
use tokio::runtime::Handle;
use wataru_base::ipc::Sender;

pub type Event = Map<String, Value>;

/// 用对象字面量构造事件，值为 `null` 的字段视为没有。
pub(crate) fn event(value: Value) -> Event {
    let Value::Object(mut fields) = value else { unreachable!("事件是对象") };
    fields.retain(|_, value| !value.is_null());
    fields
}

#[derive(Clone)]
pub struct Publisher {
    sender: Sender,
    /// 日志线程也会发布事件，它不在运行时之内。
    runtime: Handle,
    /// 拥塞期间丢弃的条数，未拥塞时为 `None`。
    skipped: Arc<Mutex<Option<u64>>>,
}

impl Publisher {
    /// 须在运行时之内调用。
    pub fn new(sender: Sender) -> Self {
        Self { sender, runtime: Handle::current(), skipped: Arc::default() }
    }

    pub fn publish(&self, event: Event) {
        let mut skipped = self.skipped.lock().expect("事件状态锁");
        if let Some(count) = &mut *skipped {
            *count += 1;
            return;
        }
        if self.enqueue(event) {
            *skipped = Some(0);
            drop(skipped);
            let this = self.clone();
            self.runtime.spawn(async move { this.recover().await });
        }
    }

    /// 只入队，不等待写出。返回是否需要暂停后续事件。
    fn enqueue(&self, event: Event) -> bool {
        self.sender.send(&json!({"type": "event", "event": event}));
        self.sender.congested()
    }

    async fn recover(self) {
        loop {
            self.sender.flushed().await;
            // 恢复与补记必须一起完成，否则新一轮拥塞会把整份缺口当作一条丢弃。
            let mut skipped = self.skipped.lock().expect("事件状态锁");
            let count = skipped.take().expect("仅在拥塞时等待恢复");
            if count == 0 {
                return;
            }
            let gap = event(json!({
                "source": "client", "level": "WARN", "kind": "event.gap",
                "message": "部分事件记录缺失", "count": count,
            }));
            if !self.enqueue(gap) {
                return;
            }
            *skipped = Some(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        os::unix::net::UnixStream,
        thread,
    };
    use wataru_base::ipc::{adopt, pair};

    #[tokio::test]
    async fn repeated_congestion_reports_each_gap_before_later_events() {
        let ((sender, _receiver), peer) = pair().unwrap();
        let (_reverse, mut events) = adopt(peer).unwrap();
        let publisher = Publisher::new(sender);
        let mut next = async || events.recv::<Value>().await.unwrap()["event"].take();
        for (kind, dropped) in [("first", 2), ("second", 3)] {
            publisher.publish(event(json!({"kind": kind, "message": "x".repeat(256 * 1024)})));
            for _ in 0..dropped {
                publisher.publish(event(json!({"kind": "dropped"})));
            }
            assert_eq!(next().await["kind"], kind);
            let gap = next().await;
            assert_eq!(gap["kind"], "event.gap");
            assert_eq!(gap["count"], dropped);
        }
    }

    /// 日志恢复的事件由日志线程发布，此时通道可能正好拥塞。
    #[tokio::test]
    async fn a_congested_channel_loses_events_but_never_the_count() {
        const TOTAL: u64 = 2000;
        let ((sender, _receiver), peer) = pair().unwrap();
        let publisher = Publisher::new(sender);
        let flood = move || {
            for _ in 0..TOTAL {
                publisher.publish(event(json!({"kind": "test", "message": "x".repeat(200)})));
            }
        };
        thread::spawn(flood).join().expect("发布事件不得失败");
        // 监管者恢复读取之后，补记丢失的条数。
        let peer = BufReader::new(UnixStream::from(peer));
        let read = move || {
            let mut delivered = 0;
            for line in peer.lines() {
                let message: Value = serde_json::from_str(&line.unwrap()).unwrap();
                match message["event"]["kind"].as_str() {
                    Some("event.gap") => return (delivered, message["event"]["count"].as_u64().unwrap()),
                    _ => delivered += 1,
                }
            }
            panic!("没有补记丢失的事件")
        };
        let (delivered, lost) = tokio::task::spawn_blocking(read).await.unwrap();
        assert!(delivered > 0 && lost > 0);
        assert_eq!(delivered + lost, TOTAL);
    }
}
