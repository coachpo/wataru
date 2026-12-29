//! 业务流的计量与事件。
//!
//! 一条流从建链到两端都关闭只产生一次结果。采样之间已经结束的短连接也计入累计量。

use crate::{
    checks::{Check, Progress},
    connection::Ends,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    mem,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};
use tokio::sync::Notify;
use uuid::Uuid;
use wataru_base::{
    Abort, Fault, Target,
    clock::{Tick, iso, sleep},
    events::{Event, Publisher, event},
    fault::{ABORTED, TIMED_OUT},
    listener::address_text,
    tasks::Tasks,
};
use wataru_policy::Action;
use wataru_routing::{Path, REJECTED, Watch};
use wataru_tunnel::{
    meter::{Meter, Phase},
    open::stage,
    proto::status,
};

/// 回执的保留时间，要长过几次采样，控制台才不会漏掉两次采样之间的短连接。
const RECEIPT_LIFE: Duration = Duration::from_secs(5);
const MAX_RECEIPTS: usize = 128;
/// 全部回执写成 JSON 数组的长度上限。
const MAX_RECEIPT_BYTES: usize = 96 * 1024;

/// 入口协议，也是日志中的标签。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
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

/// 交接时得知的套接字地址，只补充到内存中的连接列表，不进入事件。
#[derive(Clone, Copy, Default)]
pub struct Addresses {
    /// 应用连接的两端。本机桥上只有系统扩展自己的连接，须留空。
    pub ends: Option<Ends>,
    /// 直连的上游。经出口时对端只是转发器或隧道出口，不能当作目标的地址，须留空。
    pub upstream: Option<SocketAddr>,
}

impl Addresses {
    /// 连接列表中的各项。上游端口与目标不同，说明连到的不是目标本身。
    fn describe(&self, port: u16) -> Event {
        let (peer, local) = self.ends.unzip();
        let target = self.upstream.filter(|upstream| upstream.port() == port);
        let host = |address: Option<SocketAddr>| address.as_ref().map(address_text);
        event(json!({
            "peerHost": host(peer), "peerPort": peer.map(|peer| peer.port()),
            "localHost": host(local), "localPort": local.map(|local| local.port()),
            "realIP": host(target),
        }))
    }
}

/// 一个入口进程内的全部业务流。
pub struct Metrics {
    publisher: Publisher,
    /// 流可能在运行时关闭途中丢弃，那时没有当前上下文可用。
    tasks: Tasks,
    started: Tick,
    /// 入口停止时触发，全部业务流随之中断。
    closing: Abort,
    state: Mutex<State>,
    /// 有业务流结束。
    ended: Notify,
}

#[derive(Default)]
struct State {
    /// 按建立顺序排列。
    active: BTreeMap<u64, Active>,
    next: u64,
    closed: Totals,
    recent: Receipts,
    samples: u64,
}

struct Active {
    row: Event,
    opened: Tick,
    direct: bool,
    meter: Arc<Meter>,
    /// 由用户断开时触发。
    signal: Abort,
}

/// 累计的应用字节。`direct_*` 是其中直连的部分。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub up: u64,
    pub down: u64,
    pub direct_up: u64,
    pub direct_down: u64,
}

/// 一条已交接的业务流。没有的信息留空，不作猜测。
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Connection {
    #[serde(rename = "tunnelID")]
    pub id: String,
    pub protocol: Protocol,
    pub host: String,
    pub port: u16,
    pub action: Option<Action>,
    /// 走这条路径的依据。
    pub reason: Option<String>,
    #[serde(rename = "ruleID")]
    pub rule_id: Option<String>,
    #[serde(rename = "endpointID")]
    pub endpoint_id: Option<String>,
    #[serde(rename = "routeID")]
    pub route_id: Option<String>,
    pub app: Option<String>,
    pub elapsed_ms: u64,
    pub up_bytes: u64,
    pub down_bytes: u64,
}

impl Totals {
    fn add(&mut self, up: u64, down: u64, direct: bool) {
        self.up += up;
        self.down += down;
        if direct {
            self.direct_up += up;
            self.direct_down += down;
        }
    }
}

/// 最近结束的连接，从旧到新。
#[derive(Default)]
struct Receipts {
    rows: VecDeque<Receipt>,
    /// 各行长度之和，再加上左括号就是整个数组的长度。
    bytes: usize,
    /// 已经安排到期清除。
    expiring: bool,
}

struct Receipt {
    row: Event,
    /// 写成 JSON 的长度，加上它后面的逗号或右括号。
    size: usize,
    expires: Tick,
}

impl Receipts {
    fn add(&mut self, row: Event, now: Tick) {
        let size = serde_json::to_vec(&row).expect("连接的各项都可序列化").len() + 1;
        // 单独一条就超限时不保留，也不为它挤掉别的回执。
        if 1 + size > MAX_RECEIPT_BYTES {
            return;
        }
        self.bytes += size;
        self.rows.push_back(Receipt { row, size, expires: now + RECEIPT_LIFE });
        self.trim(now);
    }

    fn trim(&mut self, now: Tick) {
        while let Some(oldest) = self.rows.front()
            && (oldest.expires <= now || self.rows.len() > MAX_RECEIPTS || 1 + self.bytes > MAX_RECEIPT_BYTES)
        {
            self.bytes -= oldest.size;
            self.rows.pop_front();
        }
    }
}

impl Metrics {
    pub fn new(publisher: Publisher, tasks: Tasks) -> Arc<Self> {
        let (closing, ended) = (Abort::new(), Notify::new());
        Arc::new(Self { publisher, tasks, started: Tick::now(), closing, state: Mutex::default(), ended })
    }

    /// 中断全部业务流，并等到它们释放两端。直接丢弃会让应用看到正常的结束，把截断的内容当作完整。
    pub async fn interrupt(&self, reason: Fault) {
        self.closing.abort(reason);
        loop {
            let ended = self.ended.notified();
            if self.state.lock().expect("计量锁").active.is_empty() {
                return;
            }
            ended.await;
        }
    }

    pub fn publish(&self, event: Event) {
        self.publisher.publish(event);
    }

    /// 当前活动流、最近结束的流与累计量。采样时间是进程内的单调毫秒，供控制台计算速率。
    pub fn sample(&self) -> Event {
        let mut state = self.state.lock().expect("计量锁");
        let now = Tick::now();
        state.samples += 1;
        state.recent.trim(now);
        let mut totals = state.closed;
        let mut tunnels = Vec::with_capacity(state.active.len());
        for Active { row, opened, direct, meter, .. } in state.active.values() {
            let (up, down) = (meter.up(), meter.down());
            totals.add(up, down, *direct);
            let mut row = row.clone();
            let phase = match meter.phase() {
                Phase::Forwarding => "forwarding",
                Phase::HalfClosed => "halfClosed",
                Phase::Draining => "draining",
            };
            row.extend(event(json!({
                "upBytes": up, "downBytes": down, "elapsedMs": millis(now.saturating_since(*opened)), "phase": phase,
            })));
            tunnels.push(Value::Object(row));
        }
        let recent: Vec<_> = state.recent.rows.iter().map(|receipt| &receipt.row).collect();
        let Totals { up, down, direct_up, direct_down } = totals;
        event(json!({
            "seq": state.samples, "sampleTimeMs": now.saturating_since(self.started).as_millis() as u64,
            "upBytes": up, "downBytes": down, "activeCount": tunnels.len(), "tunnels": tunnels, "recentClosed": recent,
            "directUpBytes": direct_up, "directDownBytes": direct_down,
            "proxyUpBytes": up - direct_up, "proxyDownBytes": down - direct_down,
        }))
    }

    /// 当前的业务流，按建立顺序排列。
    pub fn connections(&self) -> Vec<Connection> {
        let Some(Value::Array(rows)) = self.sample().remove("tunnels") else {
            unreachable!("采样总有连接列表")
        };
        rows.into_iter().map(|row| serde_json::from_value(row).expect("字段由本模块写入")).collect()
    }

    pub fn totals(&self) -> Totals {
        let state = self.state.lock().expect("计量锁");
        let mut totals = state.closed;
        for Active { direct, meter, .. } in state.active.values() {
            totals.add(meter.up(), meter.down(), *direct);
        }
        totals
    }

    /// 断开一条业务流，两端都按中断处理。没有这条流时返回 `false`。
    pub fn disconnect(&self, id: &str) -> bool {
        let state = self.state.lock().expect("计量锁");
        let found = state.active.values().find(|active| active.row["tunnelID"] == id);
        found.inspect(|active| active.signal.abort(Fault::aborted("连接已由用户断开"))).is_some()
    }

    /// 结束一条流：计入累计量，留下回执。返回交接至今的毫秒数。
    fn close(self: &Arc<Self>, key: u64) -> u64 {
        let mut state = self.state.lock().expect("计量锁");
        let Active { mut row, opened, direct, meter, .. } = state.active.remove(&key).expect("每条流只结束一次");
        let now = Tick::now();
        let elapsed = millis(now.saturating_since(opened));
        let (up, down) = (meter.up(), meter.down());
        state.closed.add(up, down, direct);
        row.extend(event(json!({"upBytes": up, "downBytes": down, "phase": "closed", "elapsedMs": elapsed})));
        state.recent.add(row, now);
        if !mem::replace(&mut state.recent.expiring, true) {
            let metrics = Arc::downgrade(self);
            self.tasks.spawn(async move {
                while let Some(wait) = metrics.upgrade().and_then(|metrics| metrics.expire()) {
                    sleep(wait).await;
                }
            });
        }
        drop(state);
        self.ended.notify_waiters();
        elapsed
    }

    /// 清除到期的回执，返回离下一条到期还有多久。没有人采样时，也不能一直留着已结束连接的目标和地址。
    fn expire(&self) -> Option<Duration> {
        let recent = &mut self.state.lock().expect("计量锁").recent;
        let now = Tick::now();
        recent.trim(now);
        let wait = recent.rows.front().map(|oldest| oldest.expires.saturating_since(now));
        recent.expiring = wait.is_some();
        wait
    }
}

/// 一次建链的观察者。
pub struct Trace {
    kind: Observed,
    protocol: Protocol,
    stage: Mutex<&'static str>,
}

enum Observed {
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
    pub fn begin(metrics: &Arc<Metrics>, check: Option<&Arc<Check>>, target: &Target, protocol: Protocol) -> Self {
        let kind = match check {
            Some(check) => Observed::Check(check.clone()),
            None => {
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
        };
        Self { kind, protocol, stage: Mutex::new(stage::CONNECT) }
    }

    /// 建链失败。返回实际归属的阶段，供日志使用。
    pub fn failed(&self, fault: &Fault) -> String {
        let current = *self.stage.lock().expect("阶段锁");
        let stage = fault.stage.as_deref().unwrap_or(current).to_owned();
        let code = if fault.code().is_empty() { "ERR_TUNNEL" } else { fault.code() };
        match &self.kind {
            Observed::Check(check) => {
                // 检查没有“线路”这一步，按故障所属的层次显示。
                let shown = match stage.as_str() {
                    "TRANSPORT" if code.starts_with("ERR_UU_") => "UU".to_owned(),
                    "TRANSPORT" => stage::CONNECT.to_owned(),
                    _ => stage.clone(),
                };
                check.report(Progress::Failed { stage: shown.into(), code: code.to_owned(), result: fault.status });
            }
            Observed::Business(business) => {
                // 规则拒绝是按配置办事，不是隧道故障，也没有出口的 RESULT。
                let rejected = fault.is(REJECTED);
                let (kind, level, message, result) = match fault.status {
                    _ if rejected => ("tunnel.rejected", "INFO", "已按规则拒绝", None),
                    Some(status) => ("tunnel.failed", "ERROR", target_error(status), Some(status)),
                    None => ("tunnel.failed", "ERROR", "隧道建立失败", None),
                };
                let mut failure = business.meta.lock().expect("事件字段锁").clone();
                failure.extend(event(json!({
                    "stage": stage, "code": code, "resultByte": result, "level": level, "kind": kind,
                    "message": message, "elapsedMs": millis(business.started.elapsed()),
                })));
                business.metrics.publish(failure);
            }
        }
        stage
    }

    /// 业务正式交接，从此刻开始计数。返回的 [`Flow`] 丢弃时视为两端都已关闭。
    pub fn hand_over(self, meter: &Arc<Meter>, addresses: Addresses) -> Flow {
        let business = match self.kind {
            Observed::Check(check) => {
                check.report(if self.protocol == Protocol::Tcp {
                    Progress::Connected
                } else {
                    Progress::Stage("RESPONSE")
                });
                return Flow { kind: Kind::Check(check), signal: Abort::new() };
            }
            Observed::Business(business) => *business,
        };
        meter.start();
        let Business { metrics, id, target, started, meta, path } = business;
        let signal = metrics.closing.child();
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
        row.extend(addresses.describe(target.port));
        let key = {
            let mut state = metrics.state.lock().expect("计量锁");
            state.next += 1;
            let key = state.next;
            state.active.insert(key, Active { row, opened, direct, meter: meter.clone(), signal: signal.clone() });
            key
        };
        let mut started = meta.clone();
        started.extend(event(json!({
            "level": "INFO", "kind": "tunnel.opened", "message": if direct { "已直连" } else { "隧道已建立" },
            "elapsedMs": open_ms,
        })));
        metrics.publish(started);
        let kind = Kind::Business(Box::new(ActiveFlow { metrics, key, meta, outcome: Mutex::default() }));
        Flow { kind, signal }
    }
}

impl Watch for Trace {
    fn stage(&self, stage: &'static str) {
        *self.stage.lock().expect("阶段锁") = stage;
        if let Observed::Check(check) = &self.kind {
            check.report(Progress::Stage(stage));
        }
    }

    fn path(&self, path: Path) {
        match &self.kind {
            Observed::Check(check) => check
                .report(Progress::Route { route_id: path.route_id, component_generation: path.component_generation }),
            Observed::Business(business) => {
                business.meta.lock().expect("事件字段锁").extend(event(json!(path)));
                *business.path.lock().expect("路径锁") = Some(path);
            }
        }
    }
}

/// 一条已交接的业务流。
pub struct Flow {
    kind: Kind,
    signal: Abort,
}

enum Kind {
    Check(Arc<Check>),
    Business(Box<ActiveFlow>),
}

struct ActiveFlow {
    metrics: Arc<Metrics>,
    key: u64,
    meta: Event,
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
        if let Kind::Check(check) = &self.kind { Some(check) } else { None }
    }

    /// 用户要求断开这条流时触发，转发必须随它结束。
    pub fn signal(&self) -> &Abort {
        &self.signal
    }

    /// 转发或隧道中断，只保留首个原因。
    pub fn interrupted(&self, fault: &Fault) {
        if let Kind::Business(flow) = &self.kind {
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
        match &self.kind {
            Kind::Check(check) => {
                check.report(Progress::Failed { stage: "RESPONSE".into(), code: code.to_owned(), result: None });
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
        let Kind::Business(flow) = &mut self.kind else { return };
        let ActiveFlow { metrics, key, meta, outcome } = &mut **flow;
        let elapsed = metrics.close(*key);
        let Outcome { response, relay } = mem::take(outcome.get_mut().expect("结果锁"));
        let result = response
            .or(relay)
            .unwrap_or_else(|| event(json!({"level": "INFO", "kind": "tunnel.closed", "message": "隧道已关闭"})));
        let mut finished = mem::take(meta);
        finished.extend(result);
        finished.extend(event(json!({"elapsedMs": elapsed})));
        metrics.publish(finished);
    }
}

/// 本地请求在建链之前就被拒绝。
pub fn reject(metrics: &Metrics, check: Option<&Arc<Check>>, protocol: Option<Protocol>, code: &str) {
    if let Some(check) = check {
        check.report(Progress::Failed { stage: "LOCAL".into(), code: code.to_owned(), result: None });
    } else {
        metrics.publish(event(json!({
            "source": "client", "level": "WARN", "kind": "client.rejected", "stage": "LOCAL",
            "protocol": protocol, "code": code, "message": "本地代理请求被拒绝",
        })));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::advance;

    const PORT: u16 = 1000;

    fn start() -> Arc<Metrics> {
        Metrics::new(Publisher::default(), Tasks::new())
    }

    /// 建立并立即结束一条连接。`reason` 用来撑大它的回执。
    fn finish(metrics: &Arc<Metrics>, port: u16, reason: &str) {
        let trace = Trace::begin(metrics, None, &Target::new("test.invalid", port), Protocol::Http);
        trace.path(Path {
            action: Action::Proxy,
            reason: reason.into(),
            rule_id: None,
            endpoint_id: None,
            route_id: None,
            component_generation: None,
            app: None,
            capture: None,
        });
        let meter = Arc::new(Meter::default());
        let flow = trace.hand_over(&meter, Addresses::default());
        meter.add_up(12);
        meter.add_down(42);
        drop(flow);
    }

    fn receipts(metrics: &Metrics) -> Vec<Value> {
        metrics.sample()["recentClosed"].as_array().unwrap().clone()
    }

    fn encoded(value: &impl Serialize) -> usize {
        serde_json::to_vec(value).unwrap().len()
    }

    #[tokio::test(start_paused = true)]
    async fn receipts_are_bounded_by_count_size_and_age() {
        let metrics = start();
        for port in 1..=130 {
            finish(&metrics, port, "");
        }
        let recent = receipts(&metrics);
        assert_eq!((recent.len(), &recent[0]["port"], &recent[127]["port"]), (128, &json!(3), &json!(130)));
        assert_eq!(receipts(&start()), [Value::Null; 0], "换代之后不沿用上一代的回执");
        advance(Duration::from_secs(1)).await;
        assert_eq!(receipts(&metrics), recent, "重复采样不消耗回执");

        for port in 131..=150 {
            finish(&metrics, port, &"中".repeat(4096));
        }
        let clipped = receipts(&metrics);
        assert_eq!(clipped.last().unwrap()["port"], 150);
        let size = encoded(&clipped);
        assert!(size <= MAX_RECEIPT_BYTES && size + 1 + encoded(&clipped[0]) > MAX_RECEIPT_BYTES, "{size}");

        advance(RECEIPT_LIFE - Duration::from_millis(1)).await;
        assert_eq!(receipts(&metrics), clipped);
        advance(Duration::from_millis(1)).await;
        let total = metrics.sample();
        assert_eq!(total["recentClosed"], json!([]));
        // 回执只是明细，去留都不影响累计量。
        assert_eq!([&total["activeCount"], &total["upBytes"], &total["downBytes"]], [0, 150 * 12, 150 * 42]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_receipt_that_cannot_fit_does_not_displace_others() {
        let metrics = start();
        finish(&metrics, PORT, "");
        let small = receipts(&metrics);
        // 只含这一条的数组恰好达到上限。
        let largest = MAX_RECEIPT_BYTES - encoded(&small);
        finish(&metrics, PORT + 1, &"a".repeat(largest + 1));
        assert_eq!(receipts(&metrics), small);
        finish(&metrics, PORT + 2, &"a".repeat(largest));
        let full = receipts(&metrics);
        assert_eq!((full.len(), &full[0]["port"], encoded(&full)), (1, &json!(PORT + 2), MAX_RECEIPT_BYTES));
        assert_eq!(metrics.sample()["upBytes"], 3 * 12);
    }

    /// 控制台关闭之后没有人再来采样。
    #[tokio::test(start_paused = true)]
    async fn receipts_are_released_even_if_nobody_asks() {
        let metrics = start();
        let held = || metrics.state.lock().unwrap().recent.rows.len();
        for _ in 0..2 {
            finish(&metrics, PORT, "");
            sleep(RECEIPT_LIFE / 2).await;
            finish(&metrics, PORT, "");
            sleep(RECEIPT_LIFE * 3 / 4).await;
            assert_eq!(held(), 1);
            sleep(RECEIPT_LIFE / 2).await;
            assert_eq!(held(), 0);
        }
    }

    /// 地址写成与系统接口相同的文本，不经规范化。
    #[tokio::test]
    async fn only_an_upstream_on_the_wanted_port_is_the_target() {
        let address = |text: &str| Some(text.parse::<SocketAddr>().unwrap());
        let ends = address("[::ffff:192.0.2.7]:50000").zip(address("[::ffff:127.0.0.1]:57724"));
        let shown = Addresses { ends, upstream: address("[2001:db8::1]:443") }.describe(443);
        let expected = json!({
            "peerHost": "::ffff:192.0.2.7", "peerPort": 50000, "localHost": "::ffff:127.0.0.1", "localPort": 57724,
            "realIP": "2001:db8::1",
        });
        assert_eq!(json!(shown).to_string(), expected.to_string());
        assert!(Addresses { ends: None, upstream: address("192.0.2.1:8443") }.describe(443).is_empty());
        assert!(Addresses::default().describe(443).is_empty());
    }
}
