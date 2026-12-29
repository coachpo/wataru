//! 线路的资格与选择。
//!
//! 全部可变状态由一把锁保护。线路、网络或探测变化后唤醒等待者重新判断。

use crate::{
    Notify, Path,
    faults::{RULE, TRANSPORT, UNAVAILABLE, network_changed, outdated},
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
    config::{Common, Env, load_token},
    fault::Text,
    listener::{self, SELF, conflicts},
    profile::{self, RouteKind, RoutePolicy, RouteState, RouteStatus},
    resolve::Resolver,
};
use wataru_tunnel::{
    link::Observer,
    open::{Exit, Identity},
    packet::Capabilities,
};

const DEFAULT_NETWORK: &str = "default";

pub(crate) struct Selection {
    pub lines: Vec<Line>,
    pub endpoints: Vec<Endpoint>,
    /// 没有规则指定时使用的出口。
    endpoint_id: String,
    selected: String,
    policy: RoutePolicy,
    /// 按网络类别覆盖 `policy`。
    policies: HashMap<String, RoutePolicy>,
    pub connect: Duration,
    pub heartbeat: Duration,
    stall: Duration,
    /// 取消建链不能撤销已提交的系统查询，跨线路、跨网络代次共用名额，但不缓存地址。
    resolver: Resolver,
    notify: Option<Notify>,
    state: Arc<Mutex<State>>,
    changed: tokio::sync::Notify,
}

pub(crate) struct Line {
    pub id: String,
    pub kind: RouteKind,
    /// 所属出口在 `endpoints` 中的位置。
    pub endpoint: usize,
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
    /// 会话还会承载新的报文。以等待会话关闭的任务标识登记，关闭后由该任务移除。
    sessions: HashMap<tokio::task::Id, (usize, Observer)>,
    /// 与 `Selection::lines` 一一对应。
    pub lines: Vec<LineState>,
    /// 各出口正在建链的业务数。不为零时不开始探测。
    pub opening: Vec<usize>,
}

/// 在一条线路上进行中的一次建链。
#[derive(Clone, Copy)]
pub(crate) struct Attempt {
    pub line: usize,
    generation: u64,
    started: Tick,
}

impl Selection {
    /// `identity` 省略时按每个出口的文件加载。同一出口的线路使用同一份身份，由预检保证。
    pub fn new(
        profile: &profile::Network,
        common: &Common,
        identity: Option<Identity>,
        notify: Option<Notify>,
    ) -> Result<Self> {
        let mut endpoints: Vec<Endpoint> = Vec::new();
        let mut lines = Vec::new();
        for route in &profile.routes {
            let known = endpoints.iter().position(|endpoint| endpoint.id == route.endpoint_id);
            let endpoint = match known {
                Some(endpoint) => endpoint,
                None => {
                    let identity = identity.clone().map_or_else(|| load_identity(route), Ok)?;
                    endpoints.push(Endpoint { id: route.endpoint_id.clone(), identity });
                    endpoints.len() - 1
                }
            };
            lines.push(Line { id: route.id.clone(), kind: route.kind, endpoint });
        }
        let state = State {
            listener: None,
            network: profile.network_id.clone().unwrap_or_else(|| DEFAULT_NETWORK.into()),
            epoch: Abort::new(),
            active: None,
            sessions: HashMap::new(),
            lines: lines.iter().map(|_| LineState::default()).collect(),
            opening: vec![0; endpoints.len()],
        };
        Ok(Self {
            lines,
            endpoints,
            endpoint_id: profile.endpoint_id.clone(),
            selected: profile.selected_route_id.clone(),
            policy: profile.route_policy,
            policies: profile.route_policies.clone(),
            connect: common.connect,
            heartbeat: common.heartbeat,
            stall: common.stall,
            resolver: Resolver::new(Duration::ZERO),
            notify,
            state: Arc::new(Mutex::new(state)),
            changed: tokio::sync::Notify::new(),
        })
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

    /// 写入线路状态。标识、类型或出口与配置不符的忽略。
    pub fn update(&self, statuses: Vec<RouteStatus>) {
        {
            let mut state = self.lock();
            for status in statuses {
                let owner = (status.kind, &status.id, &status.endpoint_id);
                let line = self.lines.iter().position(|line| (line.kind, &line.id, self.endpoint_of(line)) == owner);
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

    fn endpoint_of(&self, line: &Line) -> &String {
        &self.endpoints[line.endpoint].id
    }

    fn route_policy(&self, state: &State) -> RoutePolicy {
        if self.policy == RoutePolicy::Locked {
            return RoutePolicy::Locked;
        }
        let category = state.network.split('/').next().unwrap_or_default();
        self.policies.get(category).copied().unwrap_or(self.policy)
    }

    /// 当前网络的线路策略是否允许使用这条线路。
    pub fn allows(&self, state: &State, line: usize) -> bool {
        self.route_policy(state) != RoutePolicy::Locked || self.lines[line].id == self.selected
    }

    /// 规则、配置和锁定共同允许的线路，不考虑此刻是否可用。没有交集时报错，不会改用别的出口。
    pub fn eligible(&self, wanted: &Path) -> Result<Vec<usize>> {
        let refused = |message| Fault::new(RULE, message).at(TRANSPORT);
        let chosen = match &wanted.route_id {
            Some(id) => {
                let line = self.lines.iter().position(|line| line.id == *id);
                Some(line.ok_or_else(|| refused("规则指定的线路不存在"))?)
            }
            None => None,
        };
        let endpoint = wanted.endpoint_id.as_ref().or(chosen.map(|line| self.endpoint_of(&self.lines[line])));
        let endpoint = endpoint.unwrap_or(&self.endpoint_id);
        let state = self.lock();
        let lines = self.lines.iter().enumerate().filter(|(index, line)| {
            self.endpoint_of(line) == endpoint
                && chosen.is_none_or(|chosen| chosen == *index)
                && self.allows(&state, *index)
        });
        let lines: Vec<_> = lines.map(|(index, _)| index).collect();
        if lines.is_empty() { Err(refused("出口或线路与当前锁定规则冲突")) } else { Ok(lines) }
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
                    unselected: *id != self.selected,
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
            let owner = Arc::downgrade(&self.state);
            let observer = tunnel.clone();
            let cleanup = tokio::spawn(async move {
                observer.closed().await;
                if let Some(state) = owner.upgrade() {
                    state.lock().expect("线路状态锁").sessions.remove(&tokio::task::id());
                }
            });
            state.sessions.insert(cleanup.id(), (attempt.line, tunnel));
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

    /// 线路状态与线路策略，字段名是与控制台之间的契约。
    pub fn sample(&self) -> Map<String, Value> {
        let state = self.lock();
        let routes = self.lines.iter().zip(&state.lines).map(|(line, state)| {
            let status = state.status.as_ref();
            json!(Sample {
                id: &line.id,
                endpoint_id: self.endpoint_of(line),
                kind: line.kind,
                generation: status.map(|status| status.component_generation),
                state: status.map_or(RouteState::Starting, |status| status.state),
                path: status.and_then(|status| status.path.as_deref()),
                access: status.and_then(|status| status.access.as_deref()),
                health: state.health.as_ref(),
                code: status
                    .and_then(|status| status.code.as_deref())
                    .or(state.health.as_ref().and_then(|health| health.code.as_deref())),
            })
        });
        let mut sample = Map::new();
        sample.insert("routes".into(), routes.collect());
        if let Some(active) = state.active {
            sample.insert("activeRouteID".into(), json!(self.lines[active].id));
        }
        sample.insert("networkID".into(), json!(state.network));
        sample.insert("routePolicy".into(), json!(self.route_policy(&state)));
        sample
    }
}

#[derive(Serialize)]
struct Sample<'a> {
    id: &'a str,
    #[serde(rename = "endpointID")]
    endpoint_id: &'a str,
    kind: RouteKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    generation: Option<u64>,
    state: RouteState,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    access: Option<&'a str>,
    #[serde(flatten)]
    health: Option<&'a Health>,
    /// 组件的错误码优先于最近一次建链或探测的错误码。
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<&'a str>,
}

fn server(status: &RouteStatus) -> Option<Target> {
    Some(Target::new(status.dial_host.clone()?, status.dial_port?))
}

/// 只读取这个出口自己的文件，不用环境变量中的凭据补缺。CA 路径为空等于没有填写，使用公共 CA。
fn load_identity(route: &profile::Route) -> Result<Identity> {
    let token = load_token(route.token_file.as_deref(), &Env::default())?;
    let ca_file = route.ca_file.as_deref().filter(|path| !path.is_empty());
    Identity::load(route.server_name.as_deref().unwrap_or_default(), ca_file, token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Recorder, common, identity, profile, selection, status, wanted};

    /// 出口 `exit` 有两条线路，`other` 有一条。
    fn lines() -> Value {
        json!([["uu", "uu"], ["cloudflare", "cloudflare"], ["far", "tcp", "other"]])
    }

    fn eligible(selection: &Selection, endpoint: Option<&str>, route: Option<&str>) -> Result<Vec<usize>> {
        let path = wanted(&Abort::new(), Duration::ZERO, &Recorder::default()).path;
        let (endpoint_id, route_id) = (endpoint.map(str::to_owned), route.map(str::to_owned));
        selection.eligible(&Path { endpoint_id, route_id, ..path })
    }

    #[test]
    fn rules_and_locks_only_narrow_the_configured_exit() {
        let open = selection(lines(), json!({}));
        let locked = selection(lines(), json!({"routePolicy": "locked"}));
        let conflict = "出口或线路与当前锁定规则冲突";
        for (endpoint, route, free, fixed) in [
            (None, None, Ok(vec![0, 1]), Ok(vec![0])),
            (Some("exit"), None, Ok(vec![0, 1]), Ok(vec![0])),
            (None, Some("cloudflare"), Ok(vec![1]), Err(conflict)),
            (None, Some("uu"), Ok(vec![0]), Ok(vec![0])),
            // 只指定线路时使用它所属的出口。
            (None, Some("far"), Ok(vec![2]), Err(conflict)),
            (Some("other"), None, Ok(vec![2]), Err(conflict)),
            (Some("exit"), Some("far"), Err(conflict), Err(conflict)),
            (Some("missing"), None, Err(conflict), Err(conflict)),
            (None, Some("missing"), Err("规则指定的线路不存在"), Err("规则指定的线路不存在")),
        ] {
            for (selection, expected) in [(&open, free), (&locked, fixed)] {
                let found = eligible(selection, endpoint, route);
                if let Err(fault) = &found {
                    assert_eq!((fault.code(), fault.stage.as_deref()), ("ERR_ROUTE_RULE", Some("TRANSPORT")));
                }
                assert_eq!(found.map_err(|fault| fault.to_string()), expected.map_err(str::to_owned));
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
        let selection = Selection::new(&profile(&lines(), json!({})), &common(), Some(identity()), None).unwrap();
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
            let mut profile = profile(&json!([["plain", "tcp"]]), json!({}));
            let route = &mut profile.routes[0];
            route.server_name = Some("localhost".into());
            (route.token_file, route.ca_file) = (token_file.map(str::to_owned), Some(ca_file.into()));
            Selection::new(&profile, &common(), None, None).err().map(|fault| fault.to_string()).unwrap_or_default()
        };
        let [anonymous, public, private] = [(None, ""), (token.to_str(), ""), (token.to_str(), "/missing/ca.pem")]
            .map(|(token, ca)| failure(token, ca));
        std::fs::remove_file(&token).unwrap();
        assert!(anonymous.starts_with("必须设置客户端凭据"));
        assert_eq!(public, "");
        assert!(private.starts_with("ENOENT"));
    }
}
