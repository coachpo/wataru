//! 线路池：组件的启动、退避和停止，对外的线路状态，以及外层故障的归因。
//!
//! 每条带组件的线路只有一个任务，它依次照看各代组件，所以旧组件迟到的事件和退出不会落到新的一代。
//! 等待组件应答的操作（采样、同步）可能跨越换代，完成后都要核对代次再采用结果。

use crate::{
    Event, Exit, Program, Report, Step, Watch,
    cloudflare::{self, BROWSER, CONNECT, DENIED, LOGIN_REQUIRED},
    text, uu,
};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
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
    Result,
    clock::{Tick, iso, sleep},
    profile::{Route, RouteKind, RouteState, RouteStatus},
};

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

struct Shared {
    guard: Program,
    /// 首次重启的延迟与退避上限。
    delays: (Duration, Duration),
    on_change: Box<dyn Fn(Vec<RouteStatus>) + Send + Sync>,
    /// 持有期间取快照并通知，先后两次通知不会颠倒。必须先于 `state` 取得。
    delivery: Mutex<()>,
    state: Mutex<State>,
    /// 开始和离开运行都在持有 `state` 时发生，因此在锁内读到的阶段与线路状态一致。
    phase: watch::Sender<Phase>,
}

#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum Phase {
    Idle,
    Running,
    Stopping,
    Stopped,
}

struct State {
    entries: Vec<Entry>,
    /// 网络代次，每次切网加一。
    network: u64,
    /// 每次发起新采样都递增，即使仍在同一个网络。
    round: u64,
    /// 已有 IP 会话取过外层地址。此后切网要先重新采集，再通知。
    packet_routes: bool,
    /// 切网或有新的 IP 会话时，旧批次的等待者随同完成通知转到新批次。
    collecting: Option<watch::Sender<()>>,
}

/// 守卫返回的线路下标、组件代次和外层地址。
type Sample = (usize, u64, Vec<String>);

struct Entry {
    route: Route,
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
}

#[derive(Clone)]
enum Link {
    Uu(Arc<uu::Link>),
    Cloudflare(Arc<cloudflare::Link>),
}

enum Component {
    Uu(uu::Transport),
    Cloudflare(cloudflare::Session),
}

impl Component {
    fn start(route: &Route, guard: &Program) -> Result<Self, Exit> {
        if let Some(uu) = &route.uu {
            return uu::Transport::start(uu).map(Self::Uu);
        }
        let config = route.cloudflare.as_ref().expect("预检保证线路带有组件参数");
        cloudflare::Session::forward(guard, config).map(Self::Cloudflare)
    }

    fn link(&self) -> Link {
        match self {
            Self::Uu(transport) => Link::Uu(transport.link()),
            Self::Cloudflare(session) => Link::Cloudflare(session.link()),
        }
    }

    async fn next(&mut self) -> Event {
        match self {
            Self::Uu(transport) => transport.next().await,
            Self::Cloudflare(session) => session.next().await,
        }
    }

    /// 要求组件自行退出。
    fn stop(&self) {
        match self {
            Self::Uu(transport) => transport.stop(),
            Self::Cloudflare(session) => session.stop(),
        }
    }

    fn kill(&mut self) {
        match self {
            Self::Uu(transport) => transport.kill(),
            Self::Cloudflare(session) => session.kill(),
        }
    }

    /// 没有按时给出本地端点时的错误码。
    fn unready(&self) -> &'static str {
        match self {
            Self::Uu(_) => uu::HELPER,
            Self::Cloudflare(_) => "ERR_CLOUDFLARE_LISTENER",
        }
    }
}

impl Entry {
    fn new(route: Route) -> Self {
        let status = blank(&route, 0, RouteState::Stopped);
        let (diagnostics, outside) = (Report::new(), Vec::new());
        Self { route, status, diagnostics, outside, confirmed: 0, link: None, early: None, failures: 0 }
    }

    /// 换成新的状态，只保留线路标识和代次。
    fn enter(&mut self, state: RouteState) -> &mut RouteStatus {
        self.diagnostics.clear();
        self.status = blank(&self.route, self.status.component_generation, state);
        &mut self.status
    }

    /// 开始新的一代。
    fn begin(&mut self, state: RouteState) -> &mut RouteStatus {
        self.early = None;
        self.status.component_generation += 1;
        self.enter(state)
    }

    fn fail(&mut self, code: Option<String>) {
        self.enter(RouteState::Failed).code = code;
    }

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

    /// 对外状态，附上需要排除在隧道路由之外的外层主机。
    fn snapshot(&self) -> RouteStatus {
        let own = match self.route.kind {
            RouteKind::Uu => None,
            RouteKind::Tcp => self.route.dial_host.as_ref(),
            RouteKind::Cloudflare => self.route.cloudflare.as_ref().map(|config| &config.hostname),
        };
        let mut status = self.status.clone();
        for host in own.into_iter().chain(&self.outside) {
            if !status.outside.contains(host) {
                status.outside.push(host.clone());
            }
        }
        status
    }
}

/// 状态只由这里列出的字段组成，凭据文件、状态目录和设备标识不会随配置流出。
fn blank(route: &Route, component_generation: u64, state: RouteState) -> RouteStatus {
    RouteStatus {
        id: route.id.clone(),
        endpoint_id: route.endpoint_id.clone(),
        kind: route.kind,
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
    /// 记住承载本次 IP 会话的守卫。采样期间即使端口被复用也不能认领新组件。
    fn forwarder(&self, peer: SocketAddr) -> Option<(usize, u64)> {
        self.entries.iter().enumerate().find_map(|(index, entry)| {
            let status = &entry.status;
            (status.kind == RouteKind::Cloudflare
                && peer.ip().to_canonical() == Ipv4Addr::LOCALHOST
                && status.dial_port == Some(peer.port()))
            .then_some((index, status.component_generation))
        })
    }

    /// 报告经过线路当前这一代组件时，返回它的下标。已有业务结论的报告不再归因。
    fn trace(&self, route_id: &str, report: &Report) -> Option<usize> {
        let number = |key| report.get(key).and_then(Value::as_u64).unwrap_or_default();
        if text(report, "action") == "direct" || number("httpStatus") >= 400 || number("resultByte") != 0 {
            return None;
        }
        if !["", route_id].contains(&text(report, "routeID")) {
            return None;
        }
        let index = self.entries.iter().position(|entry| entry.route.id == route_id)?;
        let generation = report.get("componentGeneration").unwrap_or(&Value::Null);
        (generation.is_null() || *generation == self.entries[index].status.component_generation).then_some(index)
    }
}

impl Pool {
    /// `on_change` 在每次状态变化后收到全部线路的快照，不得在其中调用会改变状态的方法。
    ///
    /// 线路须已通过预检。排在前面的线路优先使用共用的 UU 状态目录。
    pub fn new(
        routes: Vec<Route>,
        guard: Program,
        on_change: impl Fn(Vec<RouteStatus>) + Send + Sync + 'static,
    ) -> Self {
        let entries = routes.into_iter().map(Entry::new).collect();
        Self(Arc::new(Shared {
            guard,
            delays: (RESTART, MAX_RESTART),
            on_change: Box::new(on_change),
            delivery: Mutex::new(()),
            state: Mutex::new(State { entries, network: 0, round: 0, packet_routes: false, collecting: None }),
            phase: watch::Sender::new(Phase::Idle),
        }))
    }

    /// 缩短退避，只供测试使用，须在启动和克隆之前调用。
    pub fn with_delays(mut self, restart: Duration, max: Duration) -> Self {
        Arc::get_mut(&mut self.0).expect("启动或克隆之后不能调整退避").delays = (restart, max);
        self
    }

    /// 启动全部线路。只在首次调用时有效，停止之后不能再启动。
    pub fn start(&self) {
        let shared = &self.0;
        {
            let mut state = shared.lock();
            if *shared.phase.borrow() != Phase::Idle {
                return;
            }
            shared.phase.send_replace(Phase::Running);
            let mut directories = HashSet::new();
            for (index, entry) in state.entries.iter_mut().enumerate() {
                if entry.route.kind == RouteKind::Tcp {
                    let (host, port) = (entry.route.dial_host.clone(), entry.route.dial_port);
                    let status = entry.begin(RouteState::Ready);
                    (status.dial_host, status.dial_port) = (host, port);
                    continue;
                }
                // 同一账号目录同时只能运行一个组件，不能靠复制登录文件绕过。
                if entry.route.uu.as_ref().is_some_and(|uu| !directories.insert(resolve(&uu.state_dir))) {
                    entry.fail(Some("ERR_UU_ALREADY_RUNNING".to_owned()));
                    continue;
                }
                entry.begin(RouteState::Starting);
                tokio::spawn(shared.clone().attend(index));
            }
        }
        shared.changed();
    }

    /// 停止全部线路，只有确认所有组件都已回收才成功。无法确认的线路保留失败状态。
    /// 中途放弃等待不影响停止，重复调用得到相同结果。
    pub async fn stop(&self) -> Result<()> {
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
        if let Some(entry) = shared.lock().entries.iter().find(|entry| entry.cleanup_failed()) {
            return Err(cloudflare::cleanup_fault().with_route(entry.route.id.clone()));
        }
        Ok(())
    }

    /// 全部线路此刻的状态，次序与配置相同。
    pub fn snapshot(&self) -> Vec<RouteStatus> {
        self.0.snapshot(&self.0.lock())
    }

    /// 控制台显示的 UU 会话：线路状态和映射诊断，不含只用于防环的外层地址。其他线路和还没有会话的线路为 `None`。
    pub fn session(&self, route_id: &str) -> Option<Report> {
        let state = self.0.lock();
        let entry = state.entries.iter().find(|entry| entry.route.id == route_id && entry.status.uu.is_some())?;
        let Value::Object(mut session) = json!(entry.status) else { unreachable!("线路状态是对象") };
        session.remove("outside");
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
            if shared.is_running() {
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
                    if let Some((index, generation)) = required {
                        let entry = &state.entries[index];
                        if !shared.is_running()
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
            let of_route = |entry: &&mut Entry| entry.route.id == route_id && entry.route.kind == RouteKind::Cloudflare;
            let Some(entry) = state.entries.iter_mut().find(of_route).filter(|_| shared.is_running()) else { return };
            let status = &mut entry.status;
            if status.code.is_none()
                || status.state != RouteState::Ready
                || dial_port.is_some_and(|port| status.dial_port != Some(port))
            {
                return;
            }
            status.code = None;
            status.access = Some("unknown".to_owned());
        }
        shared.changed();
    }

    /// 用报告实际经过的组件解释外层造成的失败，其余报告原样返回。
    ///
    /// `route_id` 是报告经过的线路，不能用当前默认线路代替，否则会覆盖先前的业务结论。
    pub async fn explain(&self, route_id: Option<&str>, mut report: Report) -> Report {
        let shared = &self.0;
        let (index, kind, generation, link) = {
            let state = shared.lock();
            let traced = route_id.filter(|_| shared.is_running()).and_then(|id| state.trace(id, &report));
            let Some(index) = traced else { return report };
            let entry = &state.entries[index];
            (index, entry.route.kind, entry.status.component_generation, entry.link.clone())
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
        let state = shared.lock();
        let entry = &state.entries[index];
        // 等待期间可能已经停止或换代，新一代的提示不能解释旧连接。
        let unchanged = entry.status.component_generation == generation && entry.link.is_some() == link.is_some();
        if !unchanged || !shared.is_running() {
            return report;
        }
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

    fn is_running(&self) -> bool {
        *self.phase.borrow() == Phase::Running
    }

    async fn reached(&self, phase: Phase) {
        let mut current = self.phase.subscribe();
        let _ = current.wait_for(|current| *current >= phase).await;
    }

    fn snapshot(&self, state: &State) -> Vec<RouteStatus> {
        let running = self.is_running();
        let show = |entry: &Entry| if running { entry.snapshot() } else { entry.status.clone() };
        state.entries.iter().map(show).collect()
    }

    /// 状态已经改变，通知调用方。停止开始之后只有 `settle` 的最后一次通知。
    fn changed(&self) {
        let _turn = self.delivery.lock().expect("线路池通知锁");
        let state = self.lock();
        if self.is_running() {
            let states = self.snapshot(&state);
            drop(state);
            (self.on_change)(states);
        }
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
            for entry in &mut state.entries {
                if !entry.cleanup_failed() {
                    entry.enter(RouteState::Stopped);
                }
            }
            self.snapshot(&state)
        };
        (self.on_change)(states);
        self.phase.send_replace(Phase::Stopped);
    }

    /// 一条线路的任务：启动组件，照看到它退出，退避后再启动下一代。
    async fn attend(self: Arc<Self>, index: usize) {
        loop {
            let began = Tick::now();
            let Some(exit) = self.supervise(index).await else { return };
            let Some((delay, early)) = self.retire(index, began.elapsed(), exit) else { return };
            tokio::select! {
                () = sleep(delay) => self.renew(index),
                // 切网提前结束了退避，那一侧已经换代；停止时由 `supervise` 发现。
                _ = early => {}
            }
        }
    }

    /// 启动这一代组件并照看到它退出。线路池已经停止时返回 `None`。
    async fn supervise(&self, index: usize) -> Option<Exit> {
        let mut component = {
            // 核对阶段、启动和登记在同一次加锁内完成，停止才不会漏掉刚启动的组件。
            let mut state = self.lock();
            if !self.is_running() {
                return None;
            }
            let entry = &mut state.entries[index];
            match Component::start(&entry.route, &self.guard) {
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
            let stop = self.reached(Phase::Stopping);
            match watch.step(stop, component.next(), |event| self.adopt(index, event)).await {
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

    /// 采纳组件的一次变化，返回它是否说明本地端点可用。
    fn adopt(&self, index: usize, event: Event) -> bool {
        let ready = !matches!(event, Event::Code(_));
        {
            let mut state = self.lock();
            // 停止之后迟到的端点不能再出现在快照里。
            if !self.is_running() {
                return ready;
            }
            let collecting = state.collecting.is_some();
            let entry = &mut state.entries[index];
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
    fn retire(&self, index: usize, lived: Duration, exit: Exit) -> Option<(Duration, oneshot::Receiver<()>)> {
        let mut state = self.lock();
        let entry = &mut state.entries[index];
        entry.link = None;
        entry.outside.clear();
        if !self.is_running() {
            if exit.fatal && exit.code.as_deref() == Some(cloudflare::CLEANUP) {
                entry.fail(exit.code);
            }
            drop(state);
            self.settle();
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
    fn renew(&self, index: usize) {
        {
            let mut state = self.lock();
            let entry = &mut state.entries[index];
            // 切网刚好抢先换代，或者已经停止。
            if entry.early.is_none() {
                return;
            }
            entry.begin(RouteState::Starting);
        }
        self.changed();
    }

    /// 切网和启动新批次共用一次加锁，旧批次不能在两者之间发布地址。
    fn switch_network(self: &Arc<Self>) -> Option<u64> {
        let mut state = self.lock();
        if !self.is_running() {
            return None;
        }
        state.network += 1;
        let packet_routes = state.packet_routes;
        for entry in &mut state.entries {
            if let Some(early) = entry.early.take() {
                entry.begin(RouteState::Starting);
                let _ = early.send(());
            } else if (!packet_routes || entry.status.state != RouteState::Ready)
                && let Some(Link::Uu(link)) = &entry.link
            {
                link.ask_outside();
            }
        }
        if packet_routes {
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
        for (index, entry) in state.entries.iter().enumerate() {
            if entry.status.state != RouteState::Ready {
                continue;
            }
            match entry.link.clone() {
                Some(Link::Uu(link)) => {
                    let Some(number) = link.ask_outside() else { continue };
                    sampling.spawn(async move {
                        link.wait_for(number).await;
                        None
                    });
                }
                Some(Link::Cloudflare(link)) => {
                    let generation = entry.status.component_generation;
                    sampling.spawn(async move { Some((index, generation, link.outside(round).await?)) });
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
        if self.is_running() {
            for (index, generation, outside) in samples.into_iter().flatten() {
                let entry = &mut state.entries[index];
                // 采样期间退出或换代的组件，地址已经不再使用。
                if entry.status.component_generation == generation && entry.link.is_some() {
                    entry.outside = outside;
                    entry.confirmed = round;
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

    fn route() -> Route {
        serde_json::from_value(serde_json::json!({"id": "r", "endpointID": "e", "kind": "cloudflare"})).unwrap()
    }

    #[test]
    fn delays_double_up_to_the_limit_and_start_over_after_a_long_run() {
        let mut entry = Entry::new(route());
        let mut delay = |lived: f32| entry.delay(Duration::from_secs_f32(lived), (RESTART, MAX_RESTART)).as_secs();
        let quick: Vec<_> = std::iter::repeat_with(|| delay(9.9)).take(40).collect();
        assert_eq!(quick[..7], [1, 2, 4, 8, 16, 30, 30]);
        assert_eq!(quick[39], 30);
        assert_eq!([delay(10.0), delay(0.0)], [1, 2]);
    }

    #[tokio::test]
    async fn stopping_preserves_a_cleanup_failure_before_or_during_shutdown() {
        for phase in [Phase::Running, Phase::Stopping] {
            let other = Route { id: "other".into(), ..route() };
            let (record, notified) = std::sync::mpsc::channel();
            let guard = Program { path: PathBuf::new(), args: Vec::new() };
            let pool = Pool::new(vec![route(), other], guard, move |states| record.send(states).unwrap());
            pool.0.phase.send_replace(Phase::Running);
            // 普通配置错误同样不允许重启，但不妨碍回收。
            assert!(pool.0.retire(1, Duration::ZERO, Exit::fatal("ERR_CONFIG")).is_none());
            pool.0.phase.send_replace(phase);
            let failure = Exit::fatal("ERR_CLOUDFLARE_CLEANUP");
            assert!(pool.0.retire(0, Duration::ZERO, failure).is_none());
            let fault = pool.stop().await.unwrap_err();
            assert_eq!(fault.code(), "ERR_CLOUDFLARE_CLEANUP");
            assert_eq!(fault.route_id.as_deref(), Some("r"));
            assert!(fault.unknown);
            assert_eq!(pool.stop().await.unwrap_err(), fault);
            let states = pool.snapshot();
            assert_eq!(states[0].state, RouteState::Failed);
            assert_eq!(states[0].code.as_deref(), Some("ERR_CLOUDFLARE_CLEANUP"));
            assert_eq!(states[1].state, RouteState::Stopped);
            assert_eq!(notified.try_iter().last(), Some(states));
        }
    }

    #[tokio::test]
    async fn an_endpoint_that_arrives_together_with_the_stop_is_not_shown() {
        let pool = Pool::new(vec![route()], Program { path: PathBuf::new(), args: Vec::new() }, |_| {});
        pool.start();
        // 停止请求和端点同时就绪时，线路的任务可能先看到端点。
        pool.0.phase.send_replace(Phase::Stopping);
        pool.0.adopt(0, Event::Port(4000));
        assert_eq!(pool.snapshot()[0].state, RouteState::Starting);
    }

    #[tokio::test(start_paused = true)]
    async fn a_ready_endpoint_beats_the_deadline_but_not_a_stop() {
        use std::future::{pending, ready};

        let pool = Pool::new(vec![route()], Program { path: PathBuf::new(), args: Vec::new() }, |_| {});
        pool.0.phase.send_replace(Phase::Running);
        let adopt = |event| pool.0.adopt(0, event);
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
