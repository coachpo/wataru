//! 一份配置得出的选路快照。
//!
//! 流、DNS 与系统扩展共用同一份规则、线路状态和学习结果。固定映射、链路检查和线路自身的拨号不经过
//! 分流规则。配置变化时由 [`Router`](crate::Router) 换上新的快照，旧快照里的结果不会带到新的里面。

use crate::{
    Destination, Lease, Path, Preview, Purpose, Watch,
    connect::{Session, Stream, Wanted, check_deadline},
    decide::{decide, preview},
    faults::{NETWORK_CHANGED, REJECTED, SUPERSEDED},
    learning::{Learned, Learning, Subject},
    selection::{LineReport, Selection},
};
use bytes::{BufMut, Bytes, BytesMut};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeSet, HashMap},
    path::{self, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::{
    net::{TcpStream, UdpSocket},
    task::JoinSet,
};
use wataru_base::{
    Abort, Fault, Result, Target,
    addr::is_ip,
    clock::{Tick, until},
    config::Common,
    dial::Dial,
    fault::{RESET, TIMED_OUT},
    listener::{SELF, conflicts},
    resolve::Resolver,
    sock::check_connected,
    tasks,
};
use wataru_config::{CaptureMode, Plan, Route, RouteStatus};
use wataru_dns::{Context, Dns, Question};
use wataru_policy::{
    self as policy, Action, Decision, Policy, Projection, database::read_database, domains::normalize_host,
};
use wataru_tunnel::{
    Channel, Tcp, Tunnel,
    open::{Identity, stage},
    packet::{Grant, Request, udp},
    proto::{Exact, TARGET, status},
};

const DIRECT: &str = "DIRECT";
const DNS_PORT: u16 = 53;
/// 系统的解析进程。它替别的程序查询，不能说明是哪个应用在访问。
const SYSTEM_RESOLVER: &str = "com.apple.mDNSResponder";

/// 线路真实建链成功后的通知，参数为线路标识与拨号端口。
pub type Notify = Arc<dyn Fn(&str, u16) + Send + Sync>;

/// 各份快照共用的环境。
#[derive(Clone)]
pub struct Options {
    /// 直接给出的出口身份，键为出口标识。没有给出的从配置引用的文件加载。
    pub identities: HashMap<String, Identity>,
    /// 在线更新的规则库。不存在时使用随包快照。
    pub rules_file: Option<PathBuf>,
    pub notify: Option<Notify>,
    /// 直连目标的系统解析。线路自身的拨号不受影响。
    pub resolver: Resolver,
    pub network_id: Option<String>,
    /// 定期检查各线路能否到达出口。
    pub monitor: bool,
}

impl Default for Options {
    fn default() -> Self {
        // 系统解析保留 hosts、搜索域和本地名称，但不给出有效期，因此逐次解析。
        let resolver = Resolver::new(Duration::ZERO);
        Self { identities: HashMap::new(), rules_file: None, notify: None, resolver, network_id: None, monitor: true }
    }
}

/// 一份配置的选路状态，流、DNS 与系统扩展共用同一份决策。
pub struct Network {
    limits: Limits,
    rules_file: Option<PathBuf>,
    pub(crate) selection: Arc<Selection>,
    learning: Learning,
    dns: Dns<Decision>,
    /// 切网和重载规则全程持有这把锁。开始建链时在锁内取得全部依据，不会用到一半新、一半旧的状态。
    current: Mutex<Current>,
    /// 出口一侧的解析器，用于判为代理的查询。
    upstream: Vec<String>,
    resolvers: Vec<String>,
    /// 连接线路本身需要解析的名称。
    bootstrap: BTreeSet<String>,
    /// 线路探测，随本对象一起结束。
    probes: Mutex<JoinSet<()>>,
    monitor: bool,
}

/// 一条业务从建链到结束适用的期限。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// 拨号、隧道握手与目标应答的共同期限。
    pub connect: Duration,
    /// 隧道存活超时。
    pub heartbeat: Duration,
    /// 背压、半关闭和普通 HTTP 无进展的期限。
    pub stall: Duration,
}

struct Current {
    policy: Arc<Policy>,
    /// 线路组件正在使用的外层地址与名称。
    outside: BTreeSet<String>,
}

/// 一次建链开始时的依据。
struct Basis {
    /// 除调用方外，切网也会取消它。
    signal: Abort,
    policy: Arc<Policy>,
    network: String,
    /// 学习表的代次。
    revision: u64,
}

/// 已接通、尚未交接的通道。丢弃它不会留下学习记录。
pub struct Ready {
    channel: Channel,
    learned: Learned,
    pending: Option<Abort>,
}

impl From<Channel> for Ready {
    fn from(channel: Channel) -> Self {
        Self { channel, learned: Learned::default(), pending: None }
    }
}

impl Ready {
    /// 本地连接仍有效时交接。直连和代理都必须保留选路时的网络代次直到这一步，
    /// 交接后切网不再中止这条 TCP 连接。
    pub fn hand_over(self) -> Result<Channel> {
        if let Some(pending) = self.pending {
            pending.check()?;
        }
        if let Some(fault) = self.channel.refusal() {
            return Err(fault);
        }
        // 直连尚未写过数据，此时只有套接字知道对端是否已经复位。
        if let Channel::Tcp(tcp) = &self.channel {
            check_connected(tcp.stream())?;
        }
        self.learned.commit();
        Ok(self.channel)
    }
}

/// 数据报会话的去向。
pub enum Opened {
    /// 由本机直接收发，仅限 UDP。
    Direct(UdpSocket),
    /// 经出口转发。
    Session { tunnel: Tunnel, grant: Grant },
}

/// 已选定去向的数据报会话。
pub(crate) struct Placed {
    pub opened: Opened,
    pub path: Path,
    /// 所在线路的编号，直连时为 0。
    pub number: u64,
}

impl Network {
    /// `leases` 与计划的线路一一对应。
    pub(crate) fn new(
        plan: Plan,
        states: Vec<RouteStatus>,
        options: &Options,
        leases: Vec<Arc<Lease>>,
    ) -> Result<Arc<Self>> {
        let policy = compile(&plan, options.rules_file.as_deref())?;
        let resolvers = match plan.configuration().capture.mode {
            CaptureMode::Tun => plan.tunnel_resolvers(),
            _ => plan.resolvers(),
        };
        let (upstream, bootstrap) = (plan.resolvers(), bootstrap(plan.routes()));
        let Common { connect, heartbeat, stall, .. } = plan.configuration().inbound.common();
        let selection = Arc::new(Selection::new(plan, options, &states, leases)?);
        let network = Self {
            limits: Limits { connect, heartbeat, stall },
            upstream,
            resolvers,
            bootstrap,
            rules_file: options.rules_file.clone(),
            learning: Learning::default(),
            dns: Dns::with_resolver(selection.connect, options.resolver.clone()),
            current: Mutex::new(Current { policy: Arc::new(policy), outside: BTreeSet::new() }),
            selection,
            probes: Mutex::default(),
            monitor: options.monitor,
        };
        network.update(states);
        Ok(Arc::new(network))
    }

    pub fn plan(&self) -> &Plan {
        &self.selection.plan
    }

    /// 建链、存活和无进展的期限。
    pub fn limits(&self) -> Limits {
        self.limits
    }

    fn current(&self) -> MutexGuard<'_, Current> {
        self.current.lock().expect("规则与网络锁")
    }

    fn basis(&self, signal: &Abort) -> Basis {
        let current = self.current();
        Basis {
            signal: self.selection.pending(signal),
            policy: current.policy.clone(),
            network: self.selection.network(),
            revision: self.learning.revision(),
        }
    }

    /// 入口已开始监听。端点指回监听时返回 `ERR_SELF`，否则启动健康检查。`verify` 表示有人在等检查的结果。
    pub(crate) fn bind(&self, listener: Target, verify: bool) -> Result<()> {
        self.selection.bind(listener)?;
        if self.plan().needs_routes() && (self.monitor || verify) {
            let mut probes = self.probes.lock().expect("探测任务锁");
            let selection = self.selection.clone();
            probes.spawn(async move { match selection.schedule().await {} });
            for endpoint in 0..self.selection.endpoints.len() {
                let selection = self.selection.clone();
                probes.spawn(async move { match selection.patrol(endpoint).await {} });
            }
        }
        Ok(())
    }

    /// 写入各线路的最新状态。状态、端点或组件变化的线路重新探测。返回外层地址是否变化。
    pub(crate) fn update(&self, states: Vec<RouteStatus>) -> bool {
        let outside: BTreeSet<_> = states.iter().flat_map(|status| &status.outside).cloned().collect();
        let moved = {
            let mut current = self.current();
            let moved = current.outside != outside;
            current.outside = outside;
            moved
        };
        self.selection.update(states);
        moved
    }

    /// 切换网络：清除学习结果与 DNS 缓存，取消在途建链，并重新评估线路。已交接的 TCP 不受影响。
    pub(crate) fn network_changed(&self, id: Option<String>) {
        let _current = self.current();
        self.learning.clear();
        // 先取消建链再作废解析：正在解析的直连报告的是切网，而不是解析失败。
        self.selection.change_network(id);
        self.dns.invalidate();
    }

    pub fn clear_learning(&self) {
        self.learning.clear();
    }

    /// 重新读取规则库。失败时保留原规则。
    pub(crate) fn reload_rules(&self) -> Result<()> {
        let policy = Arc::new(compile(self.plan(), self.rules_file.as_deref())?);
        let mut current = self.current();
        current.policy = policy;
        self.learning.clear();
        self.dns.invalidate();
        Ok(())
    }

    /// 等到默认出口有一条线路通过认证。
    pub(crate) async fn verified(&self, signal: &Abort) -> Result<()> {
        self.selection.verified(signal).await
    }

    /// 已被新的快照取代。停止探测，作废在途的查询，尚未提交目标的建链以 `ERR_SUPERSEDED` 结束。
    pub(crate) fn retire(&self) {
        let _current = self.current();
        self.selection.retire();
        self.dns.invalidate();
        self.probes.lock().expect("探测任务锁").abort_all();
    }

    /// 各线路此刻的状态。
    pub fn reports(&self) -> Vec<LineReport> {
        self.selection.reports()
    }

    /// 线路、规则版本与学习结果，字段并入计量快照。
    pub fn sample(&self) -> Map<String, Value> {
        let mut sample = self.selection.sample();
        sample.insert("databaseVersion".into(), json!(self.current().policy.version()));
        sample.insert("learned".into(), json!(self.learning.list()));
        sample
    }

    /// 预览一个目标的去向，不访问网络。
    pub fn preview(&self, purpose: Purpose, request: &policy::Request<'_>) -> Result<Preview> {
        let policy = self.current().policy.clone();
        preview(self.plan(), &policy, purpose, request, &self.selection.network())
    }

    /// 为一条流选择直连或线路并建链。
    ///
    /// `deadline` 是整条建链的期限。调用方负责到期时停止等待，选路不再启动新的拨号或提交目标。
    pub async fn tcp(
        &self,
        destination: &Destination,
        purpose: Purpose,
        signal: &Abort,
        deadline: Tick,
        watch: &dyn Watch,
    ) -> Result<Ready> {
        let Basis { signal, policy, network, revision } = self.basis(signal);
        signal.check()?;
        self.selection.retired.check()?;
        let Destination { target, app, .. } = destination;
        let decision = decide(self.plan(), &policy, purpose, &request(destination))?;
        let auto = decision.action == Action::Auto;
        let mut path = self.path(decision, destination);
        let subject = if auto { Some(Subject::new(network, app.clone(), "tcp", target)?) } else { None };
        let known = subject.as_ref().and_then(|subject| self.learning.read(subject));
        let ready = |channel, action| {
            let learned = subject.clone().map(|subject| self.learning.learned(revision, subject, action));
            Ready { channel, learned: learned.unwrap_or_default(), pending: Some(signal.clone()) }
        };
        if known.is_some() {
            path.reason = "当前网络近期建链成功".into();
        }
        if path.action == Action::Reject {
            watch.path(path);
            return Err(rejected());
        }
        if path.action == Action::Direct || auto && known != Some(Action::Proxy) {
            watch.stage(DIRECT);
            watch.path(Path { action: Action::Direct, ..path.clone() });
            // 自动模式要给可能的代理连接留出时间。
            let limit = if auto {
                self.selection.connect.min(deadline.saturating_since(Tick::now())) / 2
            } else {
                self.selection.connect
            };
            // 还没有接通的直连没有访问过目标，选路更新后可以重新判定。
            let current = Abort::any(&[signal.clone(), self.selection.retired.clone()]);
            match self.dial(&dialed(destination), limit, deadline, &current).await {
                Ok(stream) => return Ok(ready(Channel::Tcp(Tcp::new(stream)), Action::Direct)),
                Err(fault) if auto && !current.is_aborted() && Tick::now() < deadline && is_unreachable(&fault) => {
                    path.reason = format!("直连建链失败 · {}", fault.code());
                }
                Err(fault) => return Err(fault),
            }
        }
        path.action = Action::Proxy;
        watch.path(path.clone());
        let wanted = Wanted { path, signal: &signal, deadline, adopt: purpose != Purpose::Check, watch };
        let (tunnel, line) = self.selection.connect(wanted, &Stream(target)).await?;
        tunnel.hold(self.selection.lease(line));
        Ok(ready(Channel::Tunnel(tunnel), Action::Proxy))
    }

    /// 直连。目标及其解析结果都不能指回本地监听。
    async fn dial(&self, target: &Target, limit: Duration, deadline: Tick, signal: &Abort) -> Result<TcpStream> {
        let listener = self.selection.listener().filter(|listener| listener.port == target.port);
        if listener.as_ref().is_some_and(|listener| conflicts(listener, target)) {
            return Err(Fault::new(SELF, "目标指向本地入口"));
        }
        let dial = Dial { target, timeout: limit, resolver: &self.dns, avoid: listener.as_ref(), signal };
        dial.connect_until(deadline).await
    }

    fn path(&self, decision: Decision, destination: &Destination) -> Path {
        let system = self.plan().configuration().capture.mode == CaptureMode::System;
        let capture = destination.capture.unwrap_or(if system { "system" } else { "manual" });
        Path { app: destination.app.clone(), capture: Some(capture), ..path(decision) }
    }

    /// 为一个数据报会话选择去向。UDP 按 `destination` 应用规则，IP 总是经过出口。
    pub(crate) async fn datagrams(
        &self,
        request: &Request,
        destination: &Destination,
        signal: &Abort,
        watch: &dyn Watch,
    ) -> Result<Placed> {
        let deadline = Tick::now() + self.selection.connect;
        let Basis { signal: pending, policy, .. } = self.basis(signal);
        pending.check()?;
        self.selection.retired.check()?;
        let path = self.path(decide_datagrams(&policy, request, destination)?, destination);
        let opening = async {
            match path.action {
                Action::Reject => {
                    watch.path(path);
                    Err(rejected())
                }
                // UDP 没有可以判断目标是否可达的握手。自动模式按直连处理，不为试探重发报文。
                Action::Direct | Action::Auto => {
                    let path = Path { action: Action::Direct, ..path };
                    watch.stage(DIRECT);
                    watch.path(path.clone());
                    let socket = udp::connect(&dialed(destination), &self.dns, &pending, deadline).await?;
                    Ok(Placed { opened: Opened::Direct(socket), path, number: 0 })
                }
                Action::Proxy => {
                    watch.path(path.clone());
                    let wanted = Wanted { path: path.clone(), signal: &pending, deadline, adopt: true, watch };
                    let session = Session { request, lifetime: signal };
                    let ((tunnel, grant), line) = self.selection.connect(wanted, &session).await?;
                    tunnel.failure().map_or(Ok(()), Err)?;
                    tunnel.hold(self.selection.lease(line));
                    let path = self.selection.path(&self.selection.lock(), line, &path);
                    Ok(Placed { opened: Opened::Session { tunnel, grant }, path, number: self.selection.number(line) })
                }
            }
        };
        pending.run(until(deadline, opening)).await?.unwrap_or_else(|| Err(Fault::timed_out("数据报建链超时")))
    }

    /// 按现在的规则、线路和网络，这个会话是否仍可以留在原来的路径上。会话还要承载之后的新报文，不允许时
    /// 必须结束，不能假装迁移。`number` 是它所在线路的编号。
    pub(crate) fn permits(&self, request: &Request, destination: &Destination, path: &Path, number: u64) -> bool {
        let policy = self.current().policy.clone();
        let Ok(decision) = decide_datagrams(&policy, request, destination) else { return false };
        match decision.action {
            Action::Reject => false,
            Action::Direct | Action::Auto => path.action == Action::Direct,
            Action::Proxy if path.action != Action::Proxy => false,
            Action::Proxy => {
                let lines = self.selection.eligible(&self::path(decision)).unwrap_or_default();
                lines.into_iter().any(|line| {
                    let same = Some(&self.selection.lines[line].id) == path.route_id.as_ref();
                    same && self.selection.number(line) == number
                })
            }
        }
    }

    /// 应答一条 DNS 查询。规则判为直连时返回 `ERR_DNS_LOCAL`，由系统扩展交还原解析器。
    pub async fn answer_dns(&self, packet: &[u8], context: &Context<'_>, signal: &Abort) -> Result<Bytes> {
        let deadline = Tick::now() + self.selection.connect;
        let decide = |question: &Question| self.decide(question, context);
        let exchange = |query, signal, decision| self.exchange(query, signal, decision, deadline);
        self.dns.answer(packet, context, signal, decide, exchange).await
    }

    /// 查询的名称与业务目标采用同一份规则。
    fn decide(&self, question: &Question, context: &Context<'_>) -> Result<Decision> {
        let Question { host, ip } = question;
        let (policy, network, needed) = {
            let current = self.current();
            let needed = self.bootstrap.contains(host) || current.outside.contains(host);
            (current.policy.clone(), self.selection.network(), needed)
        };
        // 连接线路需要的名称若再经线路解析就会循环等待。来源明确的应用查询相同名称时仍按业务处理。
        let unattributed = matches!(context.app, None | Some("" | SYSTEM_RESOLVER));
        let component = context.component == Some(true) || unattributed && needed;
        let request = policy::Request { host: Some(host), ip: ip.as_deref(), app: context.app, component };
        let mut decision = policy.decide(&request)?;
        if decision.action == Action::Auto && self.learning.proxies(host, context.app, &network)? {
            decision.action = Action::Proxy;
        }
        Ok(decision)
    }

    /// 在出口一侧查询。原查询使用 UDP 时也改用 TCP 报文格式，只支持 TCP 的出口同样可用。
    ///
    /// 问题提交之后不重发，任何失败都不能改用本机解析。
    async fn exchange(&self, query: Bytes, signal: Abort, decision: Decision, deadline: Tick) -> Result<Bytes> {
        match decision.action {
            Action::Proxy => {}
            // 拒绝不等于允许直连：不能交还给原解析器。
            Action::Reject => return Err(rejected()),
            Action::Direct | Action::Auto => return Err(Fault::new("ERR_DNS_LOCAL", "使用原解析器")),
        }
        let tunnel = self.reach_resolver(path(decision), &signal, deadline).await?;
        let mut message = BytesMut::with_capacity(2 + query.len());
        message.put_u16(query.len() as u16);
        message.put(query);
        tunnel.writable().await?;
        signal.check()?;
        check_deadline(deadline)?;
        tunnel.push(message)?;
        let length = tunnel.read_exact(2).await?;
        let answer = match u16::from_be_bytes([length[0], length[1]]) {
            // 没有内容可等，由随后的报文检查报告。
            0 => Bytes::new(),
            length => tunnel.read_exact(length.into()).await?,
        };
        // 解析器可能一直不关闭连接，收尾不能耽误已经收齐的应答。
        tasks::spawn(tunnel.settle(self.selection.connect));
        Ok(answer)
    }

    /// 依次尝试各解析器。只有出口报告无法连接时才换下一个，此时还没有提交问题。
    async fn reach_resolver(&self, path: Path, signal: &Abort, deadline: Tick) -> Result<Tunnel> {
        let mut refused = None;
        for host in &self.upstream {
            let target = Target::new(host, DNS_PORT);
            let wanted = Wanted { path: path.clone(), signal, deadline, adopt: false, watch: &Unobserved };
            match self.selection.connect(wanted, &Stream(&target)).await {
                Ok((tunnel, line)) => {
                    tunnel.hold(self.selection.lease(line));
                    return Ok(tunnel);
                }
                Err(fault) if fault.is(TARGET) => refused = Some(fault),
                // 切网和选路更新随后会作废整个查询，以那个原因为准。
                Err(fault) if fault.is(NETWORK_CHANGED) || fault.is(SUPERSEDED) => {
                    return Err(signal.aborted().await);
                }
                Err(fault) => return Err(fault),
            }
        }
        Err(refused.expect("至少有一个解析器"))
    }

    /// 当前策略的地址路由投影。隧道内的 DNS 服务器总是经过出口。
    pub fn routes(&self, bypass: &[String]) -> Result<Projection> {
        let policy = self.current().policy.clone();
        policy.routes(bypass, &self.resolvers)
    }

    /// 接入系统时使用的 DNS 服务器。
    pub fn resolvers(&self) -> &[String] {
        &self.resolvers
    }

    /// 组件自身通信所涉及的地址与名称，不能进入隧道。
    pub fn outside(&self) -> Vec<String> {
        self.current().outside.union(&self.bootstrap).cloned().collect()
    }
}

fn rejected() -> Fault {
    Fault::new(REJECTED, "规则拒绝访问此目标").at("POLICY").with_status(status::NOT_ALLOWED)
}

/// 查询 DNS 时的建链过程不对外报告。
struct Unobserved;

impl Watch for Unobserved {
    fn stage(&self, _: &'static str) {}

    fn path(&self, _: Path) {}
}

/// 名称采用 DNS 问题的写法，才能与查询比较。
fn bootstrap(routes: &[Route]) -> BTreeSet<String> {
    let hosts = routes.iter().filter_map(Route::host);
    hosts.filter(|host| !is_ip(host)).filter_map(|host| normalize_host(host).ok()).collect()
}

fn compile(plan: &Plan, rules_file: Option<&path::Path>) -> Result<Policy> {
    plan.compile(&read_database(rules_file)?)
}

fn decide_datagrams(policy: &Policy, request: &Request, destination: &Destination) -> Result<Decision> {
    if let Request::Udp(_) = request {
        return policy.decide(&self::request(destination));
    }
    // 接管之前已经按规则投影成系统路由，到这里的包都要经过出口。
    Ok(Decision::new(Action::Proxy, "系统 IP 路由"))
}

fn request(destination: &Destination) -> policy::Request<'_> {
    let Destination { target, ip, app, .. } = destination;
    policy::Request { host: Some(&target.host), ip: ip.as_deref(), app: app.as_deref(), component: false }
}

fn path(decision: Decision) -> Path {
    let Decision { action, reason, rule_id, endpoint_id, route_id } = decision;
    Path { action, reason, rule_id, endpoint_id, route_id, component_generation: None, app: None, capture: None }
}

/// 直连实际拨号的地址。系统流已给出 IP 时不再重新解析域名。
fn dialed(destination: &Destination) -> Target {
    let Destination { target, ip, .. } = destination;
    Target::new(ip.as_ref().unwrap_or(&target.host), target.port)
}

/// 直连因网络原因没有接通。明确拒绝说明目标可达，解析失败与路径无关，都不能据此改走代理。
fn is_unreachable(fault: &Fault) -> bool {
    [TIMED_OUT, RESET, "ENETUNREACH", "ENETDOWN", "EHOSTUNREACH"].contains(&fault.code())
        && fault.stage.as_deref() != Some(stage::DNS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        LineID,
        lease::Leases,
        testing::{Recorder, identity, plan, status},
    };
    use tokio::{io::AsyncWriteExt, net::TcpListener};
    use wataru_base::sock;

    /// 目标在直连成功和业务交接之间发来复位，不能学习路径或向应用承诺连接已可用。
    #[tokio::test]
    async fn direct_handoff_rejects_a_pending_reset_but_preserves_greetings_and_fin() {
        let plan = plan(&json!([["one", "tcp"]]), json!({"policy": {"mode": "auto"}}));
        let states = vec![status("one", "tcp", json!({}))];
        // 回环字面量命中保留地址规则，不会参与自动学习。
        let resolver = Resolver::with_lookup(Duration::ZERO, |_, _| Ok(vec!["127.0.0.1:0".parse().unwrap()]));
        let options = Options { identities: [("exit".into(), identity())].into(), resolver, ..Options::default() };
        let leases = Leases::new(Arc::new(|_| {}));
        let lines = vec![leases.take(LineID { route_id: "one".into(), number: 0 })];
        let network = Network::new(plan, states, &options, lines).unwrap();
        let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = Target::new("reachable.test", site.local_addr().unwrap().port()).into();
        for reset in [true, false] {
            let deadline = Tick::now() + Duration::from_secs(5);
            let ready =
                network.tcp(&target, Purpose::Business, &Abort::new(), deadline, &Recorder::default()).await.unwrap();
            let mut peer = site.accept().await.unwrap().0;
            if reset {
                sock::reset(peer, false);
                until(deadline, ready.channel.broken()).await.expect("未收到复位");
                assert_eq!(ready.hand_over().err().expect("已复位却仍交接成功").code(), RESET);
                assert_eq!(network.sample()["learned"], json!([]));
            } else {
                peer.write_all(b"hello").await.unwrap();
                peer.shutdown().await.unwrap();
                let Channel::Tcp(tcp) = &ready.channel else { panic!("应当直连") };
                until(deadline, tcp.stream().readable()).await.unwrap().unwrap();
                let channel = ready.hand_over().unwrap();
                let mut greeting = Vec::new();
                while let Some(bytes) = until(deadline, channel.read()).await.unwrap().unwrap() {
                    greeting.extend_from_slice(&bytes);
                }
                assert_eq!(greeting, b"hello");
                assert_eq!(network.sample()["learned"][0]["action"], "direct");
            }
        }
    }

    #[test]
    fn only_an_unusable_network_moves_a_direct_target_to_the_exit() {
        let fault = |code| Fault::new(code, "x");
        for code in ["ETIMEDOUT", "ECONNRESET", "ENETUNREACH", "ENETDOWN", "EHOSTUNREACH"] {
            assert!(is_unreachable(&fault(code)), "{code}");
            assert!(!is_unreachable(&fault(code).at(stage::DNS)), "{code}");
        }
        for code in ["ECONNREFUSED", "ENOTFOUND", "EAI_AGAIN", "EADDRNOTAVAIL", "EACCES", "ERR_SELF", "ABORT_ERR", ""] {
            assert!(!is_unreachable(&fault(code)), "{code}");
        }
    }
}
