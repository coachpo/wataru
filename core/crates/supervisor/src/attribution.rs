//! 外层归因：线路组件造成的连接失败记到对应线路上，而不是记成出口故障。

use crate::{
    messages::{FromWorker, Report},
    supervisor::Event,
};
use serde_json::Value;
use std::collections::HashMap;
use tokio::{select, sync::mpsc};
use wataru_base::{Abort, ipc};
use wataru_transports::Pool;

/// 依次读出入口的消息，归因后交给监管循环，直到通道关闭。
pub async fn relay(mut messages: ipc::Receiver, mut attribution: Option<Attribution>, events: mpsc::Sender<Event>) {
    while let Some(message) = messages.recv().await {
        let message = match &mut attribution {
            Some(attribution) => attribution.apply(message).await,
            None => message,
        };
        let _ = events.send(Event::Worker(message)).await;
    }
    let _ = events.send(Event::Drained).await;
}

/// 一代入口的归因状态。
pub struct Attribution {
    pool: Pool,
    /// 链路检查始终经过的所选线路。
    route_id: String,
    /// 进行中的检查里已经结束的分项。每个分项只在结束时归因一次，线路此后的变化不能改写它的结论。
    finished: HashMap<String, Vec<Value>>,
    exited: Abort,
}

impl Attribution {
    pub fn new(pool: Pool, route_id: String, exited: Abort) -> Self {
        Self { pool, route_id, finished: HashMap::new(), exited }
    }

    async fn apply(&mut self, message: FromWorker) -> FromWorker {
        match message {
            FromWorker::Event { event } => {
                let route = event.get("routeID").and_then(Value::as_str).map(str::to_owned);
                FromWorker::Event { event: self.explain(route.as_deref(), event).await }
            }
            FromWorker::ProbeProgress { id, data, event } => {
                // 所选线路不能证明这一步已经经过当前组件。缺少拨号代次时保留入口自己的报告。
                let traced = data.get("routeID").is_some_and(|id| id == &self.route_id)
                    && data.get("componentGeneration").is_some_and(Value::is_u64);
                let data = if traced { self.explain(Some(&self.route_id), data).await } else { data };
                if data.contains_key("outcome") {
                    self.finished.entry(id.clone()).or_default().push(Value::Object(data.clone()));
                }
                FromWorker::ProbeProgress { id, data, event }
            }
            FromWorker::ProbeResult { id, data, error } => {
                let results = self.finished.remove(&id).unwrap_or_default();
                let data = data.map(|mut data| {
                    data.insert("results".into(), Value::Array(results));
                    data
                });
                FromWorker::ProbeResult { id, data, error }
            }
            other => other,
        }
    }

    /// 归因可能要向组件索取一次最新状态。入口退出后不再为此等待，否则会推迟它的重启和停机应答。
    async fn explain(&self, route_id: Option<&str>, report: Report) -> Report {
        let original = report.clone();
        select! {
            biased;
            explained = self.pool.explain(route_id, report) => explained,
            _ = self.exited.aborted() => original,
        }
    }
}
