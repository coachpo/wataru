//! 对协议栈每条请求的处理。
//!
//! 归属、解析或入口核验有一处得不到结论就拒绝这条连接，不能落到默认动作。

use super::{
    Clock, Decide, Evidence, Family, Owner, Refusal, Resolve, Subject,
    config::{Config, Worker},
    groups,
    leases::{Command, Control, Operation, Page},
    names::Names,
    origin::Origin,
    owner::{Owners, Proof},
    resolver,
    router::{Grounds, Router, Verdict},
    rules::Table,
};
use futures::{
    FutureExt,
    future::{LocalBoxFuture, Shared},
    poll,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    cell::{RefCell, RefMut},
    collections::{HashMap, HashSet, VecDeque},
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    rc::Rc,
    time::Duration,
};
use tokio::task::spawn_local;
use wataru_base::clock::sleep;

const INVALID: Refusal = Refusal("invalid");
const LOOP: Refusal = Refusal("loop");

/// 等待拨号结果的上限，毫秒。逾期的结果不再采用。
const FLIGHT: f64 = 120_000.0;
/// 查看缓存管理请求的间隔。
const CONTROL: Duration = Duration::from_millis(250);

/// 一条新的 TCP 连接。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Connection {
    /// 请求号，在一次接管内递增。
    pub id: u64,
    pub source: SocketAddr,
    pub target: SocketAddr,
}

/// 对一条新连接的处置。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Proxy {
        port: u16,
        target: String,
        /// 连不上首选入口本身时依次改用的端口。
        alternatives: Vec<u16>,
    },
    Direct {
        target: IpAddr,
    },
    Reject,
}

/// 一次拨号的结果。
#[derive(Clone, Copy, Debug)]
pub struct Report {
    pub id: u64,
    /// 入口的端口，直连时为 0。
    pub port: u16,
    pub success: bool,
    pub latency_ms: u64,
    /// 连不上本机入口，目标还没有交付。
    pub unavailable: bool,
}

pub type Emit = Rc<dyn Fn(Value)>;
type Identify = Rc<dyn Fn(Connection, i64) -> LocalBoxFuture<'static, Owner>>;
/// 一条连接的来源。首次等待时才查询，判定和展示共用一次结果。
type Attribution = Shared<LocalBoxFuture<'static, Rc<Owner>>>;

/// 引擎依赖的外部能力，测试可以替换。
pub struct Host {
    pub clock: Clock,
    pub owners: Rc<Owners>,
    /// 查询连接的来源，参数是连接和它建立的系统时间。
    pub identify: Identify,
    pub resolve: Resolve,
}

impl Host {
    pub fn system(config: &Config) -> Self {
        let clock = Clock::system();
        let owners = Rc::new(Owners::new(config.owner_helper.clone(), clock.now.clone()));
        let source = owners.clone();
        Self {
            clock,
            owners,
            identify: Rc::new(move |connection, opened_at| {
                let owners = source.clone();
                async move { owners.identify(connection.source, connection.target, opened_at).await }.boxed_local()
            }),
            resolve: Rc::new(|host, family, servers| {
                async move {
                    let servers: Vec<_> = servers.iter().map(|server| SocketAddr::new(*server, 53)).collect();
                    resolver::lookup(&host, family, &servers).await
                }
                .boxed_local()
            }),
        }
    }
}

pub struct Decider {
    router: Rc<Router>,
    /// 是否为控制台的连接列表报告来源。
    activity: bool,
    /// 有物理接口可以直连的地址族。
    physical: Vec<Family>,
    /// 各入口监听进程的证明，以端口为键。需要保护时才有。
    proofs: Option<HashMap<u16, Proof>>,
    /// 本次接管登记的代理内核。
    own: Rc<HashSet<i64>>,
    host: Host,
    emit: Emit,
    flights: RefCell<HashMap<u64, Flight>>,
}

/// 已经选定、正在拨号的连接。
struct Flight {
    /// 还没有结果的端口，当前拨号的在最前。
    ports: VecDeque<u16>,
    destination: String,
    since: f64,
}

#[derive(Serialize)]
struct Decided {
    event: &'static str,
    id: u64,
    #[serde(flatten)]
    verdict: Verdict,
}

/// 判定过程中逐步确定、用于报告的内容。
struct Trace {
    host: String,
    is_address: bool,
    group: Option<String>,
    grounds: Grounds,
}

/// 实际连接的外部事实。
struct Live<'a> {
    names: &'a Names,
    owner: Attribution,
    needed: &'a dyn Fn() -> bool,
}

impl Evidence for Live<'_> {
    fn owner(&self) -> LocalBoxFuture<'_, Rc<Owner>> {
        self.owner.clone().boxed_local()
    }

    fn resolve<'a>(&'a self, host: &'a str, family: Family) -> LocalBoxFuture<'a, Decide<IpAddr>> {
        if !(self.needed)() {
            return std::future::ready(Err(Refusal("dns_failed"))).boxed_local();
        }
        self.names.physical(host, family).boxed_local()
    }
}

impl Decider {
    /// 编译配置。启用连接列表时开始处理控制台的缓存管理请求，因此要在本地任务的上下文里调用。
    pub fn new(config: &Config, host: Host, emit: Emit) -> Decide<Self> {
        let router = Rc::new(Router::new(config, &host.clock, host.resolve.clone())?);
        let proofs = proofs(config, &router)?;
        let control = config.dns_control_path.clone().filter(|_| config.activity);
        let is_relative = |path: &Option<PathBuf>| path.as_ref().is_some_and(|path| !path.is_absolute());
        if is_relative(&config.profile_path) || is_relative(&control) {
            return Err(INVALID);
        }
        if let Some(path) = control {
            spawn_local(manage(Control::new(path), router.clone(), emit.clone()));
        }
        let physical = [(Family::V4, config.physical4), (Family::V6, config.physical6)];
        Ok(Self {
            router,
            activity: config.activity,
            physical: physical.into_iter().filter(|(_, index)| index.is_some()).map(|(family, _)| family).collect(),
            own: Rc::new(proofs.iter().flat_map(HashMap::values).map(|proof| proof.pid.into()).collect()),
            proofs,
            host,
            emit,
            flights: RefCell::default(),
        })
    }

    pub async fn tcp(&self, connection: Connection, needed: &dyn Fn() -> bool) -> Action {
        // 先记下连接的时间。换用新规则可能要编译一阵，之后再记会把期间才启动的进程也当作可能的来源。
        let owner = self.attribute(connection);
        let rules = self.rules(connection.id);
        if !needed() {
            return Action::Reject;
        }
        if self.activity {
            // 连接可能很快结束，不等规则用到就开始查询。迟到的结果仍按请求号对应这条连接。
            let _ = poll!(owner.clone());
        }
        let mut trace = Trace {
            host: connection.target.ip().to_string(),
            is_address: true,
            group: None,
            grounds: Grounds::default(),
        };
        let evidence = Live { names: &self.router.names, owner, needed };
        let action = self.route(connection, &rules, &evidence, &mut trace).await.unwrap_or_else(|Refusal(reason)| {
            trace.grounds.reason = Some(reason);
            Action::Reject
        });
        if needed() {
            self.announce(connection, &action, trace, evidence.owner);
        }
        action
    }

    /// 判定开始时使用的规则表。控制台已经发布新版本时，先换用新版本。
    fn rules(&self, id: u64) -> Rc<Table> {
        if let Some(ok) = self.router.rules.refresh() {
            (self.emit)(json!({ "event": "profile", "id": id, "ok": ok }));
        }
        self.router.rules.current()
    }

    fn attribute(&self, connection: Connection) -> Attribution {
        let (identify, own) = (self.host.identify.clone(), self.own.clone());
        let opened_at = (self.host.clock.wall)();
        let owner = async move {
            let owner = identify(connection, opened_at).await;
            // 即使看起来像普通应用，也不能把本次登记的代理内核当作用户程序。
            let is_own = owner.pid.is_some_and(|pid| own.contains(&pid));
            let forwarder = || Owner { origin_status: Some("forwarder".to_owned()), ..Owner::default() };
            Rc::new(if is_own { forwarder() } else { owner })
        };
        owner.boxed_local().shared()
    }

    async fn route(
        &self,
        connection: Connection,
        rules: &Table,
        evidence: &Live<'_>,
        trace: &mut Trace,
    ) -> Decide<Action> {
        let port = connection.target.port();
        if port == 0 {
            return Err(INVALID);
        }
        let target = self.router.names.identify(connection.target.ip())?;
        trace.host.clone_from(&target.host);
        trace.is_address = target.address.is_some();
        if self.proofs.is_some() {
            confirm(&*evidence.owner.clone().await)?;
        }
        let mut subject = Subject::new(&target.host, target.address, target.family, port, evidence);
        subject.source_port = Some(connection.source.port());
        let destination = self.router.choose(rules, &subject, &mut trace.grounds).await?;
        if !(evidence.needed)() {
            return Ok(Action::Reject);
        }
        trace.group = destination.starts_with("group:").then(|| destination.clone());
        let (action, ports) = match &*destination {
            "reject" => return Ok(Action::Reject),
            "direct" => {
                trace.grounds.entry_id = Some("direct".to_owned());
                if !target.family.is_some_and(|family| self.physical.contains(&family)) {
                    return Err(LOOP);
                }
                // 按地址规则判定时查过的域名沿用同一次解析，重查可能改变落点。
                let address = match target.address {
                    Some(address) => address,
                    None => subject.resolve().await?,
                };
                (Action::Direct { target: address }, VecDeque::from([0]))
            }
            _ => {
                let mut candidates = self.router.candidates(&destination, Some(connection.id))?;
                let port = |entry: &String| self.router.listeners.port(entry).expect("候选都是登记过的入口");
                let ports: VecDeque<_> = candidates.iter().map(port).collect();
                trace.grounds.entry_id = Some(candidates.swap_remove(0));
                let alternatives = ports.iter().skip(1).copied().collect();
                (Action::Proxy { port: ports[0], target: target.host, alternatives }, ports)
            }
        };
        let since = (self.host.clock.now)();
        self.flights().insert(connection.id, Flight { ports, destination, since });
        Ok(action)
    }

    /// 报告判定，以及稍后查到的来源。
    fn announce(&self, connection: Connection, action: &Action, trace: Trace, owner: Attribution) {
        let Trace { host, is_address, group, grounds } = trace;
        let (action, resolved) = match action {
            Action::Proxy { .. } => ("proxy", None),
            Action::Direct { target } => ("direct", Some(*target)),
            Action::Reject => ("reject", None),
        };
        let verdict = Verdict { action, grounds };
        (self.emit)(json!(Decided { event: "decision", id: connection.id, verdict }));
        if self.activity {
            let dns_method = match action {
                "reject" => "none",
                _ if is_address => "ip",
                "proxy" => "proxy",
                _ => self.router.names.upstream(&host).name(),
            };
            let origin = Origin { connection, host, group, dns_method, resolved };
            let emit = self.emit.clone();
            spawn_local(async move { emit(origin.event(&*owner.await)) });
        }
    }

    /// 应答一条发给虚拟解析器的查询。无效或不属于接管范围时没有结果。
    pub async fn dns(&self, id: u64, packet: &[u8], needed: &dyn Fn() -> bool) -> Option<Vec<u8>> {
        let is_direct = |host: &str| self.rules(id).allows_direct_dns(host) && needed();
        self.router.names.query(packet, is_direct).await.ok()
    }

    /// 已经接受本次连接的是不是核实过的入口进程。
    ///
    /// SOCKS 问候只证明协议相符。交付真实目标之前，按服务端方向核对已接受的连接，防止监听退出、
    /// 端口被另一进程重用时误交目标。查不到，或者核对期间撤回了入口，都不是。
    pub async fn verify(&self, port: u16, peer: u16) -> bool {
        let proof = self.proofs.as_ref().and_then(|proofs| proofs.get(&port));
        let Some(proof) = proof.filter(|_| peer != 0 && peer != port) else { return false };
        let is_permitted = || self.router.listeners.allows(port);
        is_permitted() && self.host.owners.verify(*proof, port, peer).await && is_permitted()
    }

    /// 记录拨号结果。不属于当前拨号的结果忽略。
    pub fn report(&self, report: &Report) {
        let Report { id, port, success, latency_ms, unavailable } = *report;
        let mut flights = self.flights();
        let Some(flight) = flights.get_mut(&id).filter(|flight| flight.ports[0] == port) else { return };
        let entry = self.router.listeners.id(port).unwrap_or("direct");
        // 目标自身的错误不影响入口的健康状态。
        if success || unavailable {
            let target = &*flight.destination;
            let report = groups::Report { id: Some(id), ok: success, latency_ms: latency_ms as f64, target };
            self.router.groups.report(entry, &report);
        }
        // 只有连不上本机入口时，协议栈才会改用下一个候选。
        flight.ports.pop_front();
        if success || !unavailable || flight.ports.is_empty() {
            flights.remove(&id);
        }
        (self.emit)(json!({
            "event": "result", "id": id, "entryID": entry, "success": success, "latencyMs": latency_ms,
        }));
    }

    /// 正在拨号的连接，不含已经逾期的。
    fn flights(&self) -> RefMut<'_, HashMap<u64, Flight>> {
        let time = (self.host.clock.now)();
        let mut flights = self.flights.borrow_mut();
        flights.retain(|_, flight| time - flight.since < FLIGHT);
        flights
    }
}

/// 来源必须已经由套接字确认。转发组件的外层连接再交给代理会成环，因此同样拒绝。
fn confirm(owner: &Owner) -> Decide<()> {
    if owner.origin_status.as_deref() == Some("forwarder") {
        return Err(LOOP);
    }
    let is_known = owner.origin_status.as_deref() == Some("socket")
        && owner.pid.is_some_and(|pid| (1..=i32::MAX.into()).contains(&pid))
        && owner.process.as_ref().is_some_and(|name| !name.is_empty());
    if is_known { Ok(()) } else { Err(Refusal("owner_unknown")) }
}

/// 控制台在接管前核实的监听进程，每个入口恰好一条。运行期间只能撤回，不能把旧入口关联到新的进程。
fn proofs(config: &Config, router: &Router) -> Decide<Option<HashMap<u16, Proof>>> {
    if !config.protect_forwarders && config.worker_proof.is_none() {
        return Ok(None);
    }
    let mut proofs = HashMap::new();
    for Worker { id, pid, opened_at_ms } in config.worker_proof.as_ref().ok_or(INVALID)? {
        let port = router.listeners.port(id).ok_or(INVALID)?;
        let proof = Proof { pid: *pid, opened_at: *opened_at_ms };
        if *pid < 1 || *opened_at_ms < 1 || proofs.insert(port, proof).is_some() {
            return Err(INVALID);
        }
    }
    if proofs.len() == config.entries.len() { Ok(Some(proofs)) } else { Err(INVALID) }
}

/// 处理控制台查看和清理虚拟地址的请求。不能只等文件变化的通知：请求可能在第一次查看之前就已经发布。
async fn manage(mut control: Control, router: Rc<Router>, emit: Emit) {
    loop {
        sleep(CONTROL).await;
        let Some(Command { serial, action, offset }) = control.poll() else { continue };
        let is_clearing = action == Operation::Clear;
        if is_clearing {
            router.names.clear();
        }
        let Page { total, offset, entries } = router.names.page(if is_clearing { 0 } else { offset });
        emit(json!({
            "event": "dnsCache", "id": 0, "serial": serial, "cleared": is_clearing,
            "total": total, "offset": offset, "entries": entries,
        }));
    }
}
