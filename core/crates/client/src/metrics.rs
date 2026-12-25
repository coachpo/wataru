//! 业务流的计量与事件。
//!
//! 一条流从建链到两端都关闭只产生一次结果。采样之间已经结束的短连接也计入累计量。

use crate::{
    checks::{Check, Progress},
    events::{Event, Publisher, event},
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};
use twinferry_base::{
    Fault, Target,
    clock::{Tick, iso},
    fault::{ABORTED, TIMED_OUT},
};
use twinferry_policy::Action;
use twinferry_routing::{Path, Watch};
use twinferry_tunnel::{
    meter::{Meter, Phase},
    open::stage,
    proto::status,
};
use uuid::Uuid;

/// 入口协议，也是日志中的标签。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Protocol {
    #[serde(rename = "TCP")]
    Tcp,
    #[serde(rename = "SOCKS5")]
    Socks5,
    #[serde(rename = "HTTP")]
    Http,
    #[serde(rename = "CONNECT")]
    Connect,
    #[serde(rename = "UDP")]
    Udp,
    #[serde(rename = "IP")]
    Ip,
}

impl Protocol {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Tcp => "TCP",
            Self::Socks5 => "SOCKS5",
            Self::Http => "HTTP",
            Self::Connect => "CONNECT",
            Self::Udp => "UDP",
            Self::Ip => "IP",
        }
    }
}

/// 出口返回的目标错误，用于事件文案。
pub fn target_error(code: u8) -> &'static str {
    match code {
        status::HOST_UNREACHABLE => "目标主机不可达",
        _ => status::label(code).unwrap_or("目标连接失败"),
    }
}

fn millis(duration: Duration) -> u64 {
    (duration.as_secs_f64() * 1000.0).round() as u64
}

/// 一个入口进程内的全部业务流。
pub struct Metrics {
    publisher: Publisher,
    started: Tick,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// 按建立顺序排列。
    active: BTreeMap<u64, Active>,
    next: u64,
    closed: Totals,
    samples: u64,
}

struct Active {
    row: Event,
    opened: Tick,
    direct: bool,
    meter: Arc<Meter>,
}

#[derive(Clone, Copy, Default)]
struct Totals {
    up: u64,
    down: u64,
    direct_up: u64,
    direct_down: u64,
}

impl Totals {
    fn add(&mut self, meter: &Meter, direct: bool) {
        let (up, down) = (meter.up(), meter.down());
        self.up += up;
        self.down += down;
        if direct {
            self.direct_up += up;
            self.direct_down += down;
        }
    }
}

impl Metrics {
    pub fn new(publisher: Publisher) -> Arc<Self> {
        Arc::new(Self { publisher, started: Tick::now(), state: Mutex::default() })
    }

    pub fn publish(&self, event: Event) {
        self.publisher.publish(event);
    }

    /// 当前活动流与累计量。采样时间是进程内的单调毫秒，供控制台计算速率。
    pub fn sample(&self) -> Event {
        let mut state = self.state.lock().expect("计量锁");
        state.samples += 1;
        let mut totals = state.closed;
        let mut tunnels = Vec::with_capacity(state.active.len());
        for Active { row, opened, direct, meter } in state.active.values() {
            totals.add(meter, *direct);
            let mut row = row.clone();
            let phase = match meter.phase() {
                Phase::Forwarding => "forwarding",
                Phase::HalfClosed => "halfClosed",
                Phase::Draining => "draining",
            };
            row.extend(event(json!({
                "upBytes": meter.up(), "downBytes": meter.down(),
                "elapsedMs": millis(opened.elapsed()), "phase": phase,
            })));
            tunnels.push(Value::Object(row));
        }
        let Totals { up, down, direct_up, direct_down } = totals;
        event(json!({
            "seq": state.samples, "sampleTimeMs": self.started.elapsed().as_millis() as u64,
            "upBytes": up, "downBytes": down, "activeCount": tunnels.len(), "tunnels": tunnels,
            "directUpBytes": direct_up, "directDownBytes": direct_down,
            "proxyUpBytes": up - direct_up, "proxyDownBytes": down - direct_down,
        }))
    }
}

/// 一次建链的观察者。没有监管者时不产生事件，只记住当前阶段供日志使用。
pub struct Trace {
    kind: Observed,
    protocol: Protocol,
    stage: Mutex<&'static str>,
}

enum Observed {
    Nothing,
    Check(Arc<Check>),
    Business(Box<Business>),
}

struct Business {
    metrics: Arc<Metrics>,
    id: Uuid,
    target: Target,
    started: Tick,
    /// 事件共有的字段，随路径判定补充。
    meta: Mutex<Event>,
    path: Mutex<Option<Path>>,
}

impl Trace {
    pub fn begin(
        metrics: Option<&Arc<Metrics>>,
        check: Option<&Arc<Check>>,
        target: &Target,
        protocol: Protocol,
    ) -> Self {
        let kind = match (check, metrics) {
            (Some(check), _) => Observed::Check(check.clone()),
            (None, Some(metrics)) => {
                let id = Uuid::new_v4();
                let meta = event(json!({
                    "source": "client", "protocol": protocol, "tunnelID": id.to_string(), "target": target.to_string(),
                }));
                Observed::Business(Box::new(Business {
                    metrics: metrics.clone(),
                    id,
                    target: target.clone(),
                    started: Tick::now(),
                    meta: Mutex::new(meta),
                    path: Mutex::default(),
                }))
            }
            (None, None) => Observed::Nothing,
        };
        Self { kind, protocol, stage: Mutex::new(stage::CONNECT) }
    }

    /// 建链失败。返回实际归属的阶段，供日志使用。
    pub fn failed(&self, fault: &Fault) -> String {
        let current = *self.stage.lock().expect("阶段锁");
        let stage = fault.stage.as_deref().unwrap_or(current).to_owned();
        let code = if fault.code().is_empty() { "ERR_TUNNEL" } else { fault.code() };
        match &self.kind {
            Observed::Nothing => {}
            Observed::Check(check) => {
                // 检查没有“线路”这一步，按故障所属的层次显示。
                let shown = match stage.as_str() {
                    "TRANSPORT" if code.starts_with("ERR_UU_") => "UU".to_owned(),
                    "TRANSPORT" => stage::CONNECT.to_owned(),
                    _ => stage.clone(),
                };
                check.report(Progress { code: Some(code.to_owned()), result: fault.status, ..Progress::at(shown) });
            }
            Observed::Business(business) => {
                let message = fault.status.map_or("隧道建立失败", target_error);
                let mut failure = business.meta.lock().expect("事件字段锁").clone();
                failure.extend(event(json!({
                    "stage": stage, "code": code, "resultByte": fault.status, "level": "ERROR",
                    "kind": "tunnel.failed", "message": message, "elapsedMs": millis(business.started.elapsed()),
                })));
                business.metrics.publish(failure);
            }
        }
        stage
    }

    /// 业务正式交接，从此刻开始计数。返回的 [`Flow`] 丢弃时视为两端都已关闭。
    pub fn hand_over(self, meter: &Arc<Meter>) -> Flow {
        let business = match self.kind {
            Observed::Nothing => return Flow(Kind::Nothing),
            Observed::Check(check) => {
                check.hand_over();
                let fixed = self.protocol == Protocol::Tcp;
                let stage = if fixed { stage::OPEN } else { "RESPONSE" };
                check.report(Progress { connected: fixed, ..Progress::at(stage) });
                return Flow(Kind::Check(check));
            }
            Observed::Business(business) => *business,
        };
        meter.start();
        let Business { metrics, id, target, started, meta, path } = business;
        let meta = meta.into_inner().expect("事件字段锁");
        let path = path.into_inner().expect("路径锁");
        let direct = path.as_ref().is_some_and(|path| path.action == Action::Direct);
        let opened = Tick::now();
        let open_ms = millis(opened.saturating_since(started));
        let mut row = event(json!({
            "tunnelID": id.to_string(), "protocol": self.protocol, "host": target.host, "port": target.port,
        }));
        row.extend(path.map(|path| event(json!(path))).unwrap_or_default());
        row.extend(event(json!({"openedAt": iso(SystemTime::now()), "openMs": open_ms})));
        let key = {
            let mut state = metrics.state.lock().expect("计量锁");
            state.next += 1;
            let key = state.next;
            state.active.insert(key, Active { row, opened, direct, meter: meter.clone() });
            key
        };
        let mut started = meta.clone();
        started.extend(event(json!({
            "level": "INFO", "kind": "tunnel.opened", "message": if direct { "已直连" } else { "隧道已建立" },
            "elapsedMs": open_ms,
        })));
        metrics.publish(started);
        Flow(Kind::Business(Box::new(ActiveFlow { metrics, key, meta, opened, outcome: Mutex::default() })))
    }
}

impl Watch for Trace {
    fn stage(&self, stage: &'static str) {
        *self.stage.lock().expect("阶段锁") = stage;
        if let Observed::Check(check) = &self.kind {
            check.report(Progress::at(stage));
        }
    }

    fn path(&self, path: Path) {
        if let Observed::Business(business) = &self.kind {
            business.meta.lock().expect("事件字段锁").extend(event(json!(path)));
            *business.path.lock().expect("路径锁") = Some(path);
        }
    }
}

/// 一条已交接的业务流。
pub struct Flow(Kind);

enum Kind {
    Nothing,
    Check(Arc<Check>),
    Business(Box<ActiveFlow>),
}

struct ActiveFlow {
    metrics: Arc<Metrics>,
    key: u64,
    meta: Event,
    opened: Tick,
    outcome: Mutex<Outcome>,
}

#[derive(Default)]
struct Outcome {
    /// 请求级别的结论优先于连接级别：失败后关闭本地连接也会触发取消，不能覆盖最初的原因。
    response: Option<Event>,
    relay: Option<Event>,
}

impl Flow {
    pub fn check(&self) -> Option<&Arc<Check>> {
        if let Kind::Check(check) = &self.0 { Some(check) } else { None }
    }

    /// 转发或隧道中断，只保留首个原因。
    pub fn interrupted(&self, fault: &Fault) {
        if let Kind::Business(flow) = &self.0 {
            let code = Some(fault.code()).filter(|code| !code.is_empty());
            flow.outcome.lock().expect("结果锁").relay.get_or_insert_with(|| {
                event(json!({
                    "level": "ERROR", "kind": "tunnel.interrupted", "message": "隧道中断",
                    "stage": "RESPONSE", "code": code,
                }))
            });
        }
    }

    /// 单个 HTTP 请求没有得到完整响应。
    pub fn response_failed(&self, code: &str) {
        match &self.0 {
            Kind::Nothing => {}
            Kind::Check(check) => {
                check.report(Progress { code: Some(code.to_owned()), ..Progress::at("RESPONSE") });
            }
            Kind::Business(flow) => {
                let message = match code {
                    TIMED_OUT => "请求无进展",
                    ABORTED => "应用已取消请求",
                    _ => "响应中断",
                };
                flow.outcome.lock().expect("结果锁").response.get_or_insert_with(|| {
                    event(json!({
                        "level": "WARN", "kind": "tunnel.interrupted", "stage": "RESPONSE",
                        "code": code, "message": message,
                    }))
                });
            }
        }
    }
}

impl Drop for Flow {
    fn drop(&mut self) {
        let Kind::Business(flow) = &mut self.0 else { return };
        let ActiveFlow { metrics, key, meta, opened, outcome } = &mut **flow;
        let closed = {
            let mut state = metrics.state.lock().expect("计量锁");
            let active = state.active.remove(key).expect("每条流只结束一次");
            state.closed.add(&active.meter, active.direct);
            millis(opened.elapsed())
        };
        let Outcome { response, relay } = std::mem::take(outcome.get_mut().expect("结果锁"));
        let result = response
            .or(relay)
            .unwrap_or_else(|| event(json!({"level": "INFO", "kind": "tunnel.closed", "message": "隧道已关闭"})));
        let mut finished = std::mem::take(meta);
        finished.extend(result);
        finished.extend(event(json!({"elapsedMs": closed})));
        metrics.publish(finished);
    }
}

/// 本地请求在建链之前就被拒绝。
pub fn reject(metrics: Option<&Arc<Metrics>>, check: Option<&Arc<Check>>, protocol: Option<Protocol>, code: &str) {
    if let Some(check) = check {
        check.report(Progress { code: Some(code.to_owned()), ..Progress::at("LOCAL") });
    } else if let Some(metrics) = metrics {
        metrics.publish(event(json!({
            "source": "client", "level": "WARN", "kind": "client.rejected", "stage": "LOCAL",
            "protocol": protocol, "code": code, "message": "本地代理请求被拒绝",
        })));
    }
}
