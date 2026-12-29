//! 出口此刻转发的业务，以及累计量。

use serde::Serialize;
use serde_json::json;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, SystemTime},
};
use tokio::sync::Notify;
use wataru_base::{
    Fault, Target,
    clock::{Tick, iso},
    events::{Event, Publisher, event},
};
use wataru_tunnel::meter::Meter;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Kind {
    #[serde(rename = "TCP")]
    Tcp,
    #[serde(rename = "UDP")]
    Udp,
    #[serde(rename = "IP")]
    Ip,
}

/// 一条已接通目标的业务。上传指客户端发往目标的方向。
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Connection {
    pub id: u64,
    pub kind: Kind,
    /// 对端地址。经转发器接入时是转发器的地址。
    pub peer: String,
    /// IP 会话没有单一目标。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub opened_at: String,
    pub elapsed_ms: u64,
    pub up_bytes: u64,
    pub down_bytes: u64,
}

/// 自引擎创建以来的累计量，重新启动监听不清零。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Totals {
    pub connections: u64,
    pub up_bytes: u64,
    pub down_bytes: u64,
}

#[derive(Clone, Default)]
pub(crate) struct Connections {
    state: Arc<Mutex<State>>,
    /// 有业务结束。
    ended: Arc<Notify>,
    pub publisher: Publisher,
}

#[derive(Default)]
struct State {
    active: BTreeMap<u64, Active>,
    /// 已结束的业务。
    closed: Totals,
}

struct Active {
    kind: Kind,
    peer: String,
    target: Option<String>,
    opened: (SystemTime, Tick),
    meter: Arc<Meter>,
}

impl Active {
    /// 上传和下载的字节。TCP 直接用隧道自己的计数：它把从隧道读出的算作下载，在出口一侧正好相反；写入的首个
    /// 字节是 RESULT，不属于业务。
    fn bytes(&self) -> (u64, u64) {
        let (up, down) = (self.meter.up(), self.meter.down());
        if self.kind == Kind::Tcp { (down, up.saturating_sub(1)) } else { (up, down) }
    }
}

fn millis(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

impl Connections {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("出口连接锁")
    }

    /// 等到没有进行中的业务。
    pub async fn idle(&self) {
        loop {
            let ended = self.ended.notified();
            if self.lock().active.is_empty() {
                return;
            }
            ended.await;
        }
    }

    /// 目标已接通，开始计数。TCP 要在发送 RESULT 之前调用。返回值丢弃时视为业务结束。
    pub fn open(&self, kind: Kind, peer: &str, target: Option<&Target>, meter: &Arc<Meter>) -> Flow {
        meter.start();
        let target = target.map(ToString::to_string);
        let opened = (SystemTime::now(), Tick::now());
        let id = {
            let mut state = self.lock();
            state.closed.connections += 1;
            let id = state.closed.connections;
            let active = Active { kind, peer: peer.to_owned(), target: target.clone(), opened, meter: meter.clone() };
            state.active.insert(id, active);
            id
        };
        self.publisher.publish(event(json!({
            "source": "server", "kind": "exit.opened", "level": "INFO", "message": "已接通目标",
            "connectionID": id, "protocol": kind, "peer": peer, "target": target,
        })));
        Flow { connections: self.clone(), id, interrupted: Mutex::default() }
    }

    /// 没有接通目标，或者没有通过认证。`stage` 是停在哪一步。
    pub fn refused(&self, stage: &str, peer: &str, target: Option<&Target>, fault: &Fault) {
        let code = Some(fault.code()).filter(|code| !code.is_empty());
        self.publisher.publish(event(json!({
            "source": "server", "kind": "exit.refused", "level": "WARN", "message": fault.to_string(),
            "stage": stage, "code": code, "peer": peer, "target": target.map(ToString::to_string),
        })));
    }

    pub fn list(&self) -> Vec<Connection> {
        let now = Tick::now();
        let state = self.lock();
        let rows = state.active.iter().map(|(&id, active)| {
            let (up_bytes, down_bytes) = active.bytes();
            let (at, opened) = active.opened;
            Connection {
                id,
                kind: active.kind,
                peer: active.peer.clone(),
                target: active.target.clone(),
                opened_at: iso(at),
                elapsed_ms: millis(now.saturating_since(opened)),
                up_bytes,
                down_bytes,
            }
        });
        rows.collect()
    }

    pub fn totals(&self) -> Totals {
        let state = self.lock();
        state.active.values().fold(state.closed, |totals, active| {
            let (up, down) = active.bytes();
            Totals { up_bytes: totals.up_bytes + up, down_bytes: totals.down_bytes + down, ..totals }
        })
    }
}

/// 一条进行中的业务。
pub(crate) struct Flow {
    connections: Connections,
    id: u64,
    interrupted: Mutex<Option<Event>>,
}

impl Flow {
    pub fn interrupted(&self, fault: &Fault) {
        let code = Some(fault.code()).filter(|code| !code.is_empty());
        let row = json!({"level": "WARN", "kind": "exit.interrupted", "message": fault.to_string(), "code": code});
        *self.interrupted.lock().expect("中断原因锁") = Some(event(row));
    }
}

impl Drop for Flow {
    fn drop(&mut self) {
        let (active, (up, down)) = {
            let mut state = self.connections.lock();
            let active = state.active.remove(&self.id).expect("每条业务只结束一次");
            let bytes = active.bytes();
            state.closed.up_bytes += bytes.0;
            state.closed.down_bytes += bytes.1;
            (active, bytes)
        };
        self.connections.ended.notify_waiters();
        let mut row = event(json!({
            "source": "server", "kind": "exit.closed", "level": "INFO", "message": "业务已结束",
            "connectionID": self.id, "protocol": active.kind, "peer": active.peer, "target": active.target,
            "elapsedMs": millis(active.opened.1.elapsed()), "upBytes": up, "downBytes": down,
        }));
        row.extend(self.interrupted.get_mut().expect("中断原因锁").take().unwrap_or_default());
        self.connections.publisher.publish(row);
    }
}
