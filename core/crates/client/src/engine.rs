//! 可以反复启动和停止、运行中更换配置的入口。

use crate::{
    Host, bridge,
    checks::{Check as Claimed, Checks},
    connection::Local,
    fixed, http,
    metrics::{Connection, Metrics, Totals, reject},
    open::Entry,
    probe::{self, Report, Runner},
    socks5,
};
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::net::TcpStream;
use wataru_base::{
    Abort, Fault, Result, Target,
    clock::{iso_now, within},
    config::HANDSHAKE,
    events::{Publisher, Subscription, event},
    fault::TIMED_OUT,
    listener::{address_text, local_host},
    log::log,
    resolve::{Resolver, literal},
    service::{Slot, Slots, listen, serve},
    sock::{LINGER, tune},
    tasks::Tasks,
};
use wataru_config::{Change, Configuration, DEFAULT_NETWORK, Plan, RouteStatus, Selection};
use wataru_policy::{Request, database::read_database};
use wataru_routing::{Candidate, LineID, LineReport, Options, Preview, Router, preview};
use wataru_tls::{BridgeIdentity, Trust, WebTls};
use wataru_tunnel::{Tcp, open::Identity};

/// 运行一个入口所需的全部内容。
pub struct Settings {
    pub configuration: Configuration,
    /// 传输组件此刻的状态。内核直接拨号的线路不必给出，之后的变化用 [`Engine::update`] 送达。
    pub lines: Vec<RouteStatus>,
    /// 直接给出的出口身份，键为出口标识。没有给出的从配置引用的文件读取。
    pub identities: HashMap<String, Identity>,
    /// 在线更新的规则库。不存在时使用随程序发布的快照。
    pub rules_file: Option<PathBuf>,
    /// 当前网络的标识，`/` 之前的部分是网络类别。
    pub network_id: Option<String>,
    /// 系统扩展使用的本机桥。
    pub bridge: Option<Bridge>,
    /// 直连目标的名称解析。
    pub resolver: Resolver,
    /// 链路检查核对目标网站所用的信任，与出口身份无关。
    pub sites: Trust,
    /// 不做分流，包括回环在内的全部目标都按默认出口处理。
    pub unfiltered: bool,
    /// 定期检查各线路能否到达出口。自动选路和状态显示依赖它；只有一条线路又不关心状态时可以关闭，不产生
    /// 业务以外的连接。更换配置时仍会确认新的线路。
    pub monitor: bool,
}

/// 本机桥的身份和端口。端口为 0 时由系统分配。
#[derive(Clone)]
pub struct Bridge {
    pub identity: BridgeIdentity,
    pub port: u16,
}

impl Settings {
    /// 只有业务配置，其余取默认值。
    pub fn new(configuration: Configuration) -> Self {
        Self {
            configuration,
            lines: Vec::new(),
            identities: HashMap::new(),
            rules_file: None,
            network_id: None,
            bridge: None,
            // 系统解析保留 hosts、搜索域和本地名称，但不给出有效期，因此逐次解析。
            resolver: Resolver::new(Duration::ZERO),
            sites: Trust::bundled(),
            unfiltered: false,
            monitor: true,
        }
    }
}

/// 入口引擎。丢弃时停止监听并断开全部会话。
///
/// 所有方法都须在 tokio 运行时内调用。
pub struct Engine {
    host: Arc<dyn Host>,
    publisher: Publisher,
    web: WebTls,
    settings: Mutex<Settings>,
    /// 启动和停止依次进行。
    turn: tokio::sync::Mutex<()>,
    running: Mutex<Option<Arc<Running>>>,
}

struct Running {
    tasks: Tasks,
    entry: Arc<Entry>,
    checks: Checks,
    address: SocketAddr,
    since: String,
    bridge: Option<Value>,
    /// 停止时触发，正在准备的配置随之放弃。
    stopping: Abort,
    /// 正在准备的配置，被后来的取代时触发。
    preparing: Mutex<Abort>,
}

/// 实际监听的地址。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listening {
    pub address: SocketAddr,
    pub since: String,
}

/// 入口此刻的状态。
#[derive(Clone, Debug)]
pub struct Snapshot {
    /// 没有监听时为空，以下各项也随之为空。
    pub listening: Option<Listening>,
    /// 换过几次配置，从 1 开始。
    pub generation: u64,
    pub selection: Selection,
    pub lines: Vec<LineReport>,
    pub connections: Vec<Connection>,
    pub totals: Totals,
}

/// 准备好、还没有生效的配置。丢弃即放弃。
pub struct Prepared {
    running: Arc<Running>,
    candidate: Candidate,
    configuration: Configuration,
    signal: Abort,
}

/// 一次线路检查的结果：已经通过出口的身份核对和客户端认证，没有访问任何目标。
pub type Check = LineReport;

fn stopped() -> Fault {
    Fault::new("ERR_STATE", "入口没有运行")
}

/// 检查配置，不读取身份文件。
fn plan(configuration: Configuration, rules_file: Option<&std::path::Path>) -> Result<Plan> {
    let plan = Plan::new(configuration)?;
    let policy = plan.compile(&read_database(rules_file)?)?;
    plan.check_tunnel(&policy)?;
    Ok(plan)
}

impl Engine {
    /// 检查配置并准备引擎，不开始监听，也不读取身份文件。
    pub fn new(host: impl Host, settings: Settings) -> Result<Self> {
        plan(settings.configuration.clone(), settings.rules_file.as_deref())?;
        Ok(Self {
            host: Arc::new(host),
            publisher: Publisher::default(),
            web: WebTls::new(&settings.sites),
            settings: Mutex::new(settings),
            turn: tokio::sync::Mutex::default(),
            running: Mutex::default(),
        })
    }

    fn settings(&self) -> MutexGuard<'_, Settings> {
        self.settings.lock().expect("入口设置锁")
    }

    fn running(&self) -> Option<Arc<Running>> {
        self.running.lock().expect("入口状态锁").clone()
    }

    /// 开始监听，返回实际绑定的地址。已经在运行时返回 `ERR_STATE`。中途放弃等待不会留下监听。
    pub async fn start(&self) -> Result<Listening> {
        let _turn = self.turn.lock().await;
        if self.running().is_some() {
            return Err(Fault::new("ERR_STATE", "入口已在运行"));
        }
        let tasks = Tasks::new();
        let abandoned = tasks.cancel_on_drop(Fault::aborted("入口启动已放弃"));
        let started = self.launch(&tasks).await;
        let running = match started {
            Ok(running) => Arc::new(running),
            Err(fault) => {
                // 本机桥可能已经在监听，失败时不能留下它。
                tasks.finish(Fault::aborted("入口启动失败"), LINGER).await;
                return Err(fault);
            }
        };
        let listening = running.listening();
        *self.running.lock().expect("入口状态锁") = Some(running);
        abandoned.release();
        Ok(listening)
    }

    async fn launch(&self, tasks: &Tasks) -> Result<Running> {
        let (plan, lines, options, bridge, unfiltered) = {
            let settings = self.settings();
            let notified = self.host.clone();
            let options = Options {
                identities: settings.identities.clone(),
                rules_file: settings.rules_file.clone(),
                notify: Some(Arc::new(move |route: &str, port| notified.connected(route, port))),
                resolver: settings.resolver.clone(),
                network_id: settings.network_id.clone(),
                monitor: settings.monitor,
            };
            let plan = plan(settings.configuration.clone(), settings.rules_file.as_deref())?;
            (plan, settings.lines.clone(), options, settings.bridge.clone(), settings.unfiltered)
        };
        let inbound = plan.configuration().inbound.clone();
        let (common, target) = (inbound.common(), inbound.target()?);
        let released = self.host.clone();
        let router = Router::new(plan, lines, options, Arc::new(move |line| released.released(line)))?;
        let metrics = Metrics::new(self.publisher.clone(), tasks.clone());
        let entry = Arc::new(Entry { router, target, unfiltered, metrics });
        // 先于业务监听：扩展收到监听通知后就会连接本机桥。
        let bridge = match bridge {
            Some(Bridge { identity, port }) => {
                let host = self.host.clone();
                Some(bridge::start(entry.clone(), host, tasks, port, common.max_connections, &identity).await?)
            }
            None => None,
        };
        let listening = listen(&common.host, common.port).await?;
        let address = listening.address;
        // 动态端口每次启动都可能不同，监听成功后才能检查线路是否指回自己。
        entry.router.bind(Target::new(address_text(&address), address.port()))?;
        let (checks, stopping) = (Checks::default(), Abort::new());
        let (sessions, own, claims, closing) = (tasks.clone(), entry.clone(), checks.clone(), stopping.clone());
        tasks.spawn(async move {
            let slots = Slots::new(common.max_connections);
            let metrics = own.metrics.clone();
            let dropped = move |count| {
                metrics.publish(event(json!({
                    "source": "client", "level": "WARN", "kind": "client.dropped", "stage": "LOCAL",
                    "message": "连接数已达上限", "count": count,
                })));
            };
            let accept = |stream: TcpStream, peer: SocketAddr, slot| {
                let check = stream.local_addr().ok().and_then(|local| claims.claim(peer, local));
                sessions.spawn(handle(own.clone(), stream, peer, check, slot));
            };
            tokio::select! {
                never = serve(&listening, &slots, dropped, accept) => match never {},
                _ = closing.aborted() => {}
            }
        });
        Ok(Running {
            tasks: tasks.clone(),
            entry,
            checks,
            address,
            since: iso_now(),
            bridge,
            stopping,
            preparing: Mutex::default(),
        })
    }

    /// 停止监听并断开全部会话，返回时端口和连接都已释放。没有运行时直接返回。中途放弃等待时，剩下的会话
    /// 立即断开。
    pub async fn stop(&self) {
        let _turn = self.turn.lock().await;
        let running = self.running.lock().expect("入口状态锁").take();
        if let Some(running) = running {
            let _abandoned = running.tasks.cancel_on_drop(Fault::aborted("入口已停止"));
            running.stopping.abort(stopped());
            // 对端可能停止读取，中断和礼貌关闭都有期限，不能因此停不下来。
            within(LINGER, running.entry.metrics.interrupt(Fault::aborted("入口已停止"))).await;
            running.tasks.finish(Fault::aborted("入口已停止"), LINGER * 2).await;
        }
    }

    /// 换成另一份配置的代价。没有运行时与保存的配置比较。
    pub fn compare(&self, configuration: Configuration) -> Result<Change> {
        let rules_file = self.settings().rules_file.clone();
        let next = plan(configuration, rules_file.as_deref())?;
        match self.running() {
            Some(running) => Ok(running.entry.router.current().plan().change(&next)),
            None => Ok(Plan::new(self.settings().configuration.clone())?.change(&next)),
        }
    }

    /// 准备另一份配置：读取会用到的身份，并在默认出口有变化时等到它有一条线路通过认证。不访问业务目标，也不
    /// 影响正在使用的配置。`lines` 是传输组件此刻的状态，`reload` 要求即使配置相同也重新读取身份。
    ///
    /// 后来的准备取代先前的，被取代的以 `ERR_SUPERSEDED` 结束。监听地址等不能热切换的设置有变化时返回
    /// `ERR_RESTART_REQUIRED`。
    pub async fn prepare(
        &self,
        configuration: Configuration,
        lines: Vec<RouteStatus>,
        reload: bool,
        signal: &Abort,
        limit: Duration,
    ) -> Result<Prepared> {
        let running = self.running().ok_or_else(stopped)?;
        let rules_file = self.settings().rules_file.clone();
        let next = plan(configuration.clone(), rules_file.as_deref())?;
        let current = running.entry.router.current();
        if let Change::Restart(fields) = current.plan().change(&next) {
            let message = format!("这些设置要重新启动入口才能生效：{}", fields.join("、"));
            return Err(Fault::new("ERR_RESTART_REQUIRED", message));
        }
        let verify = reload || !current.plan().same_exit(&next);
        let superseded = Abort::new();
        let earlier = std::mem::replace(&mut *running.preparing.lock().expect("候选配置锁"), superseded.clone());
        earlier.abort(Fault::new("ERR_SUPERSEDED", "已被新的选择取代"));
        let signal = Abort::any(&[signal.clone(), superseded, running.stopping.clone()]);
        let candidate = running.entry.router.prepare(next, lines, verify, &signal, limit).await?;
        Ok(Prepared { running, candidate, configuration, signal })
    }

    /// 让准备好的配置生效，返回新的代次。之后开始的业务全部按新配置处理；已有连接留在原来的路径上。
    pub fn commit(&self, prepared: Prepared) -> Result<u64> {
        let Prepared { running, candidate, configuration, signal } = prepared;
        // 与后来的准备互斥：它一旦开始，这一份就不能再生效。
        let preparing = running.preparing.lock().expect("候选配置锁");
        signal.check()?;
        let generation = running.entry.router.commit(candidate);
        self.settings().configuration = configuration;
        drop(preparing);
        self.publisher.publish(event(json!({
            "source": "client", "level": "INFO", "kind": "route.applied", "message": "已换用新的配置",
            "generation": generation,
        })));
        Ok(generation)
    }

    /// 换成另一份配置并立即生效，见 [`Engine::prepare`]。运行参数相同时不做任何事，返回当前代次。
    pub async fn apply(&self, configuration: Configuration, signal: &Abort) -> Result<u64> {
        if self.compare(configuration.clone())? == Change::None {
            let running = self.running().ok_or_else(stopped)?;
            self.settings().configuration = configuration;
            return Ok(running.entry.router.generation());
        }
        let limit = self.patience();
        self.commit(self.prepare(configuration, Vec::new(), false, signal, limit).await?)
    }

    /// 只更换默认出口和线路。
    pub async fn select(&self, selection: Selection, signal: &Abort) -> Result<u64> {
        let configuration = Configuration { selection, ..self.configuration() };
        self.apply(configuration, signal).await
    }

    /// 等待新线路通过认证的默认期限：组件启动和一次完整的建链。
    fn patience(&self) -> Duration {
        self.settings().configuration.inbound.common().connect * 2
    }

    /// 检查一条线路能否到达它的出口：核对身份、提交凭据并取得能力，不访问任何目标，也不改变默认出口。
    pub async fn check(
        &self,
        route_id: &str,
        lines: Vec<RouteStatus>,
        signal: &Abort,
        limit: Duration,
    ) -> Result<Check> {
        self.verify(self.configuration().focused(route_id), lines, signal, limit).await
    }

    /// 同 [`Engine::check`]，检查的是给出的配置里默认出口所选的线路。它不必是正在使用的配置。
    pub async fn verify(
        &self,
        configuration: Configuration,
        lines: Vec<RouteStatus>,
        signal: &Abort,
        limit: Duration,
    ) -> Result<Check> {
        let running = self.running().ok_or_else(stopped)?;
        let signal = Abort::any(&[signal.clone(), running.stopping.clone()]);
        let plan = Plan::new(configuration)?;
        let candidate = running.entry.router.prepare(plan, lines, true, &signal, limit).await?;
        Ok(candidate.reports().swap_remove(0))
    }

    /// 预览一个目标会怎样处理，与实际建链使用同一份规则和线路安排，不访问网络。没有运行时按保存的配置判定。
    pub fn preview(&self, request: &Request<'_>) -> Result<Preview> {
        let running = self.running();
        let settings = self.settings();
        let purpose = Entry::purpose(settings.configuration.inbound.fixed_target.is_some(), settings.unfiltered);
        if let Some(running) = running {
            return running.entry.router.current().preview(purpose, request);
        }
        let plan = Plan::new(settings.configuration.clone())?;
        let policy = plan.compile(&read_database(settings.rules_file.as_deref())?)?;
        preview(&plan, &policy, purpose, request, settings.network_id.as_deref().unwrap_or(DEFAULT_NETWORK))
    }

    /// 写入传输组件的最新状态。
    pub fn update(&self, lines: Vec<RouteStatus>) {
        self.settings().lines.clone_from(&lines);
        if let Some(running) = self.running() {
            running.entry.router.update(lines);
        }
    }

    /// 网络已变化：作废学习结果和 DNS 缓存，取消还没有接通的建链，并重新检查线路。
    pub fn network_changed(&self, id: Option<String>) {
        self.settings().network_id.clone_from(&id);
        if let Some(running) = self.running() {
            running.entry.router.network_changed(id);
        }
    }

    /// 清除自动代理的学习结果。
    pub fn clear_learning(&self) {
        if let Some(running) = self.running() {
            running.entry.router.current().clear_learning();
        }
    }

    /// 重新读取规则库。失败时保留原规则。
    pub fn reload_rules(&self) -> Result<()> {
        self.running().map_or(Ok(()), |running| running.entry.router.reload_rules())
    }

    /// 像普通应用一样经本地入口执行一轮链路检查。
    pub async fn probe(
        &self,
        plan: &probe::Plan,
        signal: &Abort,
        report: impl Fn(&Report) + Send + Sync + 'static,
    ) -> Result<Vec<Report>> {
        let running = self.running().ok_or_else(stopped)?;
        let runner =
            Runner { checks: running.checks.clone(), entry: local_address(running.address), web: self.web.clone() };
        let signal = Abort::any(&[signal.clone(), running.stopping.clone()]);
        Ok(running.tasks.within(runner.run(plan, &signal, report)).await)
    }

    /// 断开一条业务连接，标识见 [`Snapshot::connections`]。没有这条连接时返回 `false`。
    pub fn disconnect(&self, id: &str) -> bool {
        self.running().is_some_and(|running| running.entry.metrics.disconnect(id))
    }

    /// 仍有快照或连接在使用的线路。没有运行时为空。
    pub fn lines(&self) -> Vec<LineID> {
        self.running().map(|running| running.entry.router.lines()).unwrap_or_default()
    }

    /// 当前保存的业务配置。
    pub fn configuration(&self) -> Configuration {
        self.settings().configuration.clone()
    }

    /// 是否为固定 TCP 映射。
    pub fn is_fixed(&self) -> bool {
        self.settings().configuration.inbound.fixed_target.is_some()
    }

    /// 本机桥的连接信息，含令牌。
    pub fn bridge(&self) -> Option<Value> {
        self.running()?.bridge.clone()
    }

    pub fn snapshot(&self) -> Snapshot {
        let selection = self.settings().configuration.selection.clone();
        let Some(running) = self.running() else {
            let (lines, connections, totals) = (Vec::new(), Vec::new(), Totals::default());
            return Snapshot { listening: None, generation: 0, selection, lines, connections, totals };
        };
        let Entry { router, metrics, .. } = &*running.entry;
        Snapshot {
            listening: Some(running.listening()),
            generation: router.generation(),
            selection,
            lines: router.current().reports(),
            connections: metrics.connections(),
            totals: metrics.totals(),
        }
    }

    /// 计量、连接、线路和学习结果的完整采样，字段是与控制台之间的契约。
    pub fn sample(&self) -> Map<String, Value> {
        let Some(running) = self.running() else { return Map::new() };
        let mut sample = running.entry.metrics.sample();
        sample.extend(running.entry.router.sample());
        sample
    }

    /// 从此刻起的业务记录。
    pub fn subscribe(&self) -> Subscription {
        self.publisher.subscribe()
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if let Some(running) = self.running.get_mut().expect("入口状态锁").take() {
            running.stopping.abort(stopped());
            running.tasks.cancel(Fault::aborted("入口已释放"));
        }
    }
}

impl Running {
    fn listening(&self) -> Listening {
        Listening { address: self.address, since: self.since.clone() }
    }
}

/// 链路检查应当连接的地址，通配监听换成同族回环。链路本地地址要保留接口编号，否则无法连接。
fn local_address(address: SocketAddr) -> SocketAddr {
    let mut local = literal(&local_host(&address_text(&address))).unwrap_or(address);
    local.set_port(address.port());
    local
}

async fn handle(entry: Arc<Entry>, stream: TcpStream, peer: SocketAddr, check: Option<Arc<Claimed>>, slot: Slot) {
    tune(&stream);
    let peer = format!("{}:{}", address_text(&peer), peer.port());
    // 名额随本地连接归还，不等隧道收尾：应用已正常关闭时，它的下一条连接不应被拒绝。
    let local = Local { tcp: Tcp::new(stream).holding(slot), peer, check: check.clone() };
    let session = Box::pin(dispatch(entry, local));
    match &check {
        Some(check) => check.supervise(session).await,
        None => session.await,
    }
}

async fn dispatch(entry: Arc<Entry>, local: Local) {
    if let Some(target) = &entry.target {
        return fixed::serve(&entry, local, target).await;
    }
    // 两种代理共用一个端口，由首字节区分。
    match within(HANDSHAKE, local.tcp.first()).await {
        Some(Ok(Some(socks5::VERSION))) => socks5::serve(&entry, local).await,
        Some(Ok(Some(_))) => http::serve(entry, local).await,
        // 只连接不发数据的探测。
        Some(_) => {}
        None => {
            log(format_args!("拒绝 {}: 握手超时（{}ms）", local.peer, HANDSHAKE.as_millis()));
            reject(&entry.metrics, local.check.as_ref(), None, TIMED_OUT);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_connect_to_an_address_of_the_same_family() {
        for (listening, reachable) in [
            ("127.0.0.1:57724", "127.0.0.1:57724"),
            ("0.0.0.0:57724", "127.0.0.1:57724"),
            ("[::]:57724", "[::1]:57724"),
            // 没有接口编号就无法连接链路本地地址。
            ("[fe80::1%7]:57724", "[fe80::1%7]:57724"),
        ] {
            assert_eq!(local_address(listening.parse().unwrap()), reachable.parse().unwrap());
        }
    }
}
