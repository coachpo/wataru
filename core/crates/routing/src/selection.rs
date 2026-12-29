//! 线路的资格与选择。
//!
//! 全部可变状态由一把锁保护。线路、网络或探测变化后唤醒等待者重新判断。

use crate::{
    Lease, Notify, Options, Path,
    faults::{TRANSPORT, UNAVAILABLE, network_changed, outdated, superseded},
    line::{Health, LineState},
    order::{self, Candidate},
};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    mem,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use wataru_base::{
    Abort, Fault, Result, Target,
    clock::Tick,
    config::Token,
    fault::Text,
    listener::{self, SELF, conflicts},
    resolve::Resolver,
    tasks,
};
use wataru_config::{
    self as config, DEFAULT_NETWORK, Plan, RouteKind, RoutePolicy, RouteState, RouteStatus, Transport, Wanted, category,
};
use wataru_tunnel::{
    link::Observer,
    open::{Exit, Identity},
    packet::Capabilities,
};

pub(crate) struct Selection {
    pub plan: Plan,
    /// 与 [`Plan::routes`] 一一对应。
    pub lines: Vec<Line>,
    pub endpoints: Vec<Endpoint>,
    pub connect: Duration,
    pub heartbeat: Duration,
    stall: Duration,
    /// 取消建链不能撤销已提交的系统查询，跨线路、跨网络代次共用名额，但不缓存地址。
    resolver: Resolver,
    notify: Option<Notify>,
    /// 快照被取代时触发，见 [`Selection::retire`]。
    pub retired: Abort,
    state: Arc<Mutex<State>>,
    changed: tokio::sync::Notify,
}

pub(crate) struct Line {
    pub id: String,
    pub kind: RouteKind,
    /// 所属出口在 `endpoints` 中的位置。
    pub endpoint: usize,
    /// 见 [`RouteStatus::line`]。
    number: u64,
}

/// 一个出口。它可能只接受一条连接，业务与探测共用这个名额。
pub(crate) struct Endpoint {
    id: String,
    identity: Identity,
}

pub(crate) struct State {
    listener: Option<Target>,
    network: String,
    /// 尚未交接的建链都随它取消，切网时换新。
    epoch: Abort,
    /// 最近一次成功交接业务的线路。
    active: Option<usize>,
    /// 会话还会承载新的报文。按登记的次序编号，会话关闭后移除。
    sessions: HashMap<u64, (usize, Observer)>,
    last_session: u64,
    /// 与 `Selection::lines` 一一对应。
    pub lines: Vec<LineState>,
    /// 各出口正在建链的业务数。不为零时不开始探测。
    pub opening: Vec<usize>,
    /// 与 `lines` 一一对应，快照被取代后清空。
    leases: Vec<Arc<Lease>>,
}

/// 在一条线路上进行中的一次建链。
#[derive(Clone, Copy)]
pub(crate) struct Attempt {
    pub line: usize,
    generation: u64,
    started: Tick,
}

impl Selection {
    /// 只读取会用到的出口的身份。`leases` 与计划的线路一一对应。
    pub fn new(plan: Plan, options: &Options, states: &[RouteStatus], leases: Vec<Arc<Lease>>) -> Result<Self> {
        let common = plan.configuration().inbound.common();
        let endpoints: Vec<_> = plan
            .endpoints()
            .map(|endpoint| {
                let given = options.identities.get(&endpoint.id).cloned();
                let identity = given.map_or_else(|| load_identity(endpoint), Ok)?;
                Ok(Endpoint { id: endpoint.id.clone(), identity })
            })
            .collect::<Result<_>>()?;
        let lines: Vec<_> = plan
            .routes()
            .iter()
            .map(|route| Line {
                id: route.id.clone(),
                kind: route.kind(),
                endpoint: endpoints.iter().position(|known| known.id == route.endpoint_id).expect("引用已检查"),
                number: number_of(route, states),
            })
            .collect();
        let state = State {
            listener: None,
            network: options.network_id.clone().unwrap_or_else(|| DEFAULT_NETWORK.into()),
            epoch: Abort::new(),
            active: None,
            sessions: HashMap::new(),
            last_session: 0,
            lines: lines.iter().map(|_| LineState::default()).collect(),
            opening: vec![0; endpoints.len()],
            leases,
        };
        let selection = Self {
            plan,
            lines,
            endpoints,
            connect: common.connect,
            heartbeat: common.heartbeat,
            stall: common.stall,
            resolver: Resolver::new(Duration::ZERO),
            notify: options.notify.clone(),
            retired: Abort::new(),
            state: Arc::new(Mutex::new(state)),
            changed: tokio::sync::Notify::new(),
        };
        // 地址写明的线路由内核直接拨号，不必等宿主报告。
        let native = selection.plan.routes().iter().filter_map(|route| match &route.transport {
            Transport::Tcp { dial_host, dial_port } => Some(RouteStatus::ready(route, dial_host, *dial_port)),
            _ => None,
        });
        let native: Vec<_> = native.filter(|status| !states.iter().any(|given| given.id == status.id)).collect();
        selection.update(native);
        Ok(selection)
    }

    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("线路状态锁")
    }

    /// 修改状态后调用，让等待者重新判断。
    pub fn wake(&self) {
        self.changed.notify_waiters();
    }

    /// 等到 `pick` 给出结果，每次状态变化后重新判断。
    pub async fn until<T>(&self, mut pick: impl FnMut(&mut State) -> Option<T>) -> T {
        loop {
            let changed = self.changed.notified();
            let picked = pick(&mut self.lock());
            if let Some(value) = picked {
                return value;
            }
            changed.await;
        }
    }

    /// 登记实际监听地址。已就绪的线路不能指回它。
    pub fn bind(&self, own: Target) -> Result<()> {
        let servers: Vec<_> = {
            let mut state = self.lock();
            state.listener = Some(own.clone());
            let ready = state.lines.iter().filter_map(|line| line.status.as_ref());
            ready.filter(|status| status.state == RouteState::Ready).filter_map(server).collect()
        };
        servers.iter().try_for_each(|server| listener::check(&own, server))
    }

    pub fn listener(&self) -> Option<Target> {
        self.lock().listener.clone()
    }

    pub fn network(&self) -> String {
        self.lock().network.clone()
    }

    /// 写入线路状态。标识、类型、出口或参数与本快照不符的忽略：旧快照和新快照可能有同名的线路。
    pub fn update(&self, statuses: Vec<RouteStatus>) {
        {
            let mut state = self.lock();
            for status in statuses {
                let owner = (status.kind, status.line, &status.id, &status.endpoint_id);
                let own = |line: &Line| (line.kind, line.number, &line.id, self.endpoint_of(line)) == owner;
                let line = self.lines.iter().position(own);
                if let Some(line) = line {
                    state.lines[line].update(status);
                }
            }
        }
        self.wake();
    }

    /// 取消全部未交接的建链和新锁定策略不再允许的数据报会话，丢弃旧网络的测量。
    pub fn change_network(&self, id: Option<String>) {
        {
            let mut state = self.lock();
            mem::take(&mut state.epoch).abort(network_changed());
            state.network = id.unwrap_or_else(|| DEFAULT_NETWORK.into());
            state.active = None;
            state.lines.iter_mut().for_each(LineState::reset);
            // 切换通知可能合并，必须在这里逐次执行，不能等使用者看到最新网络再判断。
            for (line, session) in state.sessions.values() {
                if !self.allows(&state, *line) {
                    session.destroy(network_changed());
                }
            }
        }
        self.wake();
    }

    /// 同时随切网取消的信号。
    pub fn pending(&self, signal: &Abort) -> Abort {
        Abort::any(&[self.lock().epoch.clone(), signal.clone()])
    }

    /// 线路的编号，见 [`RouteStatus::line`]。
    pub fn number(&self, line: usize) -> u64 {
        self.lines[line].number
    }

    fn endpoint_of(&self, line: &Line) -> &String {
        &self.endpoints[line.endpoint].id
    }

    /// 快照已被取代：不再探测，也不再开始新的建链。已经提交目标的建链和已交接的连接不受影响。
    pub fn retire(&self) {
        self.retired.abort(superseded());
        let leases = {
            let mut state = self.lock();
            for line in &mut state.lines {
                if let Some(probe) = &line.probe {
                    probe.abort(Fault::aborted("选路已更新"));
                }
            }
            mem::take(&mut state.leases)
        };
        // 最后一份租约释放时会通知宿主，不能仍持有状态锁。
        drop(leases);
        self.wake();
    }

    /// 经这条线路的连接在关闭之前都要持有它，宿主据此决定何时停止组件。快照被取代后不再发放。
    pub fn lease(&self, line: usize) -> Option<Arc<Lease>> {
        self.lock().leases.get(line).cloned()
    }

    fn route_policy(&self, state: &State) -> RoutePolicy {
        self.plan.route_policy(category(&state.network)).unwrap_or(RoutePolicy::Automatic)
    }

    /// 当前网络下是否有业务可能使用这条线路。
    pub fn allows(&self, state: &State, line: usize) -> bool {
        self.plan.uses(line, category(&state.network))
    }

    /// 规则、配置和锁定共同允许的线路，不考虑此刻是否可用。没有交集时报错，不会改用别的出口。
    pub fn eligible(&self, wanted: &Path) -> Result<Vec<usize>> {
        let (endpoint_id, route_id) = (wanted.endpoint_id.as_deref(), wanted.route_id.as_deref());
        let state = self.lock();
        let lines = self.plan.eligible(Wanted { endpoint_id, route_id }, category(&state.network));
        lines.map_err(|fault| fault.at(TRANSPORT))
    }

    /// 从允许的线路中取出此刻可用的，按先后排列。都不可用但值得等待时返回 `None`。
    ///
    /// `capable` 判断已知的出口能力是否满足本次要求。不满足的只排到最后：上次得知的能力可能已经过时。
    pub fn choose(
        &self,
        state: &State,
        lines: &[usize],
        capable: impl Fn(Capabilities) -> bool,
    ) -> Option<Result<Vec<usize>>> {
        let favored = match self.route_policy(state) {
            RoutePolicy::PreferUu => Some(RouteKind::Uu),
            RoutePolicy::PreferCloudflare => Some(RouteKind::Cloudflare),
            RoutePolicy::Automatic | RoutePolicy::Locked => None,
        };
        let selected = self.plan.remote().map(|remote| remote.route_id.as_str());
        let online = lines.iter().copied().filter(|&line| state.lines[line].is_online());
        let candidates: Vec<_> = online
            .map(|line| {
                let current = &state.lines[line];
                let Line { id, kind, .. } = &self.lines[line];
                Candidate {
                    line,
                    incapable: current.capabilities().is_some_and(|known| !capable(known)),
                    unreachable: current.unreachable,
                    disfavored: favored.is_some_and(|favored| favored != *kind),
                    latency: current.latency,
                    inactive: state.active != Some(line),
                    unselected: Some(id.as_str()) != selected,
                }
            })
            .collect();
        if !candidates.is_empty() {
            return Some(Ok(order::sort(candidates)));
        }
        if lines.iter().any(|&line| state.lines[line].may_recover()) {
            return None;
        }
        // 组件报告的原因比“没有可用线路”更具体。
        let code = lines.iter().find_map(|&line| state.lines[line].status.as_ref()?.code.clone());
        let code = code.map_or(Text::from(UNAVAILABLE), Text::from);
        Some(Err(Fault::new(code, "没有可用线路").at(TRANSPORT)))
    }

    /// 线路此刻的拨号参数。
    pub fn exit(&self, line: usize) -> Result<Exit> {
        let (server, listener) = {
            let state = self.lock();
            let status = state.lines[line].status.as_ref().filter(|status| status.is_online());
            (status.and_then(server), state.listener.clone())
        };
        let server = server.ok_or_else(|| Fault::new(UNAVAILABLE, "传输端点已失效").at(TRANSPORT))?;
        let avoid = listener.filter(|listener| listener.port == server.port);
        if avoid.as_ref().is_some_and(|listener| conflicts(listener, &server)) {
            return Err(Fault::new(SELF, "转发地址指向本地入口").at(TRANSPORT));
        }
        let identity = self.endpoints[self.lines[line].endpoint].identity.clone();
        let resolver = self.resolver.clone();
        Ok(Exit {
            server,
            identity,
            resolver,
            avoid,
            connect: self.connect,
            heartbeat: self.heartbeat,
            stall: self.stall,
        })
    }

    /// `wanted` 改经这条线路时的去向。
    pub fn path(&self, state: &State, line: usize, wanted: &Path) -> Path {
        let status = state.lines[line].status.as_ref();
        let line = &self.lines[line];
        Path {
            endpoint_id: Some(self.endpoint_of(line).clone()),
            route_id: Some(line.id.clone()),
            component_generation: status.map(|status| status.component_generation),
            ..wanted.clone()
        }
    }

    /// 用同一份线路状态确定报告的组件代次和建链交接时核对的代次。
    pub fn begin(&self, line: usize, wanted: &Path) -> (Attempt, Path) {
        let state = self.lock();
        let attempt = Attempt { line, generation: state.lines[line].generation, started: Tick::now() };
        (attempt, self.path(&state, line, wanted))
    }

    /// 开始之后线路没有变化。
    pub fn is_current(&self, attempt: Attempt) -> bool {
        self.lock().lines[attempt.line].generation == attempt.generation
    }

    /// 交接刚建成的连接。与线路更新和切网互斥，已经作废的不能交出。
    ///
    /// `adopt` 表示它成为业务当前使用的线路。
    pub fn accept(
        &self,
        attempt: Attempt,
        signal: &Abort,
        adopt: bool,
        session: Option<(Capabilities, Observer)>,
    ) -> Result<()> {
        let mut state = self.lock();
        signal.check()?;
        let line = &mut state.lines[attempt.line];
        if line.generation != attempt.generation {
            return Err(outdated());
        }
        line.opened(attempt.started.elapsed(), session.as_ref().map(|(capabilities, _)| *capabilities));
        if let Some((_, tunnel)) = session {
            state.last_session += 1;
            let id = state.last_session;
            let (owner, observer) = (Arc::downgrade(&self.state), tunnel.clone());
            state.sessions.insert(id, (attempt.line, tunnel));
            tasks::spawn(async move {
                observer.closed().await;
                if let Some(state) = owner.upgrade() {
                    state.lock().expect("线路状态锁").sessions.remove(&id);
                }
            });
        }
        if adopt {
            state.active = Some(attempt.line);
        }
        Ok(())
    }

    /// 告知外部这条线路刚刚真实可用。`port` 是实际拨号的端口，组件可能已经换了端口。
    pub fn confirm(&self, line: usize, port: u16) {
        if let Some(notify) = &self.notify {
            notify(&self.lines[line].id, port);
        }
    }

    /// 记录失败。线路已经变化时，旧的失败不再说明任何问题。
    pub fn reject(&self, attempt: Attempt, fault: &Fault) {
        let line = &mut self.lock().lines[attempt.line];
        if line.generation == attempt.generation {
            line.failed(attempt.started.elapsed(), fault);
        }
    }

    /// 各线路此刻的状态，与 [`Plan::routes`] 一一对应。
    pub fn reports(&self) -> Vec<LineReport> {
        let state = self.lock();
        let reports = self.lines.iter().zip(&state.lines).map(|(line, state)| {
            let status = state.status.as_ref();
            let given = status.and_then(|status| status.code.clone());
            LineReport {
                id: line.id.clone(),
                endpoint_id: self.endpoint_of(line).clone(),
                kind: line.kind,
                generation: status.map(|status| status.component_generation),
                state: status.map_or(RouteState::Starting, |status| status.state),
                path: status.and_then(|status| status.path.clone()),
                access: status.and_then(|status| status.access.clone()),
                health: state.health.clone(),
                code: given.or(state.health.as_ref().and_then(|health| health.code.as_deref().map(str::to_owned))),
            }
        });
        reports.collect()
    }

    /// 线路状态与线路策略，字段名是与控制台之间的契约。
    pub fn sample(&self) -> Map<String, Value> {
        let mut sample = Map::new();
        sample.insert("routes".into(), json!(self.reports()));
        let state = self.lock();
        if let Some(active) = state.active {
            sample.insert("activeRouteID".into(), json!(self.lines[active].id));
        }
        sample.insert("networkID".into(), json!(state.network));
        if let Some(policy) = self.plan.route_policy(category(&state.network)) {
            sample.insert("routePolicy".into(), json!(policy));
        }
        sample
    }
}

/// 一条线路此刻的状态和最近一次结果。
#[derive(Clone, Debug, Serialize)]
pub struct LineReport {
    pub id: String,
    #[serde(rename = "endpointID")]
    pub endpoint_id: String,
    pub kind: RouteKind,
    /// 组件启动过几次。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    pub state: RouteState,
    /// UU 会话所走的路径。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Cloudflare Access 状态。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access: Option<String>,
    /// 还没有结果时为空。
    #[serde(flatten)]
    pub health: Option<Health>,
    /// 组件的错误码优先于最近一次建链或探测的错误码。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

fn server(status: &RouteStatus) -> Option<Target> {
    Some(Target::new(status.dial_host.clone()?, status.dial_port?))
}

/// 只读取这个出口自己的文件。CA 路径为空等于没有填写，使用公共 CA。
fn load_identity(endpoint: &config::Endpoint) -> Result<Identity> {
    let token = Token::load(&endpoint.token_file)?;
    let ca_file = endpoint.ca_file.as_deref().filter(|path| !path.is_empty());
    Identity::load(&endpoint.server_name, ca_file, token)
}

/// 宿主给这条线路编的号。没有给出时按 0。
pub(crate) fn number_of(route: &config::Route, states: &[RouteStatus]) -> u64 {
    let own = |status: &&RouteStatus| {
        (status.kind, &status.id, &status.endpoint_id) == (route.kind(), &route.id, &route.endpoint_id)
    };
    states.iter().find(own).map_or(0, |status| status.line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Recorder, plan, selection, status, unreported, wanted};

    /// 出口 `exit` 有两条线路，`other` 有一条。
    fn lines() -> Value {
        json!([["uu", "uu"], ["cloudflare", "cloudflare"], ["far", "tcp", "other"]])
    }

    fn eligible(selection: &Selection, endpoint: Option<&str>, route: Option<&str>) -> Result<Vec<usize>> {
        let path = wanted(&Abort::new(), Duration::ZERO, &Recorder::default()).path;
        let (endpoint_id, route_id) = (endpoint.map(str::to_owned), route.map(str::to_owned));
        selection.eligible(&Path { endpoint_id, route_id, ..path })
    }

    /// 锁定约束没有点名的业务。规则写明的线路和其他出口照常使用，但谁也不能借此改走别的线路。
    #[test]
    fn a_lock_narrows_the_default_exit_and_nothing_else() {
        let open = selection(lines(), json!({}));
        let locked = selection(lines(), json!({"routePolicy": "locked"}));
        let (missing, foreign) = ("规则指定的线路不存在", "规则指定的线路不属于指定的出口");
        let empty = "规则指定的出口没有可用线路";
        for (endpoint, route, free, fixed) in [
            (None, None, Ok(vec![0, 1]), Ok(vec![0])),
            (Some("exit"), None, Ok(vec![0, 1]), Ok(vec![0])),
            (None, Some("uu"), Ok(vec![0]), Ok(vec![0])),
            // 锁定时没有任何业务点名的线路根本不会启动。
            (None, Some("cloudflare"), Ok(vec![1]), Err(missing)),
            // 只指定线路时使用它所属的出口。
            (None, Some("far"), Ok(vec![2]), Ok(vec![2])),
            (Some("other"), None, Ok(vec![2]), Ok(vec![2])),
            (Some("exit"), Some("far"), Err(foreign), Err(foreign)),
            (Some("missing"), None, Err(empty), Err(empty)),
            (None, Some("missing"), Err(missing), Err(missing)),
        ] {
            for (selection, expected) in [(&open, free), (&locked, fixed)] {
                // 锁定的计划只保留会用到的线路，按标识比较。
                let found = eligible(selection, endpoint, route);
                if let Err(fault) = &found {
                    assert_eq!((fault.code(), fault.stage.as_deref()), ("ERR_ROUTE_RULE", Some("TRANSPORT")));
                }
                let names =
                    |lines: Vec<usize>| lines.iter().map(|&line| open.lines[line].id.clone()).collect::<Vec<_>>();
                let found =
                    found.map(|lines| lines.iter().map(|&line| selection.lines[line].id.clone()).collect::<Vec<_>>());
                assert_eq!(found.map_err(|fault| fault.to_string()), expected.map(names).map_err(str::to_owned));
            }
        }
    }

    #[test]
    fn each_network_category_may_have_its_own_policy_unless_locked() {
        let policies = json!({"metered": "locked", "wired": "preferCloudflare"});
        let choose = |selection: &Selection| {
            let lines = eligible(selection, None, None).unwrap();
            let state = selection.lock();
            (json!(selection.route_policy(&state)), selection.choose(&state, &lines, |_| true).unwrap().unwrap())
        };
        let selection =
            selection(lines(), json!({"routePolicy": "preferUU", "routePolicies": policies, "networkID": "wired/one"}));
        for (network, policy, order) in [
            (None, "preferCloudflare", vec![1, 0]),
            (Some("metered/x"), "locked", vec![0]),
            (Some("wired"), "preferCloudflare", vec![1, 0]),
            (Some("wifi/wired"), "preferUU", vec![0, 1]),
        ] {
            if let Some(network) = network {
                selection.change_network(Some(network.into()));
            }
            assert_eq!(choose(&selection), (json!(policy), order), "{network:?}");
        }
        selection.change_network(None);
        assert_eq!(selection.network(), "default");
    }

    #[test]
    fn statuses_of_other_lines_are_ignored() {
        let selection = selection(lines(), json!({}));
        for status in [
            status("uu", "cloudflare", json!({"state": "failed"})),
            status("uu", "uu", json!({"endpointID": "other", "state": "failed"})),
            status("unknown", "uu", json!({"state": "failed"})),
        ] {
            selection.update(vec![status]);
        }
        assert!(selection.lock().lines.iter().all(LineState::is_online));
    }

    /// 端点可能在监听之后才变化，每次拨号前都要重新核对。
    #[test]
    fn a_line_never_dials_the_local_entry() {
        let selection = selection(lines(), json!({}));
        let own = |port| Target::new("127.0.0.1", port);
        let conflict = selection.bind(own(2)).unwrap_err();
        assert_eq!((conflict.code(), conflict.stage.as_deref()), ("ERR_SELF", None));
        assert_eq!(conflict.to_string(), "转发地址指向本地监听端口");
        // 组件重启期间没有可拨号的端点。
        selection.update(vec![status("cloudflare", "cloudflare", json!({"state": "backoff", "dialPort": 9}))]);
        selection.bind(own(9)).unwrap();
        let exit = selection.exit(0).unwrap();
        assert_eq!((exit.server, exit.avoid), (own(1), None));
        let offline = selection.exit(1).err().unwrap();
        assert_eq!((offline.code(), offline.to_string()), ("ERR_ROUTE_UNAVAILABLE", "传输端点已失效".into()));
        selection.update(vec![status("cloudflare", "cloudflare", json!({"dialHost": "localhost", "dialPort": 9}))]);
        let looped = selection.exit(1).err().unwrap();
        assert_eq!((looped.code(), looped.stage.as_deref()), ("ERR_SELF", Some("TRANSPORT")));
        assert_eq!(looped.to_string(), "转发地址指向本地入口");
        // 域名要到解析之后才知道是否回指。
        selection.update(vec![status("cloudflare", "cloudflare", json!({"dialHost": "exit.test", "dialPort": 9}))]);
        assert_eq!(selection.exit(1).unwrap().avoid, Some(own(9)));
    }

    /// 入口放弃建链后，仍在执行的系统查询继续占用名额。切网重试也不能另开一批线程。
    #[tokio::test]
    async fn cancelled_dials_share_the_lookup_limit_across_networks() {
        use wataru_tunnel::open::open_tcp;

        let mut routes = selection(json!([["one", "tcp"], ["two", "tcp"]]), json!({}));
        routes.update(vec![
            status("one", "tcp", json!({"dialHost": "busy.test"})),
            status("two", "tcp", json!({"dialHost": "skipped.test"})),
        ]);
        let (submitted, mut seen) = tokio::sync::mpsc::unbounded_channel();
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        routes.resolver = Resolver::with_lookup(Duration::ZERO, move |host, _| {
            submitted.send(host.to_owned()).unwrap();
            let _ = gate.lock().unwrap().recv();
            Err(Fault::new("ENOTFOUND", "离线"))
        });
        let target = Target::new("origin.test", 443);
        let dial = async |exit: Exit| {
            let signal = Abort::new();
            open_tcp(&exit, &target, &signal, &|_| {}).await
        };
        for _ in 0..4 {
            tokio::select! {
                _ = dial(routes.exit(0).unwrap()) => panic!("系统查询尚未返回"),
                host = seen.recv() => assert_eq!(host.as_deref(), Some("busy.test")),
            }
        }
        routes.change_network(None);
        // 推进到等待解析后丢弃。等所有系统线程退出再核对，避免把尚未调度当作没有提交。
        tokio::select! {
            biased;
            _ = dial(routes.exit(1).unwrap()) => panic!("名额已用尽"),
            () = std::future::ready(()) => {}
        }
        drop(routes);
        drop(release);
        assert_eq!(seen.recv().await, None);
    }

    #[test]
    fn samples_keep_the_wire_shape() {
        let selection = selection(lines(), json!({"networkID": "wifi/one", "routePolicies": {"wifi": "preferUU"}}));
        selection.lock().lines[0].failed(Duration::from_millis(7), &Fault::new("ECONNRESET", "x").at("AUTH"));
        let trouble = json!({
            "componentGeneration": 3, "code": "ERR_CLOUDFLARE_CONNECT", "access": "unknown", "outside": ["192.0.2.1"],
        });
        selection.update(vec![status("uu", "uu", json!({"path": "p2p"})), status("cloudflare", "cloudflare", trouble)]);
        let path = wanted(&Abort::new(), Duration::ZERO, &Recorder::default()).path;
        let (attempt, _) = selection.begin(1, &path);
        selection.accept(attempt, &Abort::new(), true, None).unwrap();
        selection.reject(attempt, &Fault::new("ECONNRESET", "x").at("AUTH"));
        let mut sample = Value::Object(selection.sample());
        for route in sample["routes"].as_array_mut().unwrap() {
            for volatile in ["checkedAt", "latencyMs"] {
                route.as_object_mut().unwrap().shift_remove(volatile);
            }
        }
        assert_eq!(
            sample,
            json!({
                "routes": [
                    {"id": "uu", "endpointID": "exit", "kind": "uu", "generation": 1, "state": "ready", "path": "p2p"},
                    {
                        "id": "cloudflare", "endpointID": "exit", "kind": "cloudflare", "generation": 3,
                        "state": "ready", "access": "unknown", "healthy": false, "stage": "AUTH",
                        "code": "ERR_CLOUDFLARE_CONNECT",
                    },
                    {"id": "far", "endpointID": "other", "kind": "tcp", "generation": 1, "state": "ready"},
                ],
                "activeRouteID": "cloudflare", "networkID": "wifi/one", "routePolicy": "preferUU",
            })
        );
    }

    #[test]
    fn a_line_without_a_report_is_still_starting() {
        let selection = unreported(plan(&lines(), json!({})));
        assert_eq!(
            selection.sample()["routes"][0],
            json!({"id": "uu", "endpointID": "exit", "kind": "uu", "state": "starting"})
        );
        assert!(selection.choose(&selection.lock(), &[0, 1], |_| true).is_none());
    }

    #[test]
    fn each_exit_needs_its_own_identity_files() {
        let token = std::env::temp_dir().join(format!("routing-token-{}", std::process::id()));
        std::fs::write(&token, "BwcH".repeat(10) + "Bwc\n").unwrap();
        let failure = |token_file: Option<&str>, ca_file: &str| {
            let endpoint = json!({
                "id": "exit", "serverName": "localhost", "tokenFile": token_file.unwrap_or_default(), "caFile": ca_file,
            });
            let plan = plan(&json!([["plain", "tcp"]]), json!({"endpoints": [endpoint]}));
            let loaded = Selection::new(plan, &Options::default(), &[], Vec::new());
            loaded.err().map(|fault| fault.to_string()).unwrap_or_default()
        };
        let [anonymous, public, private] = [(None, ""), (token.to_str(), ""), (token.to_str(), "/missing/ca.pem")]
            .map(|(token, ca)| failure(token, ca));
        std::fs::remove_file(&token).unwrap();
        assert!(anonymous.starts_with("ENOENT"));
        assert_eq!(public, "");
        assert!(private.starts_with("ENOENT"));
    }
}
