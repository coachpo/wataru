//! 一个入口进程的选路。
//!
//! 流、DNS 与系统扩展共用同一份规则、线路状态和学习结果。固定映射、链路检查和线路自身的拨号不经过
//! 分流规则。

use crate::{
    Destination, Path, Watch,
    connect::{Session, Stream, Wanted, check_deadline},
    faults::NETWORK_CHANGED,
    learning::{Learned, Learning, Subject},
    selection::Selection,
};
use bytes::{BufMut, Bytes, BytesMut};
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeSet,
    path::{self, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::{
    net::{TcpStream, UdpSocket},
    sync::watch,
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
    profile::{self, CaptureMode, Route, RouteStatus},
    resolve::Resolver,
    sock::check_connected,
};
use wataru_dns::{Context, Dns, Question};
use wataru_policy::{
    self as policy, Action, Decision, Policy, Projection, database::read_database, domains::normalize_host,
};
use wataru_tunnel::{
    Channel, Tcp, Tunnel,
    open::{Identity, stage},
    packet::{Grant, Request, udp},
    proto::{Exact, TARGET},
};

const DIRECT: &str = "DIRECT";
const DNS_PORT: u16 = 53;
/// 系统的解析进程。它替别的程序查询，不能说明是哪个应用在访问。
const SYSTEM_RESOLVER: &str = "com.apple.mDNSResponder";

/// 线路真实建链成功后的通知，参数为线路标识与拨号端口。
pub type Notify = Box<dyn Fn(&str, u16) + Send + Sync>;

pub struct Options {
    pub common: Common,
    /// 手动模式直接给出的出口身份。省略时各出口从自己的文件加载。
    pub identity: Option<Identity>,
    /// 在线更新的规则库。不存在时使用随包快照。
    pub rules_file: Option<PathBuf>,
    pub notify: Option<Notify>,
}

/// 一个入口进程的选路状态，流、DNS 与系统扩展共用同一份决策。
pub struct Network {
    profile: profile::Network,
    rules_file: Option<PathBuf>,
    selection: Arc<Selection>,
    learning: Learning,
    dns: Dns<Decision>,
    /// 切网和重载规则全程持有这把锁。开始建链时在锁内取得全部依据，不会用到一半新、一半旧的状态。
    current: Mutex<Current>,
    changes: watch::Sender<u64>,
    /// 出口一侧的解析器，用于判为代理的查询。
    upstream: Vec<String>,
    resolvers: Vec<String>,
    /// 连接线路本身需要解析的名称。
    bootstrap: BTreeSet<String>,
    /// 线路探测，随本对象一起结束。
    probes: Mutex<JoinSet<()>>,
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

/// 为什么建链。决定是否应用分流规则。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    Business,
    /// 固定 TCP 映射：总是经过出口。
    Fixed,
    /// 出口链路检查：总是经过所选线路，不更换业务正在使用的线路。
    Check,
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
pub enum Datagrams {
    /// 由本机直接收发，仅限 UDP。
    Direct(UdpSocket),
    /// 经出口转发。切网后不再允许使用这条线路时，会话以 `ERR_NETWORK_CHANGED` 取消。
    Session { tunnel: Tunnel, grant: Grant },
}

impl Network {
    pub fn new(profile: profile::Network, states: Vec<RouteStatus>, options: Options) -> Result<Arc<Self>> {
        // 系统解析保留 hosts、搜索域和本地名称，但不给出有效期，因此逐次解析。
        Self::with_resolver(profile, states, options, Resolver::new(Duration::ZERO))
    }

    /// 使用给定的系统解析。它只用于直连目标，线路自身的拨号不受影响。
    pub fn with_resolver(
        profile: profile::Network,
        states: Vec<RouteStatus>,
        options: Options,
        resolver: Resolver,
    ) -> Result<Arc<Self>> {
        let Options { common, identity, rules_file, notify } = options;
        let selection = Arc::new(Selection::new(&profile, &common, identity, notify)?);
        let policy = compile(&profile, rules_file.as_deref())?;
        let resolvers = match profile.capture.mode {
            CaptureMode::Tun => profile.tunnel_resolvers(),
            _ => profile.resolvers(),
        };
        let network = Self {
            upstream: profile.resolvers(),
            resolvers,
            bootstrap: bootstrap(&profile.routes),
            profile,
            rules_file,
            selection,
            learning: Learning::default(),
            dns: Dns::with_resolver(common.connect, resolver),
            current: Mutex::new(Current { policy: Arc::new(policy), outside: BTreeSet::new() }),
            changes: watch::Sender::new(0),
            probes: Mutex::default(),
        };
        let network = Arc::new(network);
        network.update(states);
        Ok(network)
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

    /// 入口已开始监听。端点指回监听时返回 `ERR_SELF`，否则启动健康检查。
    pub fn bind(self: &Arc<Self>, listener: Target) -> Result<()> {
        self.selection.bind(listener)?;
        if self.profile.needs_routes() {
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

    /// 写入各线路的最新状态。状态、端点或组件变化的线路重新探测。
    pub fn update(self: &Arc<Self>, states: Vec<RouteStatus>) {
        let outside: BTreeSet<_> = states.iter().flat_map(|status| &status.outside).cloned().collect();
        let moved = {
            let mut current = self.current();
            let moved = current.outside != outside;
            current.outside = outside;
            moved
        };
        self.selection.update(states);
        if moved {
            self.changed();
        }
    }

    /// 切换网络：清除学习结果与 DNS 缓存，取消在途建链，并重新评估线路。已交接的 TCP 不受影响。
    pub fn network_changed(self: &Arc<Self>, id: Option<String>) {
        {
            let _current = self.current();
            self.learning.clear();
            // 先取消建链再作废解析：正在解析的直连报告的是切网，而不是解析失败。
            self.selection.change_network(id);
            self.dns.invalidate();
        }
        self.changed();
    }

    pub fn clear_learning(&self) {
        self.learning.clear();
    }

    /// 重新读取规则库。失败时保留原规则。
    pub fn reload_rules(&self) -> Result<()> {
        let policy = Arc::new(compile(&self.profile, self.rules_file.as_deref())?);
        {
            let mut current = self.current();
            current.policy = policy;
            self.learning.clear();
            self.dns.invalidate();
        }
        self.changed();
        Ok(())
    }

    /// 线路、规则版本与学习结果，字段并入计量快照。
    pub fn sample(&self) -> Map<String, Value> {
        let mut sample = self.selection.sample();
        sample.insert("databaseVersion".into(), json!(self.current().policy.version()));
        sample.insert("learned".into(), json!(self.learning.list()));
        sample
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
        let Destination { target, app, .. } = destination;
        let decision = match purpose {
            Purpose::Business => policy.decide(&request(destination))?,
            Purpose::Fixed => Decision::new(Action::Proxy, "固定 TCP · 出口目标"),
            Purpose::Check => {
                let route_id = Some(self.profile.selected_route_id.clone());
                Decision { route_id, ..Decision::new(Action::Proxy, "出口链路检查") }
            }
        };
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
        if path.action == Action::Direct || auto && known != Some(Action::Proxy) {
            watch.stage(DIRECT);
            watch.path(Path { action: Action::Direct, ..path.clone() });
            // 自动模式要给可能的代理连接留出时间。
            let limit = if auto {
                self.selection.connect.min(deadline.saturating_since(Tick::now())) / 2
            } else {
                self.selection.connect
            };
            match self.dial(&dialed(destination), limit, deadline, &signal).await {
                Ok(stream) => return Ok(ready(Channel::Tcp(Tcp::new(stream)), Action::Direct)),
                Err(fault) if auto && !signal.is_aborted() && Tick::now() < deadline && is_unreachable(&fault) => {
                    path.reason = format!("直连建链失败 · {}", fault.code());
                }
                Err(fault) => return Err(fault),
            }
        }
        path.action = Action::Proxy;
        watch.path(path.clone());
        let wanted = Wanted { path, signal: &signal, deadline, adopt: purpose != Purpose::Check, watch };
        let (tunnel, _) = self.selection.connect(wanted, &Stream(target)).await?;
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
        let system = self.profile.capture.mode == CaptureMode::System;
        let capture = destination.capture.unwrap_or(if system { "system" } else { "manual" });
        Path { app: destination.app.clone(), capture: Some(capture), ..path(decision) }
    }

    /// 为一个数据报会话选择去向。UDP 按 `destination` 应用规则，IP 总是经过出口。
    pub async fn datagrams(
        self: &Arc<Self>,
        request: &Request,
        destination: &Destination,
        signal: &Abort,
        watch: &dyn Watch,
    ) -> Result<Datagrams> {
        let deadline = Tick::now() + self.selection.connect;
        let Basis { signal: pending, policy, .. } = self.basis(signal);
        pending.check()?;
        let decision = if let Request::Udp(_) = request {
            policy.decide(&self::request(destination))?
        } else {
            // 接管之前已经按规则投影成系统路由，到这里的包都要经过出口。
            Decision::new(Action::Proxy, "系统 IP 路由")
        };
        let path = self.path(decision, destination);
        let opening = async {
            if path.action != Action::Proxy {
                // UDP 没有可以判断目标是否可达的握手。自动模式按直连处理，不为试探重发报文。
                watch.stage(DIRECT);
                watch.path(Path { action: Action::Direct, ..path });
                let socket = udp::connect(&dialed(destination), &self.dns, &pending, deadline).await?;
                return Ok(Datagrams::Direct(socket));
            }
            watch.path(path.clone());
            let wanted = Wanted { path, signal: &pending, deadline, adopt: true, watch };
            let session = Session { request, lifetime: signal };
            let ((tunnel, grant), _) = self.selection.connect(wanted, &session).await?;
            tunnel.failure().map_or(Ok(()), Err)?;
            Ok(Datagrams::Session { tunnel, grant })
        };
        pending.run(until(deadline, opening)).await?.unwrap_or_else(|| Err(Fault::timed_out("数据报建链超时")))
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
        if decision.action != Action::Proxy {
            return Err(Fault::new("ERR_DNS_LOCAL", "使用原解析器"));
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
        tokio::spawn(tunnel.settle(self.selection.connect));
        Ok(answer)
    }

    /// 依次尝试各解析器。只有出口报告无法连接时才换下一个，此时还没有提交问题。
    async fn reach_resolver(&self, path: Path, signal: &Abort, deadline: Tick) -> Result<Tunnel> {
        let mut refused = None;
        for host in &self.upstream {
            let target = Target::new(host, DNS_PORT);
            let wanted = Wanted { path: path.clone(), signal, deadline, adopt: false, watch: &Unobserved };
            match self.selection.connect(wanted, &Stream(&target)).await {
                Ok((tunnel, _)) => return Ok(tunnel),
                Err(fault) if fault.is(TARGET) => refused = Some(fault),
                // 切网随后会作废整个查询，以那个原因为准。
                Err(fault) if fault.is(NETWORK_CHANGED) => return Err(signal.aborted().await),
                Err(fault) => return Err(fault),
            }
        }
        Err(refused.expect("至少有一个解析器"))
    }

    fn changed(&self) {
        self.changes.send_modify(|version| *version += 1);
    }

    /// 路由投影可能变化时递增。
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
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

    pub fn profile(&self) -> &profile::Network {
        &self.profile
    }
}

/// 查询 DNS 时的建链过程不对外报告。
struct Unobserved;

impl Watch for Unobserved {
    fn stage(&self, _: &'static str) {}

    fn path(&self, _: Path) {}
}

/// 名称采用 DNS 问题的写法，才能与查询比较。
fn bootstrap(routes: &[Route]) -> BTreeSet<String> {
    let hosts = routes.iter().filter_map(|route| match &route.cloudflare {
        Some(cloudflare) => Some(&cloudflare.hostname),
        None => route.dial_host.as_ref(),
    });
    hosts.filter(|host| !is_ip(host)).filter_map(|host| normalize_host(host).ok()).collect()
}

fn compile(profile: &profile::Network, rules_file: Option<&path::Path>) -> Result<Policy> {
    Policy::new(&profile.policy.clone().into(), &read_database(rules_file)?)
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
    use crate::testing::{Recorder, common, identity, profile, status};
    use tokio::{io::AsyncWriteExt, net::TcpListener};
    use wataru_base::sock;

    /// 目标在直连成功和业务交接之间发来复位，不能学习路径或向应用承诺连接已可用。
    #[tokio::test]
    async fn direct_handoff_rejects_a_pending_reset_but_preserves_greetings_and_fin() {
        let config = profile(&json!([["one", "tcp"]]), json!({"policy": {"mode": "auto"}}));
        let states = vec![status("one", "tcp", json!({}))];
        let options = Options { common: common(), identity: Some(identity()), rules_file: None, notify: None };
        // 回环字面量命中保留地址规则，不会参与自动学习。
        let resolver = Resolver::with_lookup(Duration::ZERO, |_, _| Ok(vec!["127.0.0.1:0".parse().unwrap()]));
        let network = Network::with_resolver(config, states, options, resolver).unwrap();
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
