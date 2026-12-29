//! 桌面会话：实例状态、归属核对、事件记录、配置切换，以及转给入口的请求。
//!
//! 全部方法同步执行，由监管循环独占调用。进程和事件的归属都在这里填写，不采信入口或调用方给出的值。
//!
//! 切换配置分两步：入口先准备候选配置并确认新线路可用，监管者再要求它生效。只有收到入口的确认，监管者才更换
//! 自己保存的配置和标识；入口在此之前退出时，仍以原来的配置重启。

use crate::{
    Kernel, Role,
    channel::Caller,
    instance::Identity,
    journal::{Cursor, Journal, Page},
    messages::{Claim, FromWorker, Listening, Report, ToWorker},
    work::{Setup, Work},
    worker::Exit,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    future::poll_fn,
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, SystemTime},
};
use tokio::sync::mpsc;
use uuid::Uuid;
use wataru_base::{
    Fault, Result,
    clock::{Tick, Timer, iso, iso_now},
};
use wataru_config::{Change, Configuration, Plan, RouteState, RouteStatus, Selection};
use wataru_process::ipc;
use wataru_transports::{Carrier, Components, Line, Pool, Program};

/// 等入口交出一份采样。到期仍返回快照，只是不带计量：没有采样不等于计数为零。
const SAMPLE_LIMIT: Duration = Duration::from_secs(3);
/// 等入口完成检查或其他动作。
const ACTION_LIMIT: Duration = Duration::from_secs(240);
/// 等新线路可用的期限，请求没有写明时使用。
const SWITCH_LIMIT: Duration = Duration::from_secs(30);
/// 入口自己会按期限结束准备，这里多等一会儿，只防备它没有应答。
const MARGIN: Duration = Duration::from_secs(5);
/// 等待期间向调用方报告仍在进行的间隔，短于控制通信的空闲期限。
const PULSE: Duration = Duration::from_secs(3);
/// 出口连接器在线路池里的标识。
const CONNECTOR: &str = "connector";

/// 启动请求与监管者的标识。切换配置后，除监管者标识外都换成那次请求给出的值。
#[derive(Clone, Serialize)]
pub struct Owner {
    #[serde(rename = "requestID")]
    pub request_id: String,
    /// 默认出口所选的线路，本机直连时为空串。
    #[serde(rename = "routeID")]
    pub route_id: String,
    #[serde(rename = "configRevision")]
    pub config_revision: String,
    #[serde(rename = "supervisorID")]
    pub supervisor_id: String,
}

/// 线路组件与入口并列监管：组件重启或端口变化不影响本地监听和其他连接。
struct Lines {
    pool: Pool,
    changes: mpsc::UnboundedReceiver<Vec<RouteStatus>>,
}

impl Lines {
    fn new(kernel: &Kernel) -> Self {
        let guard = Program { path: kernel.program.clone(), args: vec!["cloudflared-guard".into()] };
        let (updates, changes) = mpsc::unbounded_channel();
        let pool = Pool::new(guard, move |states| {
            let _ = updates.send(states);
        });
        Self { pool, changes }
    }
}

/// 本地入口的运行配置。
struct Client {
    /// 最近确认生效的配置，入口换代时沿用。
    plan: Plan,
    components: Components,
    network_id: Option<String>,
    /// 本机桥身份，含私钥。监管者一生不变，入口换代沿用。
    identity: Option<Value>,
    /// 生效的配置用到的线路编号。
    lines: Vec<u64>,
    /// 已经换下、仍有连接在使用的线路。
    draining: HashSet<u64>,
    candidate: Option<Candidate>,
    /// 各次线路检查占用的线路。
    checking: Vec<(String, u64)>,
    /// 入口换过几次配置，由它报告。
    generation: u64,
}

/// 正在切换到的配置。
struct Candidate {
    /// 也是调用方和入口使用的请求标识。
    id: String,
    plan: Plan,
    components: Components,
    lines: Vec<u64>,
    owner: Owner,
    /// 已经要求入口生效，此后不能取消，只能等结果。
    committing: bool,
}

impl Client {
    /// 是否还要保留这条线路的组件。
    fn needs(&self, line: u64) -> bool {
        let candidate = self.candidate.as_ref().is_some_and(|candidate| candidate.lines.contains(&line));
        let checking = self.checking.iter().any(|(_, checked)| *checked == line);
        self.lines.contains(&line) || self.draining.contains(&line) || candidate || checking
    }
}

/// 通过核对的停止请求。应答要等全部子进程退出。
pub struct Stop {
    pub caller: Caller,
    pub cursor: Option<Cursor>,
}

/// 切换配置的请求。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Apply {
    /// 只判断代价，不做任何改变。
    #[serde(default)]
    compare: bool,
    #[serde(rename = "requestID", default)]
    request_id: String,
    #[serde(rename = "routeID", default)]
    route_id: String,
    #[serde(default)]
    config_revision: String,
    configuration: Value,
    #[serde(default)]
    components: Components,
    /// 即使配置相同也重新读取身份和规则。
    #[serde(default)]
    reload: bool,
    limit_ms: Option<u64>,
}

/// 单独检查一条线路的请求。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CheckRoute {
    #[serde(rename = "routeID")]
    route_id: String,
    configuration: Value,
    #[serde(default)]
    components: Components,
    limit_ms: Option<u64>,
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

/// 正在切换到的选择，供界面在重新打开后仍能显示。
#[derive(Serialize)]
struct Switching<'a> {
    #[serde(rename = "requestID")]
    request_id: &'a str,
    #[serde(rename = "routeID")]
    route_id: &'a str,
}

/// 出口连接器此刻的状态。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ConnectorStatus {
    state: RouteState,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_at: Option<String>,
    generation: u64,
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
    /// 这一代入口换过几次配置。
    #[serde(skip_serializing_if = "Option::is_none")]
    generation: Option<u64>,
    /// 最近确认生效的选择。界面重新打开后以它为准，不以磁盘上的为准。
    #[serde(skip_serializing_if = "Option::is_none")]
    selection: Option<&'a Selection>,
    /// 生效的配置会用到的线路，所选线路在最前。
    #[serde(rename = "routeIDs", skip_serializing_if = "Option::is_none")]
    route_ids: Option<Vec<&'a str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    switching: Option<Switching<'a>>,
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
    connector: Option<ConnectorStatus>,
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
    /// 下一次报告仍在进行的时间。
    pulse: Option<Timer>,
}

enum Kind {
    /// 快照所需的采样，答复时从游标处附上事件。
    Sample(Option<Cursor>),
    Action,
    /// 检查一条线路，完成后释放为它启动的组件。
    Check,
    /// 切换配置，答复时附上新的快照。
    Apply(Option<Cursor>),
}

/// 当前一代入口。
struct Current {
    pid: u32,
    messages: ipc::Sender,
    /// 只在本代入口仍然存活时投递。排队的是等待采集的请求，不是可能已因切网失效的结果。
    outside: Vec<Pin<Box<dyn Future<Output = ()> + Send>>>,
}

pub struct Session {
    role: Role,
    entry: String,
    pid_file: String,
    rules_file: String,
    owner: Owner,
    lines: Lines,
    /// 出口没有选路配置。
    client: Option<Client>,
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

/// 必须重新启动入口才能满足的请求。
fn restart_required(message: impl Into<String>) -> Fault {
    Fault::new("ERR_RESTART_REQUIRED", message.into())
}

impl Session {
    /// 核对配置并登记线路。会用到的线路立即开始启动组件。
    pub fn new(kernel: &Kernel, identity: &Identity, owner: Owner, work: Work) -> Result<Self> {
        let state_dir = identity.pid_file.parent().expect("PID 文件位于状态目录中");
        let pool = Lines::new(kernel);
        let role = work.role();
        let client = match work {
            Work::Client(setup) => {
                let Setup { configuration, components, network_id } = *setup;
                let plan = Plan::new(configuration)?;
                // 只为需要系统扩展的会话生成，也不分发给线路组件。
                let identity = plan.configuration().capture.uses_extension().then(kernel.identity);
                // 线路池还是空的，没有组件会占着登录目录。
                let prepared = pool.pool.prepare(Line::all(&plan, &components)?, plan.needs_routes());
                let lines = prepared.expect("首次启动没有冲突的线路");
                Some(Client {
                    plan,
                    components,
                    network_id,
                    identity,
                    lines,
                    draining: HashSet::new(),
                    candidate: None,
                    checking: Vec::new(),
                    generation: 1,
                })
            }
            Work::Server(exit) => {
                if let Some(connector) = exit.connector {
                    let carrier = Carrier::Connector(connector);
                    let line = Line { id: CONNECTOR.into(), endpoint_id: String::new(), carrier };
                    pool.pool.prepare(vec![line], true).expect("连接器不使用 UU 登录目录");
                }
                None
            }
        };
        Ok(Self {
            role,
            entry: identity.entry.clone(),
            pid_file: identity.pid_file.to_string_lossy().into_owned(),
            rules_file: state_dir.join("rules.json").to_string_lossy().into_owned(),
            owner,
            lines: pool,
            client,
            journal: Journal::open(state_dir, role),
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
        })
    }

    /// 全部线路组件。停机时与入口一起停止。
    pub fn pool(&self) -> Pool {
        self.lines.pool.clone()
    }

    fn record(&mut self, event: Report) {
        let mut row = report(json!({"at": iso_now(), "level": "INFO", "source": "daemon"}));
        // 业务连接可能没有经过任何线路，此时不能记到所选线路上。
        let unrouted = event.get("source").is_some_and(|source| source == "client");
        row.extend(event);
        let route = &self.owner.route_id;
        if !unrouted && !route.is_empty() && row.get("routeID").is_none_or(Value::is_null) {
            row.insert("routeID".into(), route.clone().into());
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
        let pool = &self.lines.pool;
        let client = self.client.as_ref();
        let listening = self.state == State::Listening;
        let connector = self.routes.iter().find(|_| client.is_none()).map(|route| ConnectorStatus {
            state: route.state,
            code: route.code.clone(),
            retry_at: route.retry_at.clone(),
            generation: route.component_generation,
        });
        let switching = client.and_then(|client| client.candidate.as_ref()).map(|candidate| Switching {
            request_id: &candidate.owner.request_id,
            route_id: &candidate.owner.route_id,
        });
        json!(Snapshot {
            owner: &self.owner,
            state: self.state,
            run_id: self.run_id.as_deref(),
            seq: self.snapshots,
            pid: std::process::id(),
            child_pid: self.worker.as_ref().map(|worker| worker.pid),
            restart_count: self.restart_count,
            retry_at: self.retry_at.as_deref(),
            generation: client.filter(|_| listening).map(|client| client.generation),
            selection: client.map(|client| &client.plan.configuration().selection),
            route_ids: client.map(|client| client.plan.routes().iter().map(|route| route.id.as_str()).collect()),
            switching,
            outside: client.filter(|_| listening).map(|_| outside(&pool.snapshot())),
            last_exit: self.last_exit.as_ref(),
            bound: self.bound.as_ref(),
            metrics,
            transport: pool.session(&self.owner.route_id),
            connector,
            bridge: self.bridge.as_ref().filter(|_| listening),
            page: self.journal.read(cursor),
        })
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
        self.note(json!({"kind": "service.starting", "message": format!("正在启动{}", self.role.title())}));
    }

    /// 入口已派生。先交给它运行配置，再接受其他消息。
    pub fn started(&mut self, pid: u32, messages: ipc::Sender) {
        if let Some(client) = &mut self.client {
            client.generation = 1;
            messages.send(&ToWorker::Configure {
                configuration: client.plan.configuration(),
                states: &self.lines.pool.snapshot(),
                rules_file: &self.rules_file,
                network_id: client.network_id.as_deref(),
                bridge_port: self.bridge.as_ref().map(|bridge| &bridge["bridgePort"]),
                bridge_identity: client.identity.as_ref(),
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

    /// 进程已退出，保留本代归属，等通道中最后的诊断事件读尽。
    pub fn draining(&mut self) {
        self.bound = None;
        self.worker = None;
    }

    pub fn exited(&mut self, exit: Exit) {
        self.draining();
        self.last_exit = Some(LastExit { code: exit.code, signal: exit.signal, at: iso_now() });
        if self.state != State::Stopping {
            let message = format!("{}异常退出", self.role.title());
            self.note(json!({"kind": "service.exited", "level": "ERROR", "message": message}));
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

    /// 启动还没有启动的线路组件。重复调用没有作用。
    fn start_routes(&mut self) {
        self.lines.pool.start();
        // 随后发给入口的消息以新状态为前提。
        self.absorb_routes();
    }

    /// 停止不再需要的线路组件。
    fn release_routes(&mut self) {
        if let Some(client) = &self.client {
            self.lines.pool.retain(|line| client.needs(line));
            self.absorb_routes();
        }
    }

    /// 处理线路池已经通知的变化。
    fn absorb_routes(&mut self) {
        while let Ok(update) = self.lines.changes.try_recv() {
            self.route_update(update);
        }
    }

    fn route_update(&mut self, states: Vec<RouteStatus>) {
        if self.client.is_some() {
            self.send(&ToWorker::Routes { states: &states });
        }
        for route in &states {
            let old = self.routes.iter().find(|old| old.line == route.line);
            let unchanged = match old {
                Some(old) => milestones(old) == milestones(route),
                // 只登记过、从未启动的线路。
                None => route.state == RouteState::Stopped,
            };
            if unchanged {
                continue;
            }
            let kind = name(route.kind);
            let session = route.uu.as_ref().map(|uu| uu.session.clone());
            let steps = [Some(kind.clone()), Some(name(route.state)), session, route.path.clone(), route.code.clone()];
            let level = if route.code.is_some() { "WARN" } else { "INFO" };
            let message = steps.into_iter().flatten().collect::<Vec<_>>().join(" · ");
            let (source, event) = match self.client {
                Some(_) => (kind, "route.state"),
                None => (CONNECTOR.to_owned(), "connector.state"),
            };
            self.note(json!({
                "source": source, "routeID": self.client.as_ref().map(|_| &route.id), "kind": event,
                "code": route.code, "level": level, "message": message,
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
            FromWorker::Connected { route_id, dial_port } => self.lines.pool.connected(&route_id, dial_port),
            FromWorker::RefreshOutside { id, peer } => {
                if let Some(worker) = &mut self.worker {
                    let (sample, messages) = (self.lines.pool.refresh_for(peer), worker.messages.clone());
                    worker.outside.push(Box::pin(async move {
                        let states = sample.await;
                        messages.send(&ToWorker::Outside { id: &id, states: states.as_deref() });
                    }));
                }
            }
            FromWorker::Released { line } => {
                if let Some(client) = &mut self.client {
                    client.draining.remove(&line);
                    self.release_routes();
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
            FromWorker::Prepared { id } => self.commit(&id),
            FromWorker::Applied { id, generation, lines } => self.applied(&id, generation, lines),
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
        // 被放弃的切换也会得到入口的应答，此时已经没有人等它。
        if error.is_some() {
            self.drop_candidate(id);
        }
        let Some(pending) = self.take(id) else { return };
        if let Kind::Check = pending.kind {
            self.finish_check(id);
        }
        match error {
            Some(error) => pending.caller.reject(error),
            None => pending.caller.succeed(data),
        }
    }

    /// 入口已退出，结束仍在等它的请求。
    fn finish_requests(&mut self) {
        let exited = Fault::new("ERR_WORKER_EXIT", format!("{}已退出", self.role.title()));
        let committing = self.client.as_mut().and_then(|client| {
            client.draining.clear();
            client.checking.clear();
            client.candidate.take()
        });
        let committing = committing.filter(|candidate| candidate.committing);
        for Pending { caller, kind, .. } in std::mem::take(&mut self.pending) {
            match kind {
                Kind::Sample(cursor) => self.reply_snapshot(caller, cursor.as_ref(), None),
                // 入口可能已经生效，只是没有来得及确认。它会以原来的配置重启，调用方要重新核对。
                Kind::Apply(_) if committing.as_ref().is_some_and(|candidate| candidate.id == caller.id) => {
                    caller.fail(&exited.clone().unknown());
                }
                Kind::Action | Kind::Check | Kind::Apply(_) => caller.fail(&exited),
            }
        }
        if self.state != State::Absent {
            self.release_routes();
        }
    }

    /// 持续处理线路变化和事件落盘，直到请求到期。应答前由监管循环核实入口仍然存活。
    pub async fn until_expiry(&mut self) {
        while let Some(update) = poll_fn(|cx| self.poll_next(cx)).await {
            self.route_update(update);
        }
    }

    /// 新的线路状态，或者有请求到期。
    fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<Vec<RouteStatus>>> {
        if let Poll::Ready(Some(update)) = self.lines.changes.poll_recv(cx) {
            return Poll::Ready(Some(update));
        }
        // 采集期间的线路通知仍含旧的排除项。先交完这些通知，再核对并投递采集结果。
        if self.lines.changes.is_empty()
            && let Some(worker) = &mut self.worker
        {
            worker.outside.retain_mut(|reply| reply.as_mut().poll(cx).is_pending());
        }
        if self.journal.poll_due(cx).is_ready() {
            self.journal.flush();
        }
        for Pending { caller, pulse, .. } in &mut self.pending {
            while pulse.as_mut().is_some_and(|pulse| pulse.poll_expired(cx).is_ready()) {
                caller.progress(json!({"stage": "TRANSPORT"}));
                *pulse = Some(Timer::after(PULSE));
            }
        }
        // 入口已退出时由退避或停机结束请求，不能因采样超时而仍报告监听中。
        if self.worker.is_some() && self.pending.iter_mut().any(|pending| pending.limit.poll_expired(cx).is_ready()) {
            return Poll::Ready(None);
        }
        Poll::Pending
    }

    /// 结束已经到期的请求。
    pub fn expire(&mut self) {
        let now = Tick::now();
        while let Some(index) = self.pending.iter().position(|pending| pending.limit.deadline() <= now) {
            let Pending { caller, kind, .. } = self.pending.remove(index);
            match kind {
                Kind::Sample(cursor) => self.reply_snapshot(caller, cursor.as_ref(), None),
                // 不应答而直接断开：动作是否生效已经无法确定。
                Kind::Action => _ = self.send(&ToWorker::Cancel { id: &caller.id }),
                Kind::Check | Kind::Apply(_) => {
                    let late = Fault::timed_out("等待新线路可用超时");
                    // 还没有要求生效的切换可以确定没有发生。
                    let undecided = self.is_committing(&caller.id);
                    self.cancel(&caller.id);
                    caller.fail(&if undecided { late.unknown() } else { late });
                }
            }
        }
    }

    fn is_committing(&self, id: &str) -> bool {
        let candidate = self.client.as_ref().and_then(|client| client.candidate.as_ref());
        candidate.is_some_and(|candidate| candidate.id == id && candidate.committing)
    }

    /// 放弃一次检查或还没有生效的切换。
    fn cancel(&mut self, id: &str) {
        self.send(&ToWorker::Cancel { id });
        self.drop_candidate(id);
        self.finish_check(id);
    }

    /// 丢弃还没有要求生效的候选配置，连同只为它启动的线路。
    fn drop_candidate(&mut self, id: &str) {
        let Some(client) = &mut self.client else { return };
        if client.candidate.take_if(|candidate| candidate.id == id).is_some() {
            self.release_routes();
        }
    }

    fn finish_check(&mut self, id: &str) {
        let Some(client) = &mut self.client else { return };
        let before = client.checking.len();
        client.checking.retain(|(check, _)| check != id);
        if client.checking.len() != before {
            self.release_routes();
        }
    }

    /// 调用方已离开。只撤销它自己的检查或切换，不停止代理，也不影响其他调用。
    pub fn abandon(&mut self, id: &str) {
        let waiting = |pending: &Pending| pending.caller.id == id && !matches!(pending.kind, Kind::Sample(_));
        if self.pending.iter().any(waiting) {
            self.take(id);
            // 已经要求生效的切换不能撤销，仍要等入口确认才能更换保存的配置。
            if !self.is_committing(id) {
                self.cancel(id);
            }
        }
    }

    /// 处理一条桌面请求。通过核对的停止请求交回给监管循环执行。
    ///
    /// 核对归属与执行动作在同一次调用中完成。中途让出会让过时的“停止重试”停掉已经恢复的实例。
    pub fn request(&mut self, text: &str, caller: Caller) -> Option<Stop> {
        let Ok(mut request) = serde_json::from_str::<Value>(text) else {
            caller.fail(&Fault::new("ERR_CONTROL", "监管请求无法识别").unknown());
            return None;
        };
        if request["entry"] != self.entry || request["pidFile"] != self.pid_file {
            caller.fail(&Fault::new("ERR_OWNER", "监管入口不匹配").unknown());
            return None;
        }
        let cursor = Cursor::parse(&request["cursor"]);
        let action = request["action"].as_str().unwrap_or_default().to_owned();
        if action == "snapshot" {
            if self.state == State::Listening {
                let id = caller.id.clone();
                self.forward(caller, Kind::Sample(cursor), &ToWorker::Sample { id: &id });
            } else {
                caller.succeed(self.snapshot(cursor.as_ref(), None));
            }
            return None;
        }
        if !self.accepts(&request["expected"], &action) {
            caller.fail(&Fault::new("ERR_CONFLICT", "监听状态已变化，请刷新后再试"));
            return None;
        }
        let id = caller.id.clone();
        match action.as_str() {
            "stop" => return Some(Stop { caller, cursor }),
            _ if self.client.is_none() => caller.fail(&Fault::new("ERR_ACTION", "未知监管操作")),
            "probe" => {
                let Some(probe) = request["probe"].as_object() else {
                    caller.fail(&Fault::new("ERR_PROBE_CONFIG", "无法执行链路检查"));
                    return None;
                };
                // 纯直连的配置平时不启动线路，检查时才需要。
                self.start_routes();
                self.forward(caller, Kind::Action, &ToWorker::Probe { id: &id, probe });
            }
            "apply" => {
                let parsed = Apply::deserialize(request["apply"].take());
                match parsed.map_err(|error| Fault::new("ERR_CONTROL", format!("无法识别切换请求：{error}"))) {
                    Ok(apply) if apply.compare => match self.compare(apply) {
                        Ok(answer) => caller.succeed(answer),
                        Err(fault) => caller.fail(&fault),
                    },
                    Ok(apply) => self.apply(caller, cursor, apply),
                    Err(fault) => caller.fail(&fault),
                }
            }
            "checkRoute" => {
                let parsed = CheckRoute::deserialize(request["check"].take());
                match parsed.map_err(|error| Fault::new("ERR_CONTROL", format!("无法识别检查请求：{error}"))) {
                    Ok(check) => self.check(caller, check),
                    Err(fault) => caller.fail(&fault),
                }
            }
            "disconnect" => {
                let tunnel_id = request["tunnelID"].as_str().unwrap_or_default();
                self.forward(caller, Kind::Action, &ToWorker::Disconnect { id: &id, tunnel_id });
            }
            "networkChanged" => {
                let network_id = request["networkID"].as_str();
                self.network_changed(network_id);
                self.forward(caller, Kind::Action, &ToWorker::NetworkChanged { id: &id, network_id });
            }
            "clearLearning" => self.forward(caller, Kind::Action, &ToWorker::ClearLearning { id: &id }),
            "reloadRules" => self.forward(caller, Kind::Action, &ToWorker::ReloadRules { id: &id }),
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

    /// 换成另一份配置的代价，以及它需要的线路。
    fn cost(&self, configuration: Value, components: &Components) -> Result<(Plan, Vec<Line>, Change)> {
        let client = self.client.as_ref().expect("只有入口接受此动作");
        let plan = Plan::new(Configuration::parse(configuration)?)?;
        let lines = Line::all(&plan, components)?;
        let change = match client.plan.change(&plan) {
            // 应用换了位置或登录目录时，配置相同也要换组件。
            Change::None if *components != client.components => Change::Live,
            Change::Live if self.lines.pool.occupied(&lines).is_some() && plan.needs_routes() => {
                Change::Restart(vec!["uu"])
            }
            change => change,
        };
        Ok((plan, lines, change))
    }

    fn compare(&self, apply: Apply) -> Result<Value> {
        let (_, _, change) = self.cost(apply.configuration, &apply.components)?;
        let (change, reasons) = match change {
            Change::None if apply.reload => ("live", Vec::new()),
            Change::None => ("none", Vec::new()),
            Change::Live => ("live", Vec::new()),
            Change::Restart(reasons) => ("restart", reasons),
        };
        Ok(json!({"change": change, "reasons": reasons}))
    }

    /// 切换到另一份配置。监听和已有连接都不受影响，失败时原来的配置照常使用。
    fn apply(&mut self, caller: Caller, cursor: Option<Cursor>, apply: Apply) {
        let id = caller.id.clone();
        let result = self.begin_switch(&id, apply);
        match result {
            Ok(Some(limit)) => {
                let pulse = Some(Timer::after(PULSE));
                self.pending.push(Pending { caller, kind: Kind::Apply(cursor), limit: Timer::after(limit), pulse });
            }
            Ok(None) => caller.succeed(self.snapshot(cursor.as_ref(), None)),
            Err(fault) => caller.fail(&fault),
        }
    }

    /// 开始切换，返回等待入口的期限。配置没有实质变化时直接采用新的标识，返回 `None`。
    fn begin_switch(&mut self, id: &str, apply: Apply) -> Result<Option<Duration>> {
        let (plan, lines, change) = self.cost(apply.configuration, &apply.components)?;
        if apply.request_id.is_empty() || apply.config_revision.is_empty() || apply.route_id != plan.route_id() {
            return Err(Fault::new("ERR_CONFIG", "切换请求的标识与配置不一致"));
        }
        let owner = Owner {
            request_id: apply.request_id,
            route_id: apply.route_id,
            config_revision: apply.config_revision,
            supervisor_id: self.owner.supervisor_id.clone(),
        };
        if self.client.as_ref().and_then(|client| client.candidate.as_ref()).is_some_and(|known| known.committing) {
            return Err(Fault::new("ERR_CONFLICT", "上一次切换正在生效，请刷新后再试"));
        }
        match change {
            Change::Restart(reasons) if reasons == ["uu"] => {
                let message = "同一个 UU 登录同时只能连接一台设备，需要先断开正在使用的 UU 线路";
                return Err(restart_required(message));
            }
            Change::Restart(reasons) => {
                let message = format!("这些设置要重新启动入口才能生效：{}", reasons.join("、"));
                return Err(restart_required(message));
            }
            Change::None if !apply.reload => {
                // 仍在准备的旧请求已经过时。
                self.supersede();
                let client = self.client.as_mut().expect("只有入口接受此动作");
                client.plan = plan;
                self.adopt(owner);
                return Ok(None);
            }
            Change::None | Change::Live => {}
        }
        self.supersede();
        let prepared = self.lines.pool.prepare(lines, plan.needs_routes());
        let numbers = prepared.map_err(|occupied| restart_required(occupied.to_string()))?;
        self.absorb_routes();
        let limit = apply.limit_ms.map_or(SWITCH_LIMIT, Duration::from_millis);
        let sent = self.send(&ToWorker::Prepare {
            id,
            configuration: plan.configuration(),
            states: &self.lines.pool.snapshot(),
            reload: apply.reload,
            limit_ms: limit.as_millis() as u64,
        });
        let client = self.client.as_mut().expect("只有入口接受此动作");
        client.candidate = Some(Candidate {
            id: id.to_owned(),
            plan,
            components: apply.components,
            lines: numbers,
            owner,
            committing: false,
        });
        if !sent {
            self.drop_candidate(id);
            return Err(Fault::new("ERR_WORKER_IPC", format!("无法联系{}", self.role.title())));
        }
        Ok(Some(limit + MARGIN))
    }

    /// 后来的选择取代还没有生效的切换。
    fn supersede(&mut self) {
        let candidate = self.client.as_ref().and_then(|client| client.candidate.as_ref());
        let Some(id) = candidate.map(|candidate| candidate.id.clone()) else { return };
        self.cancel(&id);
        if let Some(pending) = self.take(&id) {
            pending.caller.fail(&Fault::new("ERR_SUPERSEDED", "已被新的选择取代"));
        }
    }

    /// 入口已经确认新线路可用，要求它生效。
    fn commit(&mut self, id: &str) {
        let waiting = self.client.as_ref().and_then(|client| client.candidate.as_ref());
        // 调用方在此期间离开或改了主意，入口已经收到取消。
        if waiting.is_none_or(|candidate| candidate.id != id) {
            return;
        }
        // 没有送出的要求不会生效，入口的退出随后会结束这次切换。
        let committing = self.send(&ToWorker::Commit { id });
        if let Some(candidate) = self.client.as_mut().and_then(|client| client.candidate.as_mut()) {
            candidate.committing = committing;
        }
    }

    /// 新配置已经生效。从此以它为准，包括入口异常退出之后的重启。
    fn applied(&mut self, id: &str, generation: u64, active: Vec<u64>) {
        let Some(client) = &mut self.client else { return };
        let Some(candidate) = client.candidate.take_if(|candidate| candidate.id == id) else { return };
        let Candidate { plan, components, lines, owner, .. } = candidate;
        client.draining = active.into_iter().filter(|line| !lines.contains(line)).collect();
        (client.plan, client.components, client.lines, client.generation) = (plan, components, lines, generation);
        self.adopt(owner);
        self.release_routes();
        let Some(Pending { caller, kind: Kind::Apply(cursor), limit, .. }) = self.take(id) else { return };
        if self.worker.is_some() {
            caller.succeed(self.snapshot(cursor.as_ref(), None));
        } else {
            // 入口刚生效就退出。与采样一样等到退避或停机，不能报告已经不存在的监听。
            self.pending.push(Pending { caller, kind: Kind::Sample(cursor), limit, pulse: None });
        }
    }

    /// 实例改用这次请求给出的标识。
    fn adopt(&mut self, owner: Owner) {
        self.owner = owner;
    }

    /// 单独检查一条线路，它不必属于正在使用的配置。
    fn check(&mut self, caller: Caller, check: CheckRoute) {
        let id = caller.id.clone();
        let started = (|| {
            let configuration = Configuration::parse(check.configuration)?.focused(&check.route_id);
            let plan = Plan::new(configuration)?;
            let occupied = |_| {
                let message = "同一个 UU 登录同时只能连接一台设备，请先断开正在使用的 UU 线路再检查";
                Fault::new("ERR_UU_ALREADY_RUNNING", message).with_route(&check.route_id)
            };
            let numbers = self.lines.pool.prepare(Line::all(&plan, &check.components)?, true).map_err(occupied)?;
            Ok::<_, Fault>((plan, numbers))
        })();
        let (plan, numbers) = match started {
            Ok(started) => started,
            Err(fault) => return caller.fail(&fault),
        };
        let client = self.client.as_mut().expect("只有入口接受此动作");
        client.checking.extend(numbers.into_iter().map(|line| (id.clone(), line)));
        self.absorb_routes();
        let limit = check.limit_ms.map_or(SWITCH_LIMIT, Duration::from_millis);
        let message = ToWorker::Check {
            id: &id,
            configuration: plan.configuration(),
            states: &self.lines.pool.snapshot(),
            limit_ms: limit.as_millis() as u64,
        };
        if self.send(&message) {
            let (limit, pulse) = (Timer::after(limit + MARGIN), Some(Timer::after(PULSE)));
            self.pending.push(Pending { caller, kind: Kind::Check, limit, pulse });
        } else {
            self.finish_check(&id);
            caller.fail(&Fault::new("ERR_WORKER_IPC", format!("无法联系{}", self.role.title())));
        }
    }

    fn network_changed(&mut self, network_id: Option<&str>) {
        self.absorb_routes();
        // 下一代入口沿用新的网络标识。
        let client = self.client.as_mut().expect("只有入口接受此动作");
        client.network_id = network_id.map(str::to_owned);
        // 通知入口之前就要使旧网络的采集失效，只有等待新采集完成可以异步进行。
        tokio::spawn(self.lines.pool.network_changed());
    }

    /// 转给入口并等它答复。一次调用独占一条控制连接。
    fn forward(&mut self, caller: Caller, kind: Kind, message: &ToWorker<'_>) {
        let sent = self.send(message);
        let limit = match kind {
            Kind::Sample(_) => SAMPLE_LIMIT,
            _ if sent => ACTION_LIMIT,
            _ => {
                let lost = Fault::new("ERR_WORKER_IPC", format!("无法联系{}", self.role.title()));
                return caller.fail(&lost.unknown());
            }
        };
        self.pending.push(Pending { caller, kind, limit: Timer::after(limit), pulse: None });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{testing::Directory, work::Exit as ServerExit};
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
        /// 直连的配置不启动线路。
        fn new() -> Self {
            Self::with(client(&["192.0.2.1"], "direct"))
        }

        fn with(work: Work) -> Self {
            let program = "/core/program".into();
            Self::by(&Kernel { program, directory: "/core".into(), identity: || Value::Null }, work)
        }

        fn by(kernel: &Kernel, work: Work) -> Self {
            let directory = Directory::new("session");
            let pid_file = directory.path().join("client.pid");
            let identity = Identity { role: Role::Client, entry: "/core/client.js".into(), pid_file };
            let owner = Owner {
                request_id: "start-1".into(),
                route_id: work.route_id().unwrap(),
                config_revision: "v1".into(),
                supervisor_id: "supervisor".into(),
            };
            Self { session: Session::new(kernel, &identity, owner, work).unwrap(), _directory: directory }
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

    /// 每个地址一条直接拨号的线路，标识为 `route-1` 起，第一条是所选线路。
    fn client(hosts: &[&str], mode: &str) -> Work {
        let route = |(index, host): (usize, &&str)| json!({"id": format!("route-{}", index + 1), "endpointID": "exit", "kind": "tcp", "dialHost": host, "dialPort": 1});
        let routes: Vec<_> = hosts.iter().enumerate().map(route).collect();
        let configuration = json!({
            "version": 2, "endpoints": [{"id": "exit"}], "routes": routes, "selection": {"routeID": "route-1"},
            "policy": {"mode": mode},
        });
        let configuration = Configuration::parse(configuration).unwrap();
        Work::Client(Box::new(Setup { configuration, components: Components::default(), network_id: None }))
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
        let mut stage = Stage::new();
        let mut inbox = stage.listen();
        assert_eq!(inbox.next().await["type"], "configure");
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
        assert_eq!(inbox.next().await["type"], "configure");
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
        assert_eq!(inbox.next().await["type"], "routes", "直连的配置到检查时才启动线路");
        assert_eq!(inbox.next().await, json!({"type": "probe", "id": "probe", "probe": request["probe"]}));
        stage.pass(ACTION_LIMIT).await;
        // 不应答而直接断开，同时撤销检查。
        assert_eq!(probe.0.recv().await, None);
        assert_eq!(inbox.next().await, json!({"type": "cancel", "id": "probe"}));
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

    #[tokio::test]
    async fn a_new_worker_is_not_sent_states_older_than_its_configuration() {
        let mut stage = Stage::new();
        let pool = stage.session.pool();
        // 线路在两代入口之间变化，通知还在排队。
        pool.start();
        let mut inbox = stage.spawn();
        pool.stop().await.unwrap();
        stage.pass(Duration::from_millis(1)).await;
        for (kind, state) in [("configure", "ready"), ("routes", "stopped")] {
            let message = inbox.next().await;
            assert_eq!((&message["type"], &message["states"][0]["state"]), (&json!(kind), &json!(state)));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn outside_reply_follows_queued_route_changes() {
        let mut stage = Stage::new();
        let pool = stage.session.pool();
        let mut inbox = stage.listen();
        assert_eq!(inbox.next().await["type"], "configure");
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
        let configuration = json!({
            "version": 2, "endpoints": [{"id": "exit"}], "selection": {"routeID": "route-1"},
            "routes": [{
                "id": "route-1", "endpointID": "exit", "kind": "cloudflare", "cloudflare": {"hostname": "edge.test"},
            }],
            "policy": {"mode": "proxy"}, "capture": {"mode": "tun", "mtu": 1280},
        });
        let access = json!({"helper": "/bin/false", "stateDir": directory.path()});
        let work = Work::Client(Box::new(Setup {
            configuration: Configuration::parse(configuration).unwrap(),
            components: serde_json::from_value(json!({"cloudflare": access})).unwrap(),
            network_id: None,
        }));
        let kernel = Kernel { program: "/bin/sh".into(), directory: "/core".into(), identity: || Value::Null };
        let mut stage = Stage::by(&kernel, work);
        let pool = stage.session.pool();
        let ready = async {
            loop {
                let states = stage.session.lines.changes.recv().await.unwrap();
                if states[0].state == RouteState::Ready {
                    return states;
                }
            }
        };
        let ready = within(Duration::from_secs(5), ready).await.unwrap();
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

    /// 入口确认切换之后立即退出，确认与退出一前一后到达。换用的配置要留给重启，应答也不能说它还在监听。
    #[tokio::test]
    async fn a_switch_confirmed_by_a_dying_worker_is_kept_but_not_reported_as_listening() {
        let mut stage = Stage::with(client(&["192.0.2.1", "192.0.2.2"], "proxy"));
        let mut inbox = stage.listen();
        assert_eq!(inbox.next().await["type"], "configure");
        let live = stage.session.snapshot(None, None);
        let mut configuration = json!(stage.session.client.as_ref().unwrap().plan.configuration());
        configuration["selection"] = json!({"routeID": "route-2"});
        let apply = json!({
            "requestID": "switch", "routeID": "route-2", "configRevision": "v2", "configuration": configuration,
        });
        let (_, mut replies) = stage.request(json!({"action": "apply", "expected": live, "apply": apply}));
        let receive = |stage: &mut Stage, message: Value| {
            stage.session.receive(serde_json::from_value(message).unwrap());
        };
        receive(&mut stage, json!({"type": "prepared", "id": "apply"}));
        stage.session.draining();
        receive(&mut stage, json!({"type": "applied", "id": "apply", "generation": 2, "lines": [2]}));
        assert_eq!(replies.next(), None, "还不能确定实例接下来的状态");
        stage.session.exited(Exit { code: Some(1), signal: None });
        stage.session.retry(Duration::from_secs(1), 1);
        let snapshot = &replies.next().unwrap()["data"];
        assert_eq!((&snapshot["state"], &snapshot["routeID"]), (&json!("backoff"), &json!("route-2")));
        assert_eq!((&snapshot["requestID"], &snapshot["configRevision"]), (&json!("switch"), &json!("v2")));
        let mut inbox = stage.spawn();
        assert_eq!(inbox.next().await["configuration"]["selection"]["routeID"], "route-2");
    }

    /// 本地 TUN 据此排除代理自己的流量。没有监听就没有需要排除的流量，过时的地址也不能再留在快照里。
    #[tokio::test]
    async fn outer_addresses_are_listed_once_and_only_while_listening() {
        let mut stage = Stage::with(client(&["192.0.2.1", "relay.test", "192.0.2.1"], "direct"));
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

        let mut exit = Stage::with(Work::Server(ServerExit { args: Vec::new(), connector: None }));
        let _inbox = exit.listen();
        assert_eq!(outside(&mut exit), None);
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
