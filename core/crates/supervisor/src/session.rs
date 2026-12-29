//! 桌面会话：实例状态、归属核对、事件记录，以及转给入口的请求。
//!
//! 全部方法同步执行，由监管循环独占调用。进程和事件的归属都在这里填写，不采信入口或调用方给出的值。

use crate::{
    Kernel,
    channel::Caller,
    instance::Identity,
    journal::{Cursor, Journal, Page},
    messages::{Claim, FromWorker, Listening, Report, ToWorker},
    worker::Exit,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    future::poll_fn,
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, SystemTime},
};
use tokio::sync::mpsc;
use uuid::Uuid;
use wataru_base::{
    Fault,
    clock::{Tick, Timer, iso, iso_now},
    ipc,
    profile::{Network, RouteStatus},
};
use wataru_transports::{Pool, Program};

/// 等入口交出一份采样。到期仍返回快照，只是不带计量：没有采样不等于计数为零。
const SAMPLE_LIMIT: Duration = Duration::from_secs(3);
/// 等入口完成检查或其他动作。
const ACTION_LIMIT: Duration = Duration::from_secs(240);

/// 启动请求与监管者的标识，在监管者存活期间不变。
#[derive(Clone, Serialize)]
pub struct Owner {
    #[serde(rename = "requestID")]
    pub request_id: String,
    #[serde(rename = "routeID")]
    pub route_id: String,
    #[serde(rename = "configRevision")]
    pub config_revision: String,
    #[serde(rename = "supervisorID")]
    pub supervisor_id: String,
}

/// 由监管者管理线路的会话才有的配置。
pub struct Managed {
    profile: Network,
    pub pool: Pool,
    changes: mpsc::UnboundedReceiver<Vec<RouteStatus>>,
    /// 本机桥身份，含私钥。监管者一生不变，入口换代沿用。
    identity: Option<Value>,
}

impl Managed {
    /// 线路组件与入口并列监管：组件重启或端口变化不影响本地监听和其他连接。
    pub fn new(kernel: &Kernel, profile: Network) -> Self {
        let guard = Program { path: kernel.program.clone(), args: vec!["cloudflared-guard".into()] };
        let (updates, changes) = mpsc::unbounded_channel();
        let pool = Pool::new(profile.routes.clone(), guard, move |states| {
            let _ = updates.send(states);
        });
        // 只为需要系统扩展的会话生成，也不分发给线路组件。
        let identity = profile.capture.uses_extension().then(kernel.identity);
        Self { profile, pool, changes, identity }
    }
}

/// 通过核对的停止请求。应答要等全部子进程退出。
pub struct Stop {
    pub caller: Caller,
    pub cursor: Option<Cursor>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum State {
    Starting,
    Listening,
    Backoff,
    Stopping,
    Absent,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Bound {
    bound_address: String,
    bound_family: String,
    bound_port: u16,
    listening_since: String,
}

/// 未发生的一项写成 `null`，不能省略。
#[derive(Serialize)]
struct LastExit {
    code: Option<i32>,
    signal: Option<String>,
    at: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot<'a> {
    #[serde(flatten)]
    owner: &'a Owner,
    state: State,
    #[serde(rename = "runID", skip_serializing_if = "Option::is_none")]
    run_id: Option<&'a str>,
    seq: u64,
    pid: u32,
    #[serde(rename = "childPID", skip_serializing_if = "Option::is_none")]
    child_pid: Option<u32>,
    restart_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_at: Option<&'a str>,
    /// 各线路此刻的外层拨号与引导端点，控制台据此避免本地 TUN 接管代理自己的流量。
    #[serde(skip_serializing_if = "Option::is_none")]
    outside: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_exit: Option<&'a LastExit>,
    #[serde(flatten)]
    bound: Option<&'a Bound>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metrics: Option<Value>,
    /// 所选线路是 UU 且已有会话时的状态。
    #[serde(skip_serializing_if = "Option::is_none")]
    transport: Option<Report>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bridge: Option<&'a Value>,
    #[serde(flatten)]
    page: Page<'a>,
}

/// 没有监管者时的快照。
pub fn absent(journal: &Journal, cursor: Option<&Cursor>) -> Value {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Absent<'a> {
        state: State,
        seq: u64,
        restart_count: u64,
        #[serde(flatten)]
        page: Page<'a>,
    }
    json!(Absent { state: State::Absent, seq: 0, restart_count: 0, page: journal.read(cursor) })
}

/// 等待入口答复的请求。
struct Pending {
    caller: Caller,
    kind: Kind,
    limit: Timer,
}

enum Kind {
    /// 快照所需的采样，答复时从游标处附上事件。
    Sample(Option<Cursor>),
    Action,
}

/// 当前一代入口。
struct Current {
    pid: u32,
    messages: ipc::Sender,
    /// 只在本代入口仍然存活时投递。排队的是等待采集的请求，不是可能已因切网失效的结果。
    outside: Vec<Pin<Box<dyn Future<Output = ()> + Send>>>,
}

pub struct Session {
    entry: String,
    pid_file: String,
    rules_file: String,
    owner: Owner,
    managed: Option<Managed>,
    journal: Journal,
    state: State,
    /// 退避期间保留刚退出的一代。两次退避的状态相同，后一次不能接受针对前一次的停止请求。
    /// 首次拉起入口之前为空，线路此时已经可能产生事件。
    run_id: Option<String>,
    worker: Option<Current>,
    bound: Option<Bound>,
    bridge: Option<Value>,
    routes: Vec<RouteStatus>,
    restart_count: u64,
    retry_at: Option<String>,
    last_exit: Option<LastExit>,
    startup_error: Option<String>,
    pending: Vec<Pending>,
    snapshots: u64,
    events: u64,
}

/// 用对象字面量构造事件，值为 `null` 的字段视为没有。
fn report(value: Value) -> Report {
    let Value::Object(mut fields) = value else { unreachable!("事件是对象") };
    fields.retain(|_, value| !value.is_null());
    fields
}

/// 枚举在通道和事件中的写法。
fn name(value: impl Serialize) -> String {
    json!(value).as_str().expect("线路类型与状态都写成字符串").to_owned()
}

/// 各线路的外层地址，去重后保持先后。不含组件的参数、登录文件和设备一侧的映射目标。
fn outside(routes: &[RouteStatus]) -> Vec<String> {
    let mut hosts: Vec<String> = Vec::new();
    for host in routes.iter().flat_map(|route| &route.outside) {
        if !hosts.contains(host) {
            hosts.push(host.clone());
        }
    }
    hosts
}

/// 状态中值得记录一条事件的部分。计数和重试时间的变化不算。
fn milestones(route: &RouteStatus) -> impl PartialEq + '_ {
    let session = route.uu.as_ref().map(|uu| (&uu.session, uu.generation));
    (route.state, &route.code, &route.path, session)
}

impl Session {
    pub fn new(identity: &Identity, owner: Owner, managed: Option<Managed>) -> Self {
        let state_dir = identity.pid_file.parent().expect("PID 文件位于状态目录中");
        Self {
            entry: identity.entry.clone(),
            pid_file: identity.pid_file.to_string_lossy().into_owned(),
            rules_file: state_dir.join("rules.json").to_string_lossy().into_owned(),
            owner,
            managed,
            journal: Journal::open(state_dir),
            state: State::Starting,
            run_id: None,
            worker: None,
            bound: None,
            bridge: None,
            routes: Vec::new(),
            restart_count: 0,
            retry_at: None,
            last_exit: None,
            startup_error: None,
            pending: Vec::new(),
            snapshots: 0,
            events: 0,
        }
    }

    fn record(&mut self, event: Report) {
        let mut row = report(json!({"at": iso_now(), "level": "INFO", "source": "daemon"}));
        // 业务连接可能没有经过任何线路，此时不能记到所选线路上。
        let unrouted = self.managed.is_some() && event.get("source").is_some_and(|source| source == "client");
        row.extend(event);
        if !unrouted && row.get("routeID").is_none_or(Value::is_null) {
            row.insert("routeID".into(), self.owner.route_id.clone().into());
        }
        match &self.run_id {
            Some(run_id) => row.insert("runID".into(), run_id.clone().into()),
            None => row.remove("runID"),
        };
        self.events += 1;
        row.insert("supervisorID".into(), self.owner.supervisor_id.clone().into());
        row.insert("seq".into(), self.events.into());
        self.journal.append(row);
    }

    fn note(&mut self, event: Value) {
        self.record(report(event));
    }

    /// 当前状态。停止之后只剩事件记录。
    pub fn snapshot(&mut self, cursor: Option<&Cursor>, metrics: Option<Value>) -> Value {
        if self.state == State::Absent {
            return absent(&self.journal, cursor);
        }
        // 线路状态取自线路池，先记下它已经通知的变化，事件才不会落在状态之后。
        self.absorb_routes();
        self.snapshots += 1;
        let pool = self.managed.as_ref().map(|managed| &managed.pool);
        json!(Snapshot {
            owner: &self.owner,
            state: self.state,
            run_id: self.run_id.as_deref(),
            seq: self.snapshots,
            pid: std::process::id(),
            child_pid: self.worker.as_ref().map(|worker| worker.pid),
            restart_count: self.restart_count,
            retry_at: self.retry_at.as_deref(),
            outside: pool.filter(|_| self.state == State::Listening).map(|pool| outside(&pool.snapshot())),
            last_exit: self.last_exit.as_ref(),
            bound: self.bound.as_ref(),
            metrics,
            transport: pool.and_then(|pool| pool.session(&self.owner.route_id)),
            bridge: self.bridge.as_ref().filter(|_| self.state == State::Listening),
            page: self.journal.read(cursor),
        })
    }

    pub fn route_id(&self) -> &str {
        &self.owner.route_id
    }

    /// 供启动方核对的当前一代。
    pub fn claim(&self) -> Claim {
        let Owner { request_id, supervisor_id, .. } = self.owner.clone();
        Claim { request_id, supervisor_id, run_id: self.run_id.clone().expect("提议之前入口已经拉起") }
    }

    /// 启动失败的具体原因，由入口在退出前报告。
    pub fn startup_error(&self) -> Option<&str> {
        self.startup_error.as_deref()
    }

    /// 开始新的一代。
    pub fn starting(&mut self) {
        // 随后交给入口的是线路的最新状态，此前的变化不能再晚于它送达。
        self.absorb_routes();
        self.run_id = Some(Uuid::new_v4().to_string());
        self.retry_at = None;
        self.state = State::Starting;
        self.note(json!({"kind": "service.starting", "message": "正在启动客户端"}));
    }

    /// 入口已派生。先交给它运行配置，再接受其他消息。
    pub fn started(&mut self, pid: u32, messages: ipc::Sender) {
        if let Some(Managed { profile, pool, identity, .. }) = &self.managed {
            messages.send(&ToWorker::Network {
                profile,
                states: &pool.snapshot(),
                rules_file: &self.rules_file,
                bridge_port: self.bridge.as_ref().map(|bridge| &bridge["bridgePort"]),
                bridge_identity: identity.as_ref(),
            });
        }
        self.worker = Some(Current { pid, messages, outside: Vec::new() });
    }

    pub fn listening(&mut self, listening: Listening) {
        self.state = State::Listening;
        self.bound = Some(Bound {
            bound_address: listening.bound_address,
            bound_family: listening.bound_family,
            bound_port: listening.port,
            listening_since: iso_now(),
        });
        self.note(json!({"kind": "service.listening", "message": "本地监听已启动"}));
    }

    /// 入口已退出，保留本代归属，等通道中最后的诊断事件读尽。
    pub fn draining(&mut self) {
        self.bound = None;
        self.worker = None;
    }

    pub fn exited(&mut self, exit: Exit) {
        self.draining();
        self.last_exit = Some(LastExit { code: exit.code, signal: exit.signal, at: iso_now() });
        if self.state != State::Stopping {
            self.note(json!({"kind": "service.exited", "level": "ERROR", "message": "客户端异常退出"}));
        }
    }

    pub fn retry(&mut self, delay: Duration, restart_count: u64) {
        self.state = State::Backoff;
        self.retry_at = Some(iso(SystemTime::now() + delay));
        self.restart_count = restart_count;
        self.note(json!({"kind": "service.restarting", "count": restart_count, "message": "已安排自动重启"}));
        self.finish_requests();
    }

    pub fn stopping(&mut self) {
        self.state = State::Stopping;
        self.bound = None;
        self.retry_at = None;
        self.note(json!({"kind": "service.stopping", "message": "正在停止本地监听"}));
    }

    /// 全部子进程已退出。事件先落盘，随后撤下 PID 文件，调用方才能读到完整记录。
    pub fn stopped(&mut self) {
        self.absorb_routes();
        self.state = State::Absent;
        self.note(json!({"kind": "service.stopped", "message": "本地监听已停止"}));
        self.journal.flush();
        self.finish_requests();
    }

    /// 启动线路组件。重复调用没有作用。
    pub fn start_routes(&mut self) {
        if let Some(managed) = &self.managed {
            managed.pool.start();
            // 随后发给入口的消息以新状态为前提。
            self.absorb_routes();
        }
    }

    /// 处理线路池已经通知的变化。
    fn absorb_routes(&mut self) {
        while let Some(update) = self.managed.as_mut().and_then(|managed| managed.changes.try_recv().ok()) {
            self.route_update(update);
        }
    }

    fn route_update(&mut self, states: Vec<RouteStatus>) {
        self.send(&ToWorker::Routes { states: &states });
        for route in &states {
            let old = self.routes.iter().find(|old| old.id == route.id);
            if old.is_some_and(|old| milestones(old) == milestones(route)) {
                continue;
            }
            let kind = name(route.kind);
            let session = route.uu.as_ref().map(|uu| uu.session.clone());
            let steps = [Some(kind.clone()), Some(name(route.state)), session, route.path.clone(), route.code.clone()];
            self.note(json!({
                "source": kind, "routeID": route.id, "kind": "route.state", "code": route.code,
                "level": if route.code.is_some() { "WARN" } else { "INFO" },
                "message": steps.into_iter().flatten().collect::<Vec<_>>().join(" · "),
            }));
        }
        self.routes = states;
    }

    /// 发给当前入口。没有入口或通道已断开时返回 `false`，后者随后会报告退出。
    fn send(&self, message: &ToWorker<'_>) -> bool {
        self.worker.as_ref().is_some_and(|worker| worker.messages.send(message))
    }

    /// 处理当前入口的消息。监听由监管循环处理，不经过这里。
    pub fn receive(&mut self, message: FromWorker) {
        match message {
            FromWorker::Listening(_) => {}
            FromWorker::Bridge { bridge } => self.bridge = Some(bridge),
            FromWorker::Connected { route_id, dial_port } => {
                if let Some(managed) = &self.managed {
                    managed.pool.connected(&route_id, dial_port);
                }
            }
            FromWorker::RefreshOutside { id, peer } => {
                if let (Some(managed), Some(worker)) = (&self.managed, &mut self.worker) {
                    let sample = managed.pool.refresh_for(peer);
                    let messages = worker.messages.clone();
                    worker.outside.push(Box::pin(async move {
                        let states = sample.await;
                        messages.send(&ToWorker::Outside { id: &id, states: states.as_deref() });
                    }));
                }
            }
            FromWorker::Event { event } => self.record(event),
            FromWorker::StartupError { code } => {
                self.note(json!({
                    "kind": "service.failed", "level": "ERROR", "code": code, "message": "本地监听启动失败",
                }));
                self.startup_error = Some(code);
            }
            FromWorker::ProbeProgress { id, data, mut event } => {
                // 日志、进度和最终结果的阶段与错误码来自同一次归因。
                for field in ["stage", "code"] {
                    match data.get(field) {
                        Some(value) => event.insert(field.into(), value.clone()),
                        None => event.remove(field),
                    };
                }
                self.record(event);
                if let Some(pending) = self.pending.iter().find(|pending| pending.caller.id == id) {
                    pending.caller.progress(data);
                }
            }
            FromWorker::Metrics { id, metrics } => self.sampled(&id, Some(metrics)),
            FromWorker::ProbeResult { id, data, error } => self.answered(&id, data.map(Value::Object), error),
            FromWorker::Updated { id, data, error } => self.answered(&id, data, error),
        }
    }

    fn take(&mut self, id: &str) -> Option<Pending> {
        let index = self.pending.iter().position(|pending| pending.caller.id == id)?;
        Some(self.pending.remove(index))
    }

    fn sampled(&mut self, id: &str, metrics: Option<Value>) {
        if let Some(Pending { caller, kind: Kind::Sample(cursor), .. }) = self.take(id) {
            self.reply_snapshot(caller, cursor.as_ref(), metrics);
        }
    }

    fn reply_snapshot(&mut self, caller: Caller, cursor: Option<&Cursor>, metrics: Option<Value>) {
        // 采样与退出并发时监管快照仍然有效，但不带上一个进程的计数。
        let metrics = metrics.filter(|_| self.state == State::Listening);
        caller.succeed(self.snapshot(cursor, metrics));
    }

    fn answered(&mut self, id: &str, data: Option<Value>, error: Option<Value>) {
        let Some(pending) = self.take(id) else { return };
        match error {
            Some(error) => pending.caller.reject(error),
            None => pending.caller.succeed(data),
        }
    }

    /// 入口已退出，结束仍在等它的请求。
    fn finish_requests(&mut self) {
        for Pending { caller, kind, .. } in std::mem::take(&mut self.pending) {
            match kind {
                Kind::Sample(cursor) => self.reply_snapshot(caller, cursor.as_ref(), None),
                Kind::Action => caller.fail(&Fault::new("ERR_WORKER_EXIT", "客户端已退出")),
            }
        }
    }

    /// 持续处理线路变化和事件落盘，直到请求到期。应答前由监管循环核实入口仍然存活。
    pub async fn until_expiry(&mut self) {
        while let Some(update) = poll_fn(|cx| self.poll_next(cx)).await {
            self.route_update(update);
        }
    }

    /// 新的线路状态，或者有事项到期。
    fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<Vec<RouteStatus>>> {
        if let Some(managed) = &mut self.managed {
            if let Poll::Ready(Some(update)) = managed.changes.poll_recv(cx) {
                return Poll::Ready(Some(update));
            }
            // 采集期间的线路通知仍含旧的排除项。先交完这些通知，再核对并投递采集结果。
            if managed.changes.is_empty()
                && let Some(worker) = &mut self.worker
            {
                worker.outside.retain_mut(|reply| reply.as_mut().poll(cx).is_pending());
            }
        }
        if self.journal.poll_due(cx).is_ready() {
            self.journal.flush();
        }
        // 入口已退出时由退避或停机结束请求，不能因采样超时而仍报告监听中。
        if self.worker.is_some() && self.pending.iter_mut().any(|pending| pending.limit.poll_expired(cx).is_ready()) {
            return Poll::Ready(None);
        }
        Poll::Pending
    }

    pub fn expire(&mut self) {
        let now = Tick::now();
        while let Some(index) = self.pending.iter().position(|pending| pending.limit.deadline() <= now) {
            let Pending { caller, kind, .. } = self.pending.remove(index);
            match kind {
                Kind::Sample(cursor) => self.reply_snapshot(caller, cursor.as_ref(), None),
                // 不应答而直接断开：动作是否生效已经无法确定。
                Kind::Action => _ = self.send(&ToWorker::CancelProbe { id: &caller.id }),
            }
        }
    }

    /// 调用方已离开。只撤销它自己的检查，不停止代理，也不影响其他调用。
    pub fn abandon(&mut self, id: &str) {
        if let Some(Pending { kind: Kind::Action, .. }) = self.take(id) {
            self.send(&ToWorker::CancelProbe { id });
        }
    }

    /// 处理一条桌面请求。通过核对的停止请求交回给监管循环执行。
    ///
    /// 核对归属与执行动作在同一次调用中完成。中途让出会让过时的“停止重试”停掉已经恢复的实例。
    pub fn request(&mut self, text: &str, caller: Caller) -> Option<Stop> {
        let Ok(request) = serde_json::from_str::<Value>(text) else {
            caller.fail(&Fault::new("ERR_CONTROL", "监管请求无法识别").unknown());
            return None;
        };
        if request["entry"] != self.entry || request["pidFile"] != self.pid_file {
            caller.fail(&Fault::new("ERR_OWNER", "监管入口不匹配").unknown());
            return None;
        }
        let cursor = Cursor::parse(&request["cursor"]);
        let action = request["action"].as_str().unwrap_or_default();
        if action == "snapshot" {
            if self.state == State::Listening {
                let id = caller.id.clone();
                self.forward(caller, Kind::Sample(cursor), &ToWorker::Sample { id: &id });
            } else {
                caller.succeed(self.snapshot(cursor.as_ref(), None));
            }
            return None;
        }
        if !self.accepts(&request["expected"], action) {
            caller.fail(&Fault::new("ERR_CONFLICT", "监听状态已变化，请刷新后再试"));
            return None;
        }
        let id = caller.id.clone();
        match action {
            "stop" => return Some(Stop { caller, cursor }),
            "probe" => {
                let Some(probe) = request["probe"].as_object() else {
                    caller.fail(&Fault::new("ERR_PROBE_CONFIG", "无法执行链路检查"));
                    return None;
                };
                // 纯直连的配置平时不启动线路，检查时才需要。
                self.start_routes();
                self.forward(caller, Kind::Action, &ToWorker::Probe { id: &id, probe });
            }
            "networkChanged" | "clearLearning" | "reloadRules" if self.managed.is_some() => {
                let network_id = request["networkID"].as_str();
                let message = match action {
                    "networkChanged" => {
                        self.network_changed(network_id);
                        ToWorker::NetworkChanged { id: &id, network_id }
                    }
                    "clearLearning" => ToWorker::ClearLearning { id: &id },
                    _ => ToWorker::ReloadRules { id: &id },
                };
                self.forward(caller, Kind::Action, &message);
            }
            _ => caller.fail(&Fault::new("ERR_ACTION", "未知监管操作")),
        }
        None
    }

    /// 请求针对的是否就是现在这一代、这个状态。只有停止可以用于自动重试中的实例；首次启动尚未认领时
    /// 不接受停止，由启动方撤销。
    fn accepts(&self, expected: &Value, action: &str) -> bool {
        let retrying = self.state == State::Backoff || (self.state == State::Starting && self.restart_count > 0);
        let owner = &self.owner;
        expected["supervisorID"] == owner.supervisor_id
            && expected["routeID"] == owner.route_id
            && expected["configRevision"] == owner.config_revision
            && expected["runID"].as_str() == self.run_id.as_deref()
            && expected["state"] == json!(self.state)
            && (action == "stop" || self.worker.is_some())
            && (self.state == State::Listening || (action == "stop" && retrying))
    }

    fn network_changed(&mut self, network_id: Option<&str>) {
        self.absorb_routes();
        let managed = self.managed.as_mut().expect("只有管理线路的会话接受此动作");
        // 下一代入口沿用新的网络标识。
        managed.profile.network_id = network_id.map(str::to_owned);
        // 通知入口之前就要使旧网络的采集失效，只有等待新采集完成可以异步进行。
        tokio::spawn(managed.pool.network_changed());
    }

    /// 转给入口并等它答复。一次调用独占一条控制连接。
    fn forward(&mut self, caller: Caller, kind: Kind, message: &ToWorker<'_>) {
        let sent = self.send(message);
        let limit = match kind {
            Kind::Sample(_) => SAMPLE_LIMIT,
            Kind::Action if sent => ACTION_LIMIT,
            Kind::Action => return caller.fail(&Fault::new("ERR_WORKER_IPC", "无法联系客户端").unknown()),
        };
        self.pending.push(Pending { caller, kind, limit: Timer::after(limit) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Role, testing::Directory};
    use std::os::unix::net::UnixStream as StdStream;
    use tokio::{
        io::{AsyncBufReadExt, BufReader, Lines},
        net::UnixStream,
    };
    use wataru_base::clock::within;

    /// 入口一侧收到的消息。
    struct Inbox(Lines<BufReader<UnixStream>>);

    impl Inbox {
        async fn next(&mut self) -> Value {
            serde_json::from_str(&self.0.next_line().await.unwrap().unwrap()).unwrap()
        }
    }

    struct Stage {
        session: Session,
        _directory: Directory,
    }

    impl Stage {
        fn new() -> Self {
            Self::with(None)
        }

        fn with(managed: Option<Managed>) -> Self {
            let directory = Directory::new("session");
            let pid_file = directory.path().join("client.pid");
            let identity = Identity { role: Role::Client, entry: "/core/client.js".into(), pid_file };
            let owner = Owner {
                request_id: "start-1".into(),
                route_id: "route-1".into(),
                config_revision: "v1".into(),
                supervisor_id: "supervisor".into(),
            };
            Self { session: Session::new(&identity, owner, managed), _directory: directory }
        }

        /// 拉起新的一代入口。
        fn spawn(&mut self) -> Inbox {
            let ((messages, _), child) = ipc::pair().unwrap();
            let child = StdStream::from(child);
            child.set_nonblocking(true).unwrap();
            self.session.starting();
            self.session.started(1, messages);
            Inbox(BufReader::new(UnixStream::from_std(child).unwrap()).lines())
        }

        fn listen(&mut self) -> Inbox {
            let inbox = self.spawn();
            self.session.listening(Listening {
                host: "127.0.0.1".into(),
                port: 57724,
                bound_address: "127.0.0.1".into(),
                bound_family: "IPv4".into(),
            });
            inbox
        }

        fn request(&mut self, mut request: Value) -> (Option<Stop>, Replies) {
            request["entry"] = json!("/core/client.js");
            request["pidFile"] = json!(self.session.pid_file);
            let (caller, replies) = Caller::observed(request["action"].as_str().unwrap());
            (self.session.request(&format!("{request}\n"), caller), Replies(replies))
        }

        /// 停止请求是否被接受，否则返回错误码。
        fn stop(&mut self, expected: &Value) -> Result<(), String> {
            match self.request(json!({"action": "stop", "expected": expected})) {
                (Some(_), _) => Ok(()),
                (None, mut replies) => Err(replies.next().unwrap()["error"]["code"].as_str().unwrap().into()),
            }
        }

        async fn pass(&mut self, time: Duration) {
            let run = async {
                loop {
                    self.session.until_expiry().await;
                    self.session.expire();
                }
            };
            assert!(within(time, run).await.is_none());
        }
    }

    struct Replies(mpsc::UnboundedReceiver<String>);

    impl Replies {
        fn next(&mut self) -> Option<Value> {
            self.0.try_recv().ok().map(|line| serde_json::from_str(&line).unwrap())
        }
    }

    #[tokio::test]
    async fn only_a_claimed_session_accepts_stop_while_restarting() {
        let mut stage = Stage::new();
        let _first = stage.listen();
        stage.session.state = State::Starting;
        // 首次启动尚未认领，只能由启动方撤销。
        let starting = stage.session.snapshot(None, None);
        assert_eq!(stage.stop(&starting), Err("ERR_CONFLICT".into()));
        stage.session.exited(Exit { code: Some(1), signal: None });
        stage.session.retry(Duration::from_secs(1), 1);
        let waiting = stage.session.snapshot(None, None);
        let _second = stage.spawn();
        assert_eq!(stage.stop(&waiting), Err("ERR_CONFLICT".into()));
        let restarting = stage.session.snapshot(None, None);
        assert_eq!(restarting["state"], "starting");
        assert_eq!(stage.stop(&restarting), Ok(()));
        // 其他动作始终要等监听成功。
        let (_, mut replies) = stage.request(json!({"action": "probe", "expected": restarting}));
        assert_eq!(replies.next().unwrap()["error"]["code"], "ERR_CONFLICT");
    }

    fn probe(expected: &Value) -> Value {
        json!({"action": "probe", "expected": expected, "probe": {
            "probeID": "check", "mode": "fixed", "cases": [{"caseID": "fixed", "protocol": "TCP"}],
        }})
    }

    #[tokio::test]
    async fn a_missing_or_null_probe_is_refused_before_starting_routes() {
        let mut stage = Stage::with(Some(tcp_route()));
        let mut inbox = stage.listen();
        assert_eq!(inbox.next().await["type"], "network");
        let live = stage.session.snapshot(None, None);
        let missing = json!({"action": "probe", "expected": live});
        for request in [missing, json!({"action": "probe", "expected": live, "probe": null})] {
            let (_, mut replies) = stage.request(request);
            let refused = json!({"error": {"code": "ERR_PROBE_CONFIG", "message": "无法执行链路检查"}});
            assert_eq!(replies.next(), Some(refused));
            assert_eq!(stage.session.snapshot(None, None)["outside"], json!([]));
        }
        let _sample = stage.request(json!({"action": "snapshot"}));
        assert_eq!(inbox.next().await["type"], "sample", "没有检查可转发");
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_for_the_worker_is_bounded_per_request() {
        let mut stage = Stage::new();
        let mut inbox = stage.listen();
        let live = stage.session.snapshot(None, None);
        let (_, mut sample) = stage.request(json!({"action": "snapshot"}));
        assert_eq!(inbox.next().await, json!({"type": "sample", "id": "snapshot"}));
        stage.pass(SAMPLE_LIMIT - Duration::from_millis(1)).await;
        assert_eq!(sample.next(), None);
        stage.pass(Duration::from_millis(1)).await;
        let snapshot = &sample.next().unwrap()["data"];
        assert_eq!((&snapshot["state"], snapshot.get("metrics")), (&json!("listening"), None));

        let request = probe(&live);
        let (_, mut probe) = stage.request(request.clone());
        assert_eq!(inbox.next().await, json!({"type": "probe", "id": "probe", "probe": request["probe"]}));
        stage.pass(ACTION_LIMIT).await;
        // 不应答而直接断开，同时撤销检查。
        assert_eq!(probe.0.recv().await, None);
        assert_eq!(inbox.next().await, json!({"type": "cancelProbe", "id": "probe"}));
    }

    #[tokio::test]
    async fn a_sample_that_races_with_a_stop_carries_no_stale_counts() {
        let mut stage = Stage::new();
        let _inbox = stage.listen();
        let (_, mut replies) = stage.request(json!({"action": "snapshot"}));
        stage.session.stopping();
        stage.session.receive(FromWorker::Metrics { id: "snapshot".into(), metrics: json!({"seq": 1}) });
        let snapshot = &replies.next().unwrap()["data"];
        assert_eq!((&snapshot["state"], snapshot.get("metrics")), (&json!("stopping"), None));
        assert!(snapshot.get("boundPort").is_none());
    }

    #[tokio::test]
    async fn events_cannot_claim_another_owner() {
        let mut stage = Stage::new();
        let _inbox = stage.listen();
        let forged = json!({
            "source": "client", "kind": "tunnel.opened", "message": "隧道已建立", "routeID": "backup",
            "supervisorID": "forged", "runID": "forged", "seq": 999, "configRevision": "kept",
        });
        stage.session.receive(FromWorker::Event { event: report(forged) });
        let snapshot = stage.session.snapshot(None, None);
        let event = snapshot["events"].as_array().unwrap().last().unwrap();
        assert_eq!((&event["supervisorID"], &event["runID"]), (&json!("supervisor"), &snapshot["runID"]));
        assert_eq!((&event["seq"], &event["routeID"]), (&json!(3), &json!("backup")));
        assert_eq!((&event["level"], &event["configRevision"]), (&json!("INFO"), &json!("kept")));
        assert_eq!(snapshot["cursor"], json!({"supervisorID": "supervisor", "seq": 3}));
    }

    fn tcp_route() -> Managed {
        let profile = serde_json::from_value(json!({
            "routes": [{"id": "route-1", "endpointID": "exit", "kind": "tcp", "dialHost": "192.0.2.1", "dialPort": 1}],
            "endpointID": "exit", "selectedRouteID": "route-1", "routePolicy": "automatic", "capture": {"mode": "manual"},
        }));
        let kernel = Kernel { program: "/core/program".into(), directory: "/core".into(), identity: || Value::Null };
        Managed::new(&kernel, profile.unwrap())
    }

    #[tokio::test]
    async fn a_new_worker_is_not_sent_states_older_than_its_configuration() {
        let managed = tcp_route();
        let pool = managed.pool.clone();
        let mut stage = Stage::with(Some(managed));
        // 线路在两代入口之间变化，通知还在排队。
        pool.start();
        let mut inbox = stage.spawn();
        pool.stop().await.unwrap();
        stage.pass(Duration::from_millis(1)).await;
        for (kind, state) in [("network", "ready"), ("routes", "stopped")] {
            let message = inbox.next().await;
            assert_eq!((&message["type"], &message["states"][0]["state"]), (&json!(kind), &json!(state)));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn outside_reply_follows_queued_route_changes() {
        let managed = tcp_route();
        let pool = managed.pool.clone();
        let mut stage = Stage::with(Some(managed));
        let mut inbox = stage.listen();
        assert_eq!(inbox.next().await["type"], "network");
        // 两份不同的排除项都还在排队。暂停监管循环，先让采集任务运行到完成。
        pool.start();
        pool.stop().await.unwrap();
        let request = json!({"type": "refreshOutside", "id": "request", "peer": "192.0.2.1:1"});
        stage.session.receive(serde_json::from_value(request).unwrap());
        tokio::time::sleep(Duration::from_millis(1)).await;
        stage.pass(Duration::from_millis(1)).await;
        for (kind, addresses) in [("routes", json!(["192.0.2.1"])), ("routes", json!([])), ("outside", json!([]))] {
            let message = inbox.next().await;
            assert_eq!((&message["type"], &message["states"][0]["outside"]), (&json!(kind), &addresses));
            if kind == "outside" {
                assert_eq!(message["id"], "request");
            }
        }
    }

    #[tokio::test]
    async fn outside_waiters_crossing_a_network_change_receive_only_the_new_batch() {
        let directory = Directory::new("outside");
        let guard = r#"
            echo '{"port":57725}' >&0
            read -r request && echo '{"outside":[1,["192.0.2.1"]]}' >&0
            read -r request && echo '{"outside":[2,["192.0.2.2"]]}' >&0
            read -r request && echo '{"done":null}' >&0
        "#;
        std::fs::write(directory.path().join("cloudflared-guard"), guard).unwrap();
        let profile = serde_json::from_value(json!({
            "routes": [{"id": "route-1", "endpointID": "exit", "kind": "cloudflare", "cloudflare": {
                "hostname": "edge.test", "helper": "/bin/false", "stateDir": directory.path(),
            }}],
            "endpointID": "exit", "selectedRouteID": "route-1", "routePolicy": "automatic", "capture": {"mode": "tun"},
        }));
        let kernel = Kernel { program: "/bin/sh".into(), directory: "/core".into(), identity: || Value::Null };
        let managed = Managed::new(&kernel, profile.unwrap());
        let pool = managed.pool.clone();
        let mut stage = Stage::with(Some(managed));
        stage.session.start_routes();
        let ready = stage.session.managed.as_mut().unwrap().changes.recv().await.unwrap();
        stage.session.route_update(ready);
        let mut inbox = stage.listen();
        assert_eq!(inbox.next().await["states"][0]["dialPort"], 57_725);
        let live = stage.session.snapshot(None, None);
        let request = json!({"type": "refreshOutside", "id": "pending", "peer": "127.0.0.1:57725"});
        stage.session.receive(serde_json::from_value(request).unwrap());
        // 监管循环尚未投递，旧网络的采样已全部完成。
        let sampled = async {
            while pool.snapshot()[0].outside.len() < 2 {
                tokio::task::yield_now().await;
            }
        };
        within(Duration::from_secs(5), sampled).await.unwrap();
        assert_eq!(pool.snapshot()[0].outside, ["edge.test", "192.0.2.1"]);
        let _change = stage.request(json!({"action": "networkChanged", "expected": live}));
        let read = async {
            assert_eq!(inbox.next().await["type"], "networkChanged");
            loop {
                let message = inbox.next().await;
                if message["type"] == "outside" {
                    return message;
                }
            }
        };
        let reply = tokio::select! {
            biased;
            () = stage.session.until_expiry() => panic!("未收到外层地址"),
            reply = within(Duration::from_secs(5), read) => reply.unwrap(),
        };
        pool.stop().await.unwrap();
        assert_eq!(reply["id"], "pending");
        assert_eq!(reply["states"][0]["outside"], json!(["edge.test", "192.0.2.2"]));
    }

    /// 本地 TUN 据此排除代理自己的流量。没有监听就没有需要排除的流量，过时的地址也不能再留在快照里。
    #[tokio::test]
    async fn outer_addresses_are_listed_once_and_only_while_listening() {
        let line = |id: &str, host: &str| json!({"id": id, "endpointID": "exit", "kind": "tcp", "dialHost": host, "dialPort": 1});
        let profile = serde_json::from_value(json!({
            "routes": [line("route-1", "192.0.2.1"), line("b", "relay.test"), line("c", "192.0.2.1")],
            "endpointID": "exit", "selectedRouteID": "route-1", "routePolicy": "automatic", "capture": {"mode": "manual"},
        }));
        let kernel = Kernel { program: "/core/program".into(), directory: "/core".into(), identity: || Value::Null };
        let mut stage = Stage::with(Some(Managed::new(&kernel, profile.unwrap())));
        let outside = |stage: &mut Stage| stage.session.snapshot(None, None).get("outside").cloned();
        let _first = stage.listen();
        assert_eq!(outside(&mut stage), Some(json!([])), "还没有启动的线路不会拨号");
        stage.session.start_routes();
        assert_eq!(outside(&mut stage), Some(json!(["192.0.2.1", "relay.test"])));
        stage.session.exited(Exit { code: Some(1), signal: None });
        stage.session.retry(Duration::from_secs(1), 1);
        assert_eq!(outside(&mut stage), None);
        let _second = stage.spawn();
        assert_eq!(outside(&mut stage), None);
        stage.session.stopping();
        assert_eq!(outside(&mut stage), None);

        let mut unmanaged = Stage::new();
        let _inbox = unmanaged.listen();
        assert_eq!(outside(&mut unmanaged), None);
    }

    #[tokio::test]
    async fn an_unreachable_worker_leaves_the_action_undecided() {
        let mut stage = Stage::new();
        drop(stage.listen());
        let live = stage.session.snapshot(None, None);
        // 首次写入失败后，通道才报告断开。
        while stage.session.send(&ToWorker::Sample { id: "" }) {
            tokio::task::yield_now().await;
        }
        let (_, mut replies) = stage.request(probe(&live));
        let refused = json!({"error": {"code": "ERR_WORKER_IPC", "message": "无法联系客户端", "unknown": true}});
        assert_eq!(replies.next(), Some(refused));
    }
}
