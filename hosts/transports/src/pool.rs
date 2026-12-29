//! 线路池：组件的启动、共享、退避和停止，对外的线路状态，以及外层故障的归因。
//!
//! 线路逐条加入。标识和参数都相同的线路共用同一个组件，因此换配置时没有改变的线路不受影响；不再需要的线路
//! 停止组件后移除。每条带组件的线路只有一个任务，它依次照看各代组件，所以旧组件迟到的事件和退出不会落到新的
//! 一代。等待组件应答的操作（采样、同步）可能跨越换代，完成后都要核对代次再采用结果。

use crate::{
    Carrier, Event, Exit, Line, Program, Report, Step, Watch,
    cloudflare::{self, BROWSER, CONNECT, DENIED, EDGE, LOGIN_REQUIRED},
    text, uu,
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fmt,
    net::{Ipv4Addr, SocketAddr},
    path::{Component as Part, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, SystemTime},
};
use tokio::{
    sync::{oneshot, watch},
    task::JoinSet,
};
use wataru_base::{
    Abort, Fault,
    clock::{Tick, iso, sleep},
};
use wataru_config::{RouteKind, RouteState, RouteStatus};

/// 组件启动后必须在此期限内给出本地端点。
const STARTUP: Duration = Duration::from_secs(15);
/// 存活超过此时长的组件不算快速退出，退避重新计起。
const FAST_EXIT: Duration = Duration::from_secs(10);
const RESTART: Duration = Duration::from_secs(1);
const MAX_RESTART: Duration = Duration::from_secs(30);
/// 可能由外层连接造成的建链失败。
const LINK_ERRORS: [&str; 7] = [
    "ECONNREFUSED",
    "ECONNRESET",
    "ECONNABORTED",
    "EPIPE",
    "ETIMEDOUT",
    "ERR_TLS_HANDSHAKE_TIMEOUT",
    "ERR_TUNNEL_CLOSED",
];

/// 一组并列监管的线路。克隆共享同一组线路，丢弃句柄不会停止组件，须调用 [`Pool::stop`]。
///
/// 状态 `Ready` 只表示有可拨号的本地端点；会话、TLS、认证、目标和响应分别判定。所有方法都须在 tokio
/// 运行时内调用。
#[derive(Clone)]
pub struct Pool(Arc<Shared>);

/// 要启动的线路需要的 UU 登录目录正被别的线路使用。让出目录会中断经过它的连接，须由用户决定。
#[derive(Debug, PartialEq, Eq)]
pub struct Occupied {
    /// 没有办法启动的线路。
    pub route_id: String,
    /// 正在使用目录的线路。
    pub holder: String,
}

impl fmt::Display for Occupied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("同一个 UU 登录同时只能连接一台设备，切换需要先断开正在使用的 UU 线路")
    }
}

struct Shared {
    guard: Program,
    /// 首次重启的延迟与退避上限。
    delays: (Duration, Duration),
    on_change: Box<dyn Fn(Vec<RouteStatus>) + Send + Sync>,
    /// 持有期间取快照并通知，先后两次通知不会颠倒。必须先于 `state` 取得。
    delivery: Mutex<()>,
    state: Mutex<State>,
    /// 离开 `Open` 在持有 `state` 时发生，因此在锁内读到的阶段与线路状态一致。
    phase: watch::Sender<Phase>,
    /// 每移除一条线路加一。
    removals: watch::Sender<u64>,
}

#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum Phase {
    Open,
    Stopping,
    Stopped,
}

struct State {
    /// 按加入的次序。
    entries: Vec<Entry>,
    /// 最近分配的线路编号。
    last: u64,
    /// 每个线路标识用过的最大代次。同名线路换了参数也继续递增，代次因此能区分先后的组件。
    generations: HashMap<String, u64>,
    /// 网络代次，每次切网加一。
    network: u64,
    /// 每次发起新采样都递增，即使仍在同一个网络。
    round: u64,
    /// 已有 IP 会话取过外层地址。此后切网要先重新采集，再通知。
    packet_routes: bool,
    /// 切网或有新的 IP 会话时，旧批次的等待者随同完成通知转到新批次。
    collecting: Option<watch::Sender<()>>,
}

/// 守卫返回的线路编号、组件代次和外层地址。
type Sample = (u64, u64, Vec<String>);

struct Entry {
    line: Line,
    /// 编号写在状态里，见 [`RouteStatus::line`]。
    status: RouteStatus,
    /// UU 组件的映射诊断，与 `status` 一同更替。
    diagnostics: Report,
    /// 组件正在使用的外层地址。
    outside: Vec<String>,
    /// 最后一次确认 Cloudflare 外层地址的采样轮次。
    confirmed: u64,
    /// 正在运行的组件。
    link: Option<Link>,
    /// 退避期间用于提前重启。取走它的一方负责换代。
    early: Option<oneshot::Sender<()>>,
    /// 连续快速退出的次数。
    failures: u32,
    /// 已经要求启动。
    begun: bool,
    /// 登录目录归同一份配置里更优先的线路，没有启动。
    blocked: bool,
    /// 有任务照看着它的组件。
    attended: bool,
    /// 不再需要这条线路时触发。
    leave: Abort,
}

#[derive(Clone)]
enum Link {
    Uu(Arc<uu::Link>),
    Cloudflare(Arc<cloudflare::Link>),
}

enum Component {
    Uu(uu::Transport),
    Cloudflare(cloudflare::Session),
    Connector(cloudflare::Session),
}

impl Component {
    fn start(carrier: &Carrier, guard: &Program) -> Result<Self, Exit> {
        match carrier {
            Carrier::Uu(config) => uu::Transport::start(config).map(Self::Uu),
            Carrier::Cloudflare(access) => cloudflare::Session::forward(guard, access).map(Self::Cloudflare),
            Carrier::Connector(config) => cloudflare::Session::connect(guard, config).map(Self::Connector),
            Carrier::Tcp { .. } => unreachable!("直接拨号的线路没有组件"),
        }
    }

    fn link(&self) -> Link {
        match self {
            Self::Uu(transport) => Link::Uu(transport.link()),
            Self::Cloudflare(session) | Self::Connector(session) => Link::Cloudflare(session.link()),
        }
    }

    async fn next(&mut self) -> Event {
        match self {
            Self::Uu(transport) => transport.next().await,
            Self::Cloudflare(session) | Self::Connector(session) => session.next().await,
        }
    }

    /// 要求组件自行退出。
    fn stop(&self) {
        match self {
            Self::Uu(transport) => transport.stop(),
            Self::Cloudflare(session) | Self::Connector(session) => session.stop(),
        }
    }

    fn kill(&mut self) {
        match self {
            Self::Uu(transport) => transport.kill(),
            Self::Cloudflare(session) | Self::Connector(session) => session.kill(),
        }
    }

    /// 没有按时就绪时的错误码。
    fn unready(&self) -> &'static str {
        match self {
            Self::Uu(_) => uu::HELPER,
            Self::Cloudflare(_) => "ERR_CLOUDFLARE_LISTENER",
            Self::Connector(_) => cloudflare::HELPER,
        }
    }
}

impl Line {
    /// 同时只能由一个组件使用的登录目录。
    fn directory(&self) -> Option<PathBuf> {
        match &self.carrier {
            Carrier::Uu(config) => Some(resolve(&config.state_dir)),
            _ => None,
        }
    }
}

impl Entry {
    fn new(line: Line, number: u64) -> Self {
        let status = blank(&line, number, 0, RouteState::Stopped);
        Self {
            line,
            status,
            diagnostics: Report::new(),
            outside: Vec::new(),
            confirmed: 0,
            link: None,
            early: None,
            failures: 0,
            begun: false,
            blocked: false,
            attended: false,
            leave: Abort::new(),
        }
    }

    fn number(&self) -> u64 {
        self.status.line
    }

    fn is_leaving(&self) -> bool {
        self.leave.is_aborted()
    }

    /// 占着这个登录目录，并且还会继续使用。
    fn holds(&self, directory: &PathBuf) -> bool {
        self.begun && !self.blocked && !self.is_leaving() && self.line.directory().as_ref() == Some(directory)
    }

    /// 换成新的状态，只保留线路标识和代次。
    fn enter(&mut self, state: RouteState) -> &mut RouteStatus {
        self.diagnostics.clear();
        self.status = blank(&self.line, self.number(), self.status.component_generation, state);
        &mut self.status
    }

    /// 开始新的一代。
    fn begin(&mut self, generations: &mut HashMap<String, u64>, state: RouteState) -> &mut RouteStatus {
        self.early = None;
        let last = generations.entry(self.line.id.clone()).or_default();
        *last += 1;
        self.status.component_generation = *last;
        self.enter(state)
    }

    fn fail(&mut self, code: Option<String>) {
        self.enter(RouteState::Failed).code = code;
    }

    /// 组件已经结束，但无法确认它的进程全部回收。
    fn cleanup_failed(&self) -> bool {
        self.status.state == RouteState::Failed && self.status.code.as_deref() == Some(cloudflare::CLEANUP)
    }

    fn apply_uu_outside(&mut self) {
        if let Some(Link::Uu(link)) = &self.link
            && let Some(outside) = link.take_outside()
        {
            self.outside = outside;
        }
    }

    /// 只对退出的进程退避。UU 会话中断由组件自己恢复，不能再开一个重连循环。
    fn delay(&mut self, lived: Duration, (restart, max): (Duration, Duration)) -> Duration {
        if lived >= FAST_EXIT {
            self.failures = 0;
        }
        let delay = restart.saturating_mul(2u32.saturating_pow(self.failures)).min(max);
        if delay < max {
            self.failures += 1;
        }
        delay
    }

    /// 对外状态，附上需要排除在隧道路由之外的外层主机。还没有启动的线路不会拨号，没有需要排除的地址。
    fn snapshot(&self) -> RouteStatus {
        let own = match &self.line.carrier {
            Carrier::Tcp { host, .. } => Some(host),
            Carrier::Cloudflare(access) => Some(&access.hostname),
            Carrier::Uu(_) | Carrier::Connector(_) => None,
        };
        let mut status = self.status.clone();
        for host in own.into_iter().chain(&self.outside).filter(|_| self.begun) {
            if !status.outside.contains(host) {
                status.outside.push(host.clone());
            }
        }
        status
    }
}

/// 状态只由这里列出的字段组成，凭据文件、状态目录和设备标识不会随配置流出。
fn blank(line: &Line, number: u64, component_generation: u64, state: RouteState) -> RouteStatus {
    RouteStatus {
        id: line.id.clone(),
        line: number,
        endpoint_id: line.endpoint_id.clone(),
        kind: line.kind(),
        component_generation,
        state,
        dial_host: None,
        dial_port: None,
        code: None,
        retry_at: None,
        path: None,
        access: None,
        uu: None,
        outside: Vec::new(),
    }
}

impl State {
    fn position(&self, number: u64) -> Option<usize> {
        self.entries.iter().position(|entry| entry.number() == number)
    }

    fn entry(&mut self, number: u64) -> Option<&mut Entry> {
        self.entries.iter_mut().find(|entry| entry.number() == number)
    }

    /// 各条线路的登录目录是否归排在它前面的线路。目录正被 `lines` 之外的线路使用时返回错误。
    fn blocked(&self, lines: &[Line]) -> Result<Vec<bool>, Occupied> {
        let mut owners = HashSet::new();
        let check = |line: &Line| {
            let Some(directory) = line.directory() else { return Ok(false) };
            let holder = self.entries.iter().find(|entry| entry.holds(&directory));
            let first = owners.insert(directory);
            match holder.filter(|holder| first && holder.line != *line) {
                Some(holder) => Err(Occupied { route_id: line.id.clone(), holder: holder.line.id.clone() }),
                None => Ok(!first),
            }
        };
        lines.iter().map(check).collect()
    }

    /// 记住承载本次 IP 会话的守卫。采样期间即使端口被复用也不能认领新组件。
    fn forwarder(&self, peer: SocketAddr) -> Option<(u64, u64)> {
        let carries = |entry: &&Entry| {
            matches!(entry.line.carrier, Carrier::Cloudflare(_))
                && peer.ip().to_canonical() == Ipv4Addr::LOCALHOST
                && entry.status.dial_port == Some(peer.port())
        };
        self.entries.iter().find(carries).map(|entry| (entry.number(), entry.status.component_generation))
    }

    /// 报告经过线路现有的一代组件时，返回它的编号。已有业务结论的报告不再归因。
    fn trace(&self, route_id: &str, report: &Report) -> Option<u64> {
        let number = |key| report.get(key).and_then(Value::as_u64).unwrap_or_default();
        if text(report, "action") == "direct" || number("httpStatus") >= 400 || number("resultByte") != 0 {
            return None;
        }
        if !["", route_id].contains(&text(report, "routeID")) {
            return None;
        }
        let generation = report.get("componentGeneration").unwrap_or(&Value::Null);
        // 换配置之后，旧线路上可能还有连接没有结束。没有写明代次的报告属于最新加入的一条。
        let mut entries = self.entries.iter().rev().filter(|entry| entry.line.id == route_id);
        let entry = entries.find(|entry| generation.is_null() || *generation == entry.status.component_generation);
        entry.map(Entry::number)
    }
}

impl Pool {
    /// `on_change` 在每次状态变化后收到全部线路的快照，不得在其中调用会改变状态的方法。
    pub fn new(guard: Program, on_change: impl Fn(Vec<RouteStatus>) + Send + Sync + 'static) -> Self {
        let state = State {
            entries: Vec::new(),
            last: 0,
            generations: HashMap::new(),
            network: 0,
            round: 0,
            packet_routes: false,
            collecting: None,
        };
        Self(Arc::new(Shared {
            guard,
            delays: (RESTART, MAX_RESTART),
            on_change: Box::new(on_change),
            delivery: Mutex::new(()),
            state: Mutex::new(state),
            phase: watch::Sender::new(Phase::Open),
            removals: watch::Sender::new(0),
        }))
    }

    /// 缩短退避，只供测试使用，须在启动和克隆之前调用。
    pub fn with_delays(mut self, restart: Duration, max: Duration) -> Self {
        Arc::get_mut(&mut self.0).expect("启动或克隆之后不能调整退避").delays = (restart, max);
        self
    }

    /// 加入线路，返回它们的编号，次序相同。标识和参数都相同的沿用已有的组件。`start` 为假时只登记，等到
    /// [`Pool::start`] 才启动。线路须已通过 [`Line::check`]。
    ///
    /// 同一个 UU 登录目录同时只能运行一个组件，不能靠复制登录文件绕过。`lines` 里排在前面的优先，其余报告
    /// `ERR_UU_ALREADY_RUNNING`；目录正被别的线路使用时返回 [`Occupied`]，不做任何改变。
    pub fn prepare(&self, lines: Vec<Line>, start: bool) -> Result<Vec<u64>, Occupied> {
        let shared = &self.0;
        let (mut numbers, mut begun) = (Vec::new(), false);
        {
            let mut state = shared.lock();
            // 先核对全部线路再动手，任何一条不能满足就什么都不改变。
            let blocked = if start { state.blocked(&lines)? } else { vec![false; lines.len()] };
            for (line, blocked) in lines.into_iter().zip(blocked) {
                let known = state.entries.iter().position(|entry| !entry.is_leaving() && entry.line == line);
                let index = known.unwrap_or_else(|| {
                    state.last += 1;
                    let entry = Entry::new(line, state.last);
                    state.entries.push(entry);
                    state.entries.len() - 1
                });
                let entry = &state.entries[index];
                numbers.push(entry.number());
                if start && shared.is_open() && (!entry.begun || entry.blocked && !blocked) {
                    shared.begin(&mut state, index, blocked);
                    begun = true;
                }
            }
        }
        if begun {
            shared.changed();
        }
        Ok(numbers)
    }

    /// 现在启动这些线路会不会遇到 [`Occupied`]，不做任何改变。
    pub fn occupied(&self, lines: &[Line]) -> Option<Occupied> {
        self.0.lock().blocked(lines).err()
    }

    /// 启动全部只登记过的线路。停止之后不再有作用。
    pub fn start(&self) {
        let shared = &self.0;
        {
            let mut state = shared.lock();
            let idle = |entry: &Entry| !entry.begun && !entry.is_leaving();
            if !shared.is_open() || !state.entries.iter().any(idle) {
                return;
            }
            for index in 0..state.entries.len() {
                if idle(&state.entries[index]) {
                    let directory = state.entries[index].line.directory();
                    let taken = directory.is_some_and(|own| state.entries.iter().any(|entry| entry.holds(&own)));
                    shared.begin(&mut state, index, taken);
                }
            }
        }
        shared.changed();
    }

    /// 只保留 `keep` 认可的线路，其余停止组件后移除。
    pub fn retain(&self, keep: impl Fn(u64) -> bool) {
        let shared = &self.0;
        {
            let mut state = shared.lock();
            if !shared.is_open() {
                return;
            }
            let mut leaving = false;
            for entry in state.entries.iter_mut().filter(|entry| !entry.is_leaving() && !keep(entry.number())) {
                entry.leave.abort(Fault::aborted("不再使用这条线路"));
                entry.early = None;
                leaving = true;
            }
            if !leaving {
                return;
            }
            // 其余的由照看它的任务在组件退出之后移除，无法确认已经回收的留到停止时报告。
            state.entries.retain(|entry| !entry.is_leaving() || entry.attended || entry.cleanup_failed());
        }
        shared.removed();
    }

    /// 停止全部线路，只有确认所有组件都已回收才成功。无法确认的线路保留失败状态。可以重复调用并得到相同
    /// 结果，中途放弃等待也不影响停止。
    pub async fn stop(&self) -> Result<(), Fault> {
        let shared = &self.0;
        {
            let mut state = shared.lock();
            if *shared.phase.borrow() < Phase::Stopping {
                shared.phase.send_replace(Phase::Stopping);
                for entry in &mut state.entries {
                    entry.early = None;
                }
            }
        }
        shared.settle();
        shared.reached(Phase::Stopped).await;
        match shared.lock().entries.iter().find(|entry| entry.cleanup_failed()) {
            Some(entry) => Err(cloudflare::cleanup_fault().with_route(entry.line.id.clone())),
            None => Ok(()),
        }
    }

    /// 全部线路此刻的状态，包括组件正在退出的。
    pub fn snapshot(&self) -> Vec<RouteStatus> {
        self.0.snapshot(&self.0.lock())
    }

    /// 控制台显示的 UU 会话：线路状态和映射诊断，不含只用于防环的外层地址。其他线路和还没有会话的线路为 `None`。
    pub fn session(&self, route_id: &str) -> Option<Report> {
        let state = self.0.lock();
        let own = |entry: &&Entry| entry.line.id == route_id && !entry.is_leaving() && entry.status.uu.is_some();
        let entry = state.entries.iter().rev().find(own)?;
        let Value::Object(mut session) = json!(entry.status) else { unreachable!("线路状态是对象") };
        for internal in ["outside", "line"] {
            session.remove(internal);
        }
        session.extend(entry.diagnostics.clone());
        Some(session)
    }

    /// 调用时即切换网络并重试退避中的线路。返回的任务等待重新采集并通知最新状态。
    pub fn network_changed(&self) -> impl Future<Output = ()> + use<> {
        let shared = self.0.clone();
        let network = shared.switch_network();
        async move {
            let Some(network) = network else { return };
            // 期间又切换过网络时，由最新的一次通知。
            if shared.after_sampling(|state| state.network == network).await {
                shared.changed();
            }
        }
    }

    /// 采集各组件当前的外层地址，供入口在配置 IP 路由之前排除。只用于路由控制，不得写入日志或界面。
    ///
    /// 采集期间网络又变化时，等到新网络的结果才返回，调用方不会带着已失效的地址装载路由。
    pub async fn refresh_outside(&self) -> Vec<RouteStatus> {
        self.refresh(None).await.expect("未指定守卫时总有快照")
    }

    /// 调用时登记 IP 会话实际使用的受管监听并启动采集，交付时核对最新一批结果。正在承载会话的
    /// cloudflared 必须在建链后确认活动对端；其他线路的单次采样失败只保留原排除项。
    pub fn refresh_for(&self, peer: SocketAddr) -> impl Future<Output = Option<Vec<RouteStatus>>> + use<> {
        self.refresh(Some(peer))
    }

    fn refresh(&self, peer: Option<SocketAddr>) -> impl Future<Output = Option<Vec<RouteStatus>>> + use<> {
        let shared = self.0.clone();
        let required = {
            let mut state = shared.lock();
            let required = peer.and_then(|peer| state.forwarder(peer));
            if shared.is_open() {
                state.packet_routes = true;
                if required.is_some() || state.collecting.is_none() {
                    shared.collect(&mut state);
                }
            }
            required
        };
        async move {
            shared
                .after_sampling(|state| {
                    if let Some((number, generation)) = required {
                        // 期间停止、换代或移除的组件，地址已经不再使用。
                        let entry = &state.entries[state.position(number)?];
                        if !shared.is_open()
                            || entry.status.component_generation != generation
                            || entry.confirmed != state.round
                            || entry.outside.is_empty()
                        {
                            return None;
                        }
                    }
                    Some(shared.snapshot(state))
                })
                .await
        }
    }

    /// 经某条线路的本地端点真实建链成功，清除 cloudflared 留下的旧提示。端点已经更换时不生效。
    pub fn connected(&self, route_id: &str, dial_port: Option<u16>) {
        let shared = &self.0;
        {
            let mut state = shared.lock();
            let reached = |entry: &&mut Entry| {
                let status = &entry.status;
                entry.line.id == route_id
                    && matches!(entry.line.carrier, Carrier::Cloudflare(_))
                    && status.state == RouteState::Ready
                    && dial_port.is_none_or(|port| status.dial_port == Some(port))
            };
            let Some(entry) = state.entries.iter_mut().rev().find(reached).filter(|_| shared.is_open()) else { return };
            if entry.status.code.take().is_none() {
                return;
            }
            entry.status.access = Some("unknown".to_owned());
        }
        shared.changed();
    }

    /// 用报告实际经过的组件解释外层造成的失败，其余报告原样返回。
    ///
    /// `route_id` 是报告经过的线路，不能用当前默认线路代替，否则会覆盖先前的业务结论。
    pub async fn explain(&self, route_id: Option<&str>, mut report: Report) -> Report {
        let shared = &self.0;
        let (number, kind, generation, link) = {
            let mut state = shared.lock();
            let traced = route_id.filter(|_| shared.is_open()).and_then(|id| state.trace(id, &report));
            let Some(entry) = traced.and_then(|number| state.entry(number)) else { return report };
            (entry.number(), entry.line.kind(), entry.status.component_generation, entry.link.clone())
        };
        if let Some(Link::Uu(link)) = &link {
            return link.explain(report).await;
        }
        let broken = text(&report, "stage") == "TCP/TLS" && LINK_ERRORS.contains(&text(&report, "code"));
        if kind != RouteKind::Cloudflare || !broken {
            return report;
        }
        if let Some(Link::Cloudflare(link)) = &link
            && !link.synchronize().await
        {
            return report;
        }
        let mut state = shared.lock();
        // 等待期间可能已经停止、换代或移除，新一代的提示不能解释旧连接。
        let same = |entry: &&mut Entry| {
            entry.status.component_generation == generation && entry.link.is_some() == link.is_some()
        };
        let Some(entry) = state.entry(number).filter(same).filter(|_| shared.is_open()) else { return report };
        if let Some(code) = entry.status.code.as_deref().filter(|code| code.starts_with("ERR_CLOUDFLARE_")) {
            report.insert("code".into(), code.into());
            report.insert("retryable".into(), [CONNECT, cloudflare::HELPER].contains(&code).into());
        }
        report
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("线路池状态锁")
    }

    fn is_open(&self) -> bool {
        *self.phase.borrow() == Phase::Open
    }

    async fn reached(&self, phase: Phase) {
        let mut current = self.phase.subscribe();
        let _ = current.wait_for(|current| *current >= phase).await;
    }

    fn snapshot(&self, state: &State) -> Vec<RouteStatus> {
        let open = self.is_open();
        let show = |entry: &Entry| if open { entry.snapshot() } else { entry.status.clone() };
        state.entries.iter().map(show).collect()
    }

    /// 状态已经改变，通知调用方。停止开始之后只有 `settle` 的最后一次通知。
    fn changed(&self) {
        let _turn = self.delivery.lock().expect("线路池通知锁");
        let state = self.lock();
        if self.is_open() {
            let states = self.snapshot(&state);
            drop(state);
            (self.on_change)(states);
        }
    }

    /// 有线路移除。
    fn removed(&self) {
        self.removals.send_modify(|count| *count += 1);
        self.changed();
    }

    /// 停止期间最后一个组件退出后收尾。
    fn settle(&self) {
        let _turn = self.delivery.lock().expect("线路池通知锁");
        let states = {
            let mut state = self.lock();
            let busy = state.entries.iter().any(|entry| entry.link.is_some());
            if busy || *self.phase.borrow() != Phase::Stopping {
                return;
            }
            for entry in state.entries.iter_mut().filter(|entry| !entry.cleanup_failed()) {
                entry.enter(RouteState::Stopped);
            }
            self.snapshot(&state)
        };
        (self.on_change)(states);
        self.phase.send_replace(Phase::Stopped);
    }

    /// 启动一条线路。`blocked` 表示它的登录目录归更优先的线路。
    fn begin(self: &Arc<Self>, state: &mut State, index: usize, blocked: bool) {
        let State { entries, generations, .. } = state;
        let entry = &mut entries[index];
        (entry.begun, entry.blocked) = (true, blocked);
        if let Carrier::Tcp { host, port } = entry.line.carrier.clone() {
            let status = entry.begin(generations, RouteState::Ready);
            (status.dial_host, status.dial_port) = (Some(host), Some(port));
        } else if blocked {
            entry.fail(Some("ERR_UU_ALREADY_RUNNING".to_owned()));
        } else {
            entry.begin(generations, RouteState::Starting);
            entry.attended = true;
            tokio::spawn(self.clone().attend(entry.number(), entry.line.clone(), entry.leave.clone()));
        }
    }

    /// 一条线路的任务：启动组件，照看到它退出，退避后再启动下一代，直到不再需要这条线路。
    async fn attend(self: Arc<Self>, number: u64, line: Line, leave: Abort) {
        tokio::select! {
            () = self.vacant(number, line.directory()) => {}
            _ = leave.aborted() => {}
            () = self.reached(Phase::Stopping) => {}
        }
        loop {
            let began = Tick::now();
            let Some(exit) = self.supervise(number, &line.carrier, &leave).await else { break };
            let Some((delay, early)) = self.retire(number, began.elapsed(), exit) else { break };
            tokio::select! {
                () = sleep(delay) => self.renew(number),
                // 切网提前结束了退避，那一侧已经换代；停止和移除由 `supervise` 发现。
                _ = early => {}
            }
        }
        let leaving = {
            let mut state = self.lock();
            let index = state.position(number).expect("线路只由照看它的任务移除");
            let entry = &mut state.entries[index];
            entry.attended = false;
            let (leaving, lost) = (entry.is_leaving(), entry.cleanup_failed());
            if leaving && !lost {
                state.entries.remove(index);
            }
            leaving
        };
        if leaving {
            self.removed();
        }
    }

    /// 等到同一登录目录上正在退出的组件都已结束。它们退出之前，新组件拿不到登录锁。
    async fn vacant(&self, number: u64, directory: Option<PathBuf>) {
        let Some(directory) = directory else { return };
        let mut removals = self.removals.subscribe();
        loop {
            removals.borrow_and_update();
            let earlier = |entry: &Entry| {
                entry.number() < number && entry.attended && entry.line.directory().as_ref() == Some(&directory)
            };
            if !self.lock().entries.iter().any(earlier) {
                return;
            }
            let _ = removals.changed().await;
        }
    }

    /// 启动这一代组件并照看到它退出。线路池已经停止，或者不再需要这条线路时返回 `None`。
    async fn supervise(&self, number: u64, carrier: &Carrier, leave: &Abort) -> Option<Exit> {
        let mut component = {
            // 核对阶段、启动和登记在同一次加锁内完成，停止才不会漏掉刚启动的组件。
            let mut state = self.lock();
            if !self.is_open() || leave.is_aborted() {
                return None;
            }
            let entry = state.entry(number)?;
            match Component::start(carrier, &self.guard) {
                Ok(component) => {
                    entry.link = Some(component.link());
                    component
                }
                Err(exit) => return Some(exit),
            }
        };
        let mut watch = Watch::new(STARTUP);
        let mut unready = None;
        loop {
            let stop = async {
                tokio::select! {
                    () = self.reached(Phase::Stopping) => {}
                    _ = leave.aborted() => {}
                }
            };
            match watch.step(stop, component.next(), |event| self.adopt(number, event)).await {
                Step::Progress => {}
                Step::Stop { timed_out } => {
                    if timed_out {
                        unready = Some(component.unready());
                    }
                    component.stop();
                }
                Step::Kill => component.kill(),
                Step::Exited(exit) if exit.fatal => return Some(exit),
                Step::Exited(exit) => return Some(unready.map_or(exit, Exit::new)),
            }
        }
    }

    /// 采纳组件的一次变化，返回它是否说明组件已经就绪。
    fn adopt(&self, number: u64, event: Event) -> bool {
        let ready = !matches!(event, Event::Code(_));
        {
            let mut state = self.lock();
            // 停止之后迟到的端点不能再出现在快照里。
            if !self.is_open() {
                return ready;
            }
            let collecting = state.collecting.is_some();
            let Some(entry) = state.entry(number) else { return ready };
            match event {
                Event::State(report) => {
                    // 采集期间保留在用的排除项，由批次一次替换。
                    if !collecting {
                        entry.apply_uu_outside();
                    }
                    let uu = report.status();
                    let status = entry.enter(RouteState::Ready);
                    status.dial_host = Some(report.listen.ip().to_string());
                    status.dial_port = Some(report.listen.port());
                    status.retry_at = report.retry_at();
                    status.path = report.path();
                    status.code.clone_from(&uu.problem);
                    status.uu = Some(uu);
                    entry.diagnostics = report.diagnostics();
                }
                Event::Port(port) => {
                    let status = entry.enter(RouteState::Ready);
                    status.dial_host = Some("127.0.0.1".to_owned());
                    status.dial_port = Some(port);
                    status.access = Some("unknown".to_owned());
                }
                Event::Running | Event::Edge(false) => {
                    entry.enter(RouteState::Starting).code = Some(EDGE.to_owned());
                }
                Event::Edge(true) => _ = entry.enter(RouteState::Ready),
                Event::Code(code) => {
                    let status = &mut entry.status;
                    if status.code.as_ref() == Some(&code) {
                        return ready;
                    }
                    match code.as_str() {
                        LOGIN_REQUIRED | BROWSER => status.access = Some("loginRequired".to_owned()),
                        DENIED => status.access = Some("denied".to_owned()),
                        _ => {}
                    }
                    status.code = Some(code);
                }
                Event::Exited(_) => unreachable!("退出由 Watch 处理"),
            }
        }
        self.changed();
        ready
    }

    /// 组件已经退出。返回重启前的等待，以及提前结束等待的信号；不再重启时为 `None`。
    fn retire(&self, number: u64, lived: Duration, exit: Exit) -> Option<(Duration, oneshot::Receiver<()>)> {
        let mut state = self.lock();
        let entry = state.entry(number)?;
        entry.link = None;
        entry.outside.clear();
        // 停止和移除都等着组件结束，回收失败时必须留下记录。
        let lost = exit.fatal && exit.code.as_deref() == Some(cloudflare::CLEANUP);
        if lost && (!self.is_open() || entry.is_leaving()) {
            entry.fail(exit.code.clone());
        }
        if !self.is_open() {
            drop(state);
            self.settle();
            return None;
        }
        if entry.is_leaving() {
            return None;
        }
        let pause = if exit.fatal {
            entry.fail(exit.code);
            None
        } else {
            let delay = entry.delay(lived, self.delays);
            let status = entry.enter(RouteState::Backoff);
            status.code = exit.code;
            status.retry_at = Some(iso(SystemTime::now() + delay));
            let (early, wait) = oneshot::channel();
            entry.early = Some(early);
            Some((delay, wait))
        };
        drop(state);
        self.changed();
        pause
    }

    /// 退避结束，开始下一代。
    fn renew(&self, number: u64) {
        {
            let mut state = self.lock();
            let State { entries, generations, .. } = &mut *state;
            // 切网刚好抢先换代，或者已经停止、不再需要。
            let waiting = |entry: &&mut Entry| entry.number() == number && entry.early.is_some();
            let Some(entry) = entries.iter_mut().find(waiting) else { return };
            entry.begin(generations, RouteState::Starting);
        }
        self.changed();
    }

    /// 切网和启动新批次共用一次加锁，旧批次不能在两者之间发布地址。
    fn switch_network(self: &Arc<Self>) -> Option<u64> {
        let mut state = self.lock();
        if !self.is_open() {
            return None;
        }
        state.network += 1;
        let State { entries, generations, packet_routes, .. } = &mut *state;
        for entry in entries {
            if let Some(early) = entry.early.take() {
                entry.begin(generations, RouteState::Starting);
                let _ = early.send(());
            } else if (!*packet_routes || entry.status.state != RouteState::Ready)
                && let Some(Link::Uu(link)) = &entry.link
            {
                link.ask_outside();
            }
        }
        if state.packet_routes {
            self.collect(&mut state);
        }
        Some(state.network)
    }

    /// 收到完成通知到任务恢复之间可能又开始采集。确认没有在途批次和读取结果必须在同一次加锁内。
    async fn after_sampling<T>(&self, read: impl FnOnce(&State) -> T) -> T {
        loop {
            let mut pending = {
                let state = self.lock();
                let Some(batch) = &state.collecting else { return read(&state) };
                batch.subscribe()
            };
            pending.changed().await.expect("采集任务总会交付结果");
        }
    }

    /// 按批次创建顺序发出 UU 索取，不能让异步任务的调度次序决定哪次索取属于新网络。
    fn collect(self: &Arc<Self>, state: &mut State) {
        state.round += 1;
        let round = state.round;
        let mut sampling = JoinSet::new();
        for entry in state.entries.iter().filter(|entry| entry.status.state == RouteState::Ready) {
            match entry.link.clone() {
                Some(Link::Uu(link)) => {
                    let Some(number) = link.ask_outside() else { continue };
                    sampling.spawn(async move {
                        link.wait_for(number).await;
                        None
                    });
                }
                Some(Link::Cloudflare(link)) => {
                    let (number, generation) = (entry.number(), entry.status.component_generation);
                    sampling.spawn(async move { Some((number, generation, link.outside(round).await?)) });
                }
                None => {}
            }
        }
        tokio::spawn(self.clone().finish(round, sampling));
        state.collecting.get_or_insert_with(|| watch::Sender::new(()));
    }

    /// 全部返回后一次替换。失败的组件保留旧值，空集则清除旧值。
    async fn finish(self: Arc<Self>, round: u64, sampling: JoinSet<Option<Sample>>) {
        let samples = sampling.join_all().await;
        let mut state = self.lock();
        // 网络又变了或有新 IP 会话，由接替的批次交付结果。
        if round != state.round {
            return;
        }
        let Some(batch) = state.collecting.take() else { return };
        if self.is_open() {
            for (number, generation, outside) in samples.into_iter().flatten() {
                // 采样期间退出、换代或移除的组件，地址已经不再使用。
                let current =
                    |entry: &&mut Entry| entry.status.component_generation == generation && entry.link.is_some();
                if let Some(entry) = state.entry(number).filter(current) {
                    (entry.outside, entry.confirmed) = (outside, round);
                }
            }
            for entry in &mut state.entries {
                entry.apply_uu_outside();
            }
        }
        batch.send_replace(());
    }
}

/// 只按文本归并 `.`、`..` 和重复的分隔符，不解析符号链接。
fn resolve(path: &str) -> PathBuf {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.into());
    let mut resolved = PathBuf::new();
    for part in path.components() {
        match part {
            Part::ParentDir => {
                resolved.pop();
            }
            part => resolved.push(part),
        }
    }
    resolved
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line() -> Line {
        let access = cloudflare::Access {
            helper: "/missing".into(),
            state_dir: "/missing".into(),
            hostname: "exit.example.test".into(),
        };
        Line { id: "r".into(), endpoint_id: "e".into(), carrier: Carrier::Cloudflare(access) }
    }

    #[test]
    fn delays_double_up_to_the_limit_and_start_over_after_a_long_run() {
        let mut entry = Entry::new(line(), 1);
        let mut delay = |lived: f32| entry.delay(Duration::from_secs_f32(lived), (RESTART, MAX_RESTART)).as_secs();
        let quick: Vec<_> = std::iter::repeat_with(|| delay(9.9)).take(40).collect();
        assert_eq!(quick[..7], [1, 2, 4, 8, 16, 30, 30]);
        assert_eq!(quick[39], 30);
        assert_eq!([delay(10.0), delay(0.0)], [1, 2]);
    }

    #[tokio::test]
    async fn an_endpoint_that_arrives_together_with_the_stop_is_not_shown() {
        let pool = Pool::new(Program { path: PathBuf::new(), args: Vec::new() }, |_| {});
        assert_eq!(pool.prepare(vec![line()], true), Ok(vec![1]));
        // 停止请求和端点同时就绪时，线路的任务可能先看到端点。
        pool.0.phase.send_replace(Phase::Stopping);
        pool.0.adopt(1, Event::Port(4000));
        assert_eq!(pool.snapshot()[0].state, RouteState::Starting);
    }

    #[tokio::test]
    async fn stopping_preserves_a_cleanup_failure_before_or_during_shutdown() {
        enum Case {
            Running,
            Stopping,
            /// 切换之后不再使用的线路，它的组件还没有结束。
            Leaving,
        }
        for case in [Case::Running, Case::Stopping, Case::Leaving] {
            let (record, notified) = std::sync::mpsc::channel();
            let guard = Program { path: PathBuf::new(), args: Vec::new() };
            let pool = Pool::new(guard, move |states| record.send(states).unwrap());
            let other = Line { id: "other".into(), ..line() };
            assert_eq!(pool.prepare(vec![line(), other], false), Ok(vec![1, 2]));
            // 普通配置错误同样不允许重启，但不妨碍回收。
            assert!(pool.0.retire(2, Duration::ZERO, Exit::fatal("ERR_CONFIG")).is_none());
            match case {
                Case::Running => {}
                Case::Stopping => _ = pool.0.phase.send_replace(Phase::Stopping),
                Case::Leaving => {
                    pool.0.lock().entry(1).unwrap().attended = true;
                    pool.retain(|number| number != 1);
                }
            }
            assert!(pool.0.retire(1, Duration::ZERO, Exit::fatal(cloudflare::CLEANUP)).is_none());
            if let Case::Leaving = case {
                pool.0.lock().entry(1).unwrap().attended = false;
                // 之后再换配置也不能忘记它。
                pool.retain(|_| false);
            }
            let fault = pool.stop().await.unwrap_err();
            assert_eq!((fault.code(), fault.route_id.as_deref()), (cloudflare::CLEANUP, Some("r")));
            assert!(fault.unknown);
            assert_eq!(pool.stop().await.unwrap_err(), fault);
            let states = pool.snapshot();
            assert_eq!((states[0].state, states[0].code.as_deref()), (RouteState::Failed, Some(cloudflare::CLEANUP)));
            assert!(states[1..].iter().all(|status| status.state == RouteState::Stopped));
            assert_eq!(notified.try_iter().last(), Some(states));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_ready_endpoint_beats_the_deadline_but_not_a_stop() {
        use std::future::{pending, ready};

        let pool = Pool::new(Program { path: PathBuf::new(), args: Vec::new() }, |_| {});
        assert_eq!(pool.prepare(vec![line()], false), Ok(vec![1]));
        let adopt = |event| pool.0.adopt(1, event);
        let mut watch = Watch::new(Duration::ZERO);
        let step = watch.step(pending::<()>(), ready(Event::Port(4000)), adopt).await;
        assert!(matches!(step, Step::Progress));
        assert_eq!(pool.snapshot()[0].dial_port, Some(4000));

        let mut watch = Watch::new(Duration::ZERO);
        let step = watch.step(ready(()), ready(Event::Port(4001)), adopt).await;
        assert!(matches!(step, Step::Stop { timed_out: false }));
        // 即使还有端点不断到达，既不发布，也不延迟强制结束。
        tokio::time::advance(crate::SHUTDOWN).await;
        let step = watch.step(pending::<()>(), ready(Event::Port(4002)), adopt).await;
        assert!(matches!(step, Step::Kill));
        assert_eq!(pool.snapshot()[0].dial_port, Some(4000));

        let mut watch = Watch::new(Duration::ZERO);
        let hint = Event::Code(LOGIN_REQUIRED.into());
        let step = watch.step(pending::<()>(), ready(hint), |_| false).await;
        assert!(matches!(step, Step::Stop { timed_out: true }));
    }

    #[test]
    fn different_spellings_name_the_same_directory() {
        for path in ["/state/uu/", "/state//./uu", "/state/other/../uu", "/../state/uu"] {
            assert_eq!(resolve(path), resolve("/state/uu"), "{path}");
        }
        assert_ne!(resolve("/state/uu2"), resolve("/state/uu"));
    }
}
