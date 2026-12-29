//! 引擎对外发布的记录：业务流的开始与结束、失败和检查结果。
//!
//! 记录只用于展示和归因，不能影响转发。订阅者读得太慢时丢弃最早的，并告知丢了多少条。

use serde_json::{Map, Value};
use tokio::sync::broadcast::{self, error::RecvError};

/// 一条记录。字段名与控制台的事件一致。
pub type Event = Map<String, Value>;

/// 每个订阅者最多积压的条数。
const BACKLOG: usize = 4096;

/// 用对象字面量构造记录，值为 `null` 的字段视为没有。
pub fn event(value: Value) -> Event {
    let Value::Object(mut fields) = value else { unreachable!("记录是对象") };
    fields.retain(|_, value| !value.is_null());
    fields
}

/// 发布的一端。没有订阅者时直接丢弃。
#[derive(Clone)]
pub struct Publisher(broadcast::Sender<Event>);

impl Default for Publisher {
    fn default() -> Self {
        Self(broadcast::Sender::new(BACKLOG))
    }
}

impl Publisher {
    pub fn publish(&self, event: Event) {
        let _ = self.0.send(event);
    }

    /// 从此刻起的全部记录。
    pub fn subscribe(&self) -> Subscription {
        Subscription(self.0.subscribe())
    }
}

/// 订阅者收到的一项。
#[derive(Clone, Debug, PartialEq)]
pub enum Notice {
    Event(Event),
    /// 读得太慢，期间跳过的条数。
    Skipped(u64),
}

pub struct Subscription(broadcast::Receiver<Event>);

impl Subscription {
    /// 引擎已释放时返回 `None`。取消安全。
    pub async fn next(&mut self) -> Option<Notice> {
        match self.0.recv().await {
            Ok(event) => Some(Notice::Event(event)),
            Err(RecvError::Lagged(count)) => Some(Notice::Skipped(count)),
            Err(RecvError::Closed) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn slow_subscribers_learn_how_much_they_missed() {
        let publisher = Publisher::default();
        publisher.publish(event(json!({"kind": "before"})));
        let mut subscription = publisher.subscribe();
        for index in 0..BACKLOG + 3 {
            publisher.publish(event(json!({"index": index, "absent": null})));
        }
        assert_eq!(subscription.next().await, Some(Notice::Skipped(3)));
        assert_eq!(subscription.next().await, Some(Notice::Event(event(json!({"index": 3})))));
        let mut rest = 0;
        drop(publisher);
        while subscription.next().await.is_some() {
            rest += 1;
        }
        assert_eq!(rest, BACKLOG - 1);
    }
}
