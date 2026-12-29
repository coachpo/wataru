//! 可控的进程内出口、受控的名称解析和真实回环连接。只用公开夹具。

use bytes::{Bytes, BytesMut};
use serde_json::{Value, json};
use socket2::{Domain, Socket, Type};
use std::{
    collections::HashMap,
    fs,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, Interest},
    net::{TcpListener, TcpSocket, TcpStream},
    sync::watch,
};
use wataru_base::{
    Abort, Fault, Result, Target,
    clock::Tick,
    config::{HANDSHAKE, Token},
    resolve::{Addresses, Resolver},
    service::{Slots, listen, serve},
    sock,
};
use wataru_config::{Configuration, Plan, RouteStatus};
use wataru_routing::{Destination, LineID, Notify, Options, Path, Purpose, Ready, Router, Watch};
use wataru_tls::{ClientTls, Protocol, ServerTls, Trust};
use wataru_tunnel::{
    Channel, Tunnel,
    handshake::admit,
    open::Identity,
    packet::{Capabilities, Grant, Request},
    proto::{Exact, read_target, status},
};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../test/fixtures");
/// 公开的测试凭据。
const TOKEN: [u8; 32] = [9; 32];
pub const LOCAL: &str = "127.0.0.1";

/// 上限只在失败时才会等满。机器繁忙时一次握手也可能要几秒，不能据此判断先后。
pub async fn soon<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), work).await.expect("等待超时")
}

/// 占住一个本机端口但不监听，连接它会被拒绝。空着的端口随时可能被同时运行的其他测试用上。
///
/// 端口由一条已经建立的连接占用。只绑定、不连接的套接字在 macOS 上不会拒绝连接，请求没有任何应答。
fn reserve(port: u16) -> [Socket; 2] {
    let listener = std::net::TcpListener::bind((LOCAL, 0)).unwrap();
    let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
    socket.set_reuse_address(true).unwrap();
    socket.set_linger(Some(Duration::ZERO)).unwrap();
    socket.bind(&SocketAddr::from(([127, 0, 0, 1], port)).into()).unwrap();
    socket.connect(&listener.local_addr().unwrap().into()).unwrap();
    [socket, listener.accept().unwrap().0.into()]
}

/// 拒绝连接的本机端口。
pub struct Closed {
    pub port: u16,
    _held: [Socket; 2],
}

impl Closed {
    pub fn new() -> Self {
        let held = reserve(0);
        Self { port: held[0].local_addr().unwrap().as_socket().unwrap().port(), _held: held }
    }
}

/// 出口处理到哪一步时停住。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// 接受 TCP 后不参与 TLS。
    Accept,
    /// 不应答凭据。
    Auth,
    /// 收到请求后不应答。
    Request,
}

/// 出口收到的请求，以及业务流完整结束时的内容。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Seen {
    Open(String),
    Body(Vec<u8>),
    Probe,
    Udp(String),
    Ip(u16),
}

/// 出口此刻的行为，随时可以改变。
#[derive(Clone)]
pub struct Behaviour {
    pub hold: Option<Step>,
    /// 只对探测停住。
    pub hold_probes: bool,
    /// 用指定的 RESULT 代替正常的能力探测应答。
    pub probe_result: Option<[u8; 4]>,
    pub capabilities: Capabilities,
    /// 拒绝连接的目标主机及其 RESULT。
    pub refused: HashMap<String, u8>,
    pub resolver: Upstream,
}

/// 53 端口上的解析器收到问题之后的行为。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Upstream {
    Answers,
    /// 应答之后保持连接。
    Lingers,
    /// 不应答。
    Silent,
    /// 收到问题就断开。
    Drops,
    /// 应答长度为零。
    Empty,
}

struct Shared {
    label: &'static str,
    tls: ServerTls,
    token: Token,
    behaviour: watch::Sender<Behaviour>,
    seen: watch::Sender<Vec<Seen>>,
    interrupted: AtomicUsize,
    slots: Slots,
}

/// 完成真实 TLS 与认证的出口。它不拨号，自己充当目标站点：读完请求后以自己的名称应答。
pub struct Exit {
    pub port: u16,
    shared: Arc<Shared>,
    task: tokio::task::JoinHandle<()>,
    /// 停止监听之后仍占住端口。
    stopped: Mutex<Option<[Socket; 2]>>,
}

impl Exit {
    pub async fn start(label: &'static str) -> Self {
        Self::with(label, "tls-server.pem", TOKEN, 0).await
    }

    /// `limit` 为 0 时不限制连接数。
    pub async fn with(label: &'static str, certificate: &str, token: [u8; 32], limit: usize) -> Self {
        let read = |name: &str| fs::read(format!("{FIXTURES}/{name}")).unwrap();
        let listening = listen(LOCAL, 0).await.unwrap();
        let shared = Arc::new(Shared {
            label,
            tls: ServerTls::new(&read(certificate), &read("tls-server-key.pem")).unwrap(),
            token: Token::new(token),
            behaviour: watch::Sender::new(Behaviour {
                hold: None,
                hold_probes: false,
                probe_result: None,
                capabilities: Capabilities { udp: true, ip: true },
                refused: HashMap::new(),
                resolver: Upstream::Answers,
            }),
            seen: watch::Sender::new(Vec::new()),
            interrupted: AtomicUsize::new(0),
            slots: Slots::new(limit),
        });
        let port = listening.address.port();
        let own = shared.clone();
        let task = tokio::spawn(async move {
            let accept = |stream, _: SocketAddr, slot| {
                let shared = own.clone();
                tokio::spawn(async move {
                    if shared.serve(stream).await.is_err() {
                        shared.interrupted.fetch_add(1, Relaxed);
                    }
                    drop(slot);
                });
            };
            match serve(&listening, &own.slots, |_| {}, accept).await {}
        });
        Self { port, shared, task, stopped: Mutex::default() }
    }

    pub fn set(&self, change: impl FnOnce(&mut Behaviour)) {
        self.shared.behaviour.send_modify(change);
    }

    pub fn hold(&self, step: impl Into<Option<Step>>) {
        self.set(|behaviour| behaviour.hold = step.into());
    }

    /// 除探测以外收到的请求与内容。
    pub fn business(&self) -> Vec<Seen> {
        self.shared.seen.borrow().iter().filter(|seen| **seen != Seen::Probe).cloned().collect()
    }

    /// 收到过的 TCP 目标。
    pub fn opened(&self) -> Vec<String> {
        let targets =
            self.business().into_iter().filter_map(|seen| if let Seen::Open(host) = seen { Some(host) } else { None });
        targets.collect()
    }

    pub fn probes(&self) -> usize {
        self.shared.seen.borrow().iter().filter(|seen| **seen == Seen::Probe).count()
    }

    pub async fn probed(&self, count: usize) {
        soon(
            self.shared
                .seen
                .subscribe()
                .wait_for(|seen| seen.iter().filter(|seen| **seen == Seen::Probe).count() >= count),
        )
        .await
        .unwrap();
    }

    pub async fn received(&self, expected: Seen) {
        soon(self.shared.seen.subscribe().wait_for(|seen| seen.contains(&expected))).await.unwrap();
    }

    /// 清空已经收到的记录。
    pub fn forget(&self) {
        self.shared.seen.send_replace(Vec::new());
    }

    /// 没有正常结束的连接数，在连接释放之后计入。
    pub fn interrupted(&self) -> usize {
        self.shared.interrupted.load(Relaxed)
    }

    /// 此刻占用的连接数。
    pub fn sessions(&self) -> usize {
        self.shared.slots.used()
    }

    /// 等到连接数满足条件。
    pub async fn occupied(&self, condition: impl Fn(usize) -> bool) {
        eventually(|| condition(self.sessions())).await;
    }

    pub async fn drained(&self) {
        self.occupied(|sessions| sessions == 0).await;
    }

    /// 关闭监听，返回后新连接会被拒绝。
    pub async fn stop(&self) {
        self.task.abort();
        eventually(|| self.task.is_finished()).await;
        *self.stopped.lock().unwrap() = Some(reserve(self.port));
    }
}

impl Drop for Exit {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Shared {
    /// 停在指定的步骤，直到测试放行。
    async fn pass(&self, holds: impl Fn(&Behaviour) -> bool) {
        self.behaviour.subscribe().wait_for(|behaviour| !holds(behaviour)).await.unwrap();
    }

    fn log(&self, seen: Seen) {
        self.seen.send_modify(|log| log.push(seen));
    }

    async fn serve(&self, stream: TcpStream) -> Result<()> {
        let pausing = self.pass(|behaviour| behaviour.hold == Some(Step::Accept));
        tokio::select! {
            () = pausing => {}
            () = gone(&stream) => return Ok(()),
        }
        let (tls, protocol) = self.tls.accept(stream).await?;
        // 停住时不读取凭据，对端离开后名额随 `admit` 的失败释放。
        self.pass(|behaviour| behaviour.hold == Some(Step::Auth)).await;
        let tunnel = admit(tls, &self.token, Duration::from_secs(20), HANDSHAKE).await?;
        if protocol == Protocol::Packet {
            let request = Request::read(&tunnel).await?;
            let held = |behaviour: &Behaviour| {
                behaviour.hold == Some(Step::Request) || behaviour.hold_probes && request == Request::Probe
            };
            self.log(match &request {
                Request::Probe => Seen::Probe,
                Request::Udp(target) => Seen::Udp(target.to_string()),
                Request::Ip { mtu } => Seen::Ip(*mtu),
            });
            tokio::select! {
                () = self.pass(held) => {}
                _ = tunnel.failed() => return tunnel.closed().await,
            }
            return self.datagrams(tunnel, &request).await;
        }
        let target = read_target(&tunnel).await?;
        self.log(Seen::Open(target.to_string()));
        tokio::select! {
            () = self.pass(|behaviour| behaviour.hold == Some(Step::Request)) => {}
            _ = tunnel.failed() => return tunnel.closed().await,
        }
        let refused = self.behaviour.borrow().refused.get(&target.host).copied();
        tunnel.push(Bytes::copy_from_slice(&[refused.unwrap_or(status::OK)]))?;
        if refused.is_some() {
            tunnel.settle(Duration::from_secs(1)).await;
            return Ok(());
        }
        tunnel.monitor();
        if target.port == 53 { self.resolve(tunnel).await } else { self.site(tunnel).await }
    }

    async fn site(&self, tunnel: Tunnel) -> Result<()> {
        let mut body = Vec::new();
        while let Some(chunk) = tunnel.read().await? {
            body.extend_from_slice(&chunk);
        }
        self.log(Seen::Body(body));
        tunnel.write(self.label).await?;
        tunnel.finish();
        tunnel.closed().await
    }

    async fn resolve(&self, tunnel: Tunnel) -> Result<()> {
        let length = tunnel.read_exact(2).await?;
        let question = tunnel.read_exact(u16::from_be_bytes([length[0], length[1]]).into()).await?;
        self.log(Seen::Body(question.to_vec()));
        let behaviour = self.behaviour.borrow().resolver;
        let answer = match behaviour {
            Upstream::Drops => return Ok(()),
            Upstream::Silent => return tunnel.closed().await,
            Upstream::Empty => Vec::new(),
            Upstream::Answers | Upstream::Lingers => crate::messages::answer(&question, 2),
        };
        let mut framed = (answer.len() as u16).to_be_bytes().to_vec();
        framed.extend(answer);
        // 长度字段也可能被拆开。
        tunnel.write(Bytes::copy_from_slice(&framed[..1])).await?;
        tokio::task::yield_now().await;
        tunnel.write(Bytes::copy_from_slice(&framed[1..])).await?;
        if behaviour != Upstream::Lingers {
            tunnel.finish();
        }
        tunnel.closed().await
    }

    async fn datagrams(&self, tunnel: Tunnel, request: &Request) -> Result<()> {
        let capabilities = self.behaviour.borrow().capabilities;
        let mtu = if let Request::Ip { mtu } = request { *mtu } else { 1280 };
        let grant = Grant { capabilities, mtu };
        let supported = match request {
            Request::Probe => true,
            Request::Udp(_) => capabilities.udp,
            Request::Ip { .. } => capabilities.ip,
        };
        if !supported {
            tunnel.push(Bytes::copy_from_slice(&grant.encode(status::COMMAND_NOT_SUPPORTED)))?;
            tunnel.settle(Duration::from_secs(1)).await;
            return Ok(());
        }
        let result = match request {
            Request::Probe => self.behaviour.borrow().probe_result,
            _ => None,
        };
        tunnel.push(Bytes::copy_from_slice(&result.unwrap_or_else(|| grant.encode(status::OK))))?;
        if *request == Request::Probe {
            tunnel.settle(Duration::from_secs(5)).await;
            return Ok(());
        }
        tunnel.monitor();
        // 原样送回报文流，直到任一方结束。
        while let Some(chunk) = tunnel.read().await? {
            tunnel.write(chunk).await?;
        }
        tunnel.finish();
        tunnel.closed().await
    }
}

/// 对端关闭连接后完成，不取走已经到达的数据。
async fn gone(stream: &TcpStream) {
    while !stream.ready(Interest::READABLE).await.unwrap().is_read_closed() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

pub async fn eventually(mut condition: impl FnMut() -> bool) {
    soon(async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
}

/// 线路组件的本地转发端口，可以随时中断全部连接。
pub struct Relay {
    pub port: u16,
    cut: watch::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Relay {
    pub async fn start(exit: &Exit) -> Self {
        let listener = TcpListener::bind((LOCAL, 0)).await.unwrap();
        let (port, upstream) = (listener.local_addr().unwrap().port(), exit.port);
        let cut = watch::Sender::new(());
        let cuts = cut.clone();
        let task = tokio::spawn(async move {
            loop {
                let (mut near, _) = listener.accept().await.unwrap();
                let mut cut = cuts.subscribe();
                tokio::spawn(async move {
                    let mut far = TcpStream::connect((LOCAL, upstream)).await.unwrap();
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut near, &mut far) => {}
                        _ = cut.changed() => [near, far].map(|stream| sock::reset(stream, false)).into_iter().collect(),
                    }
                });
            }
        });
        Self { port, cut, task }
    }

    pub fn cut(&self) {
        self.cut.send_replace(());
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// 不再应答新连接的本机端口：监听队列已满，后续的握手报文被丢弃，与丢包的网络效果相同。
pub struct Blackhole {
    pub port: u16,
    _listener: TcpListener,
    _queued: Vec<TcpStream>,
}

impl Blackhole {
    pub async fn start() -> Self {
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind((LOCAL.parse::<std::net::Ipv4Addr>().unwrap(), 0).into()).unwrap();
        let listener = socket.listen(1).unwrap();
        let address = listener.local_addr().unwrap();
        let mut queued = Vec::new();
        while let Ok(stream) = tokio::time::timeout(Duration::from_millis(300), TcpStream::connect(address)).await {
            queued.push(stream.unwrap());
            assert!(queued.len() < 64, "监听队列没有上限");
        }
        Self { port: address.port(), _listener: listener, _queued: queued }
    }
}

/// 直连可达的站点，读完请求后应答 `direct`。
pub struct Site {
    pub port: u16,
    bodies: Arc<Mutex<Vec<Vec<u8>>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Site {
    pub async fn start() -> Self {
        let listener = TcpListener::bind((LOCAL, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let log = bodies.clone();
        let task = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut body = Vec::new();
                let _ = stream.read_to_end(&mut body).await;
                log.lock().unwrap().push(body);
                let _ = stream.write_all(b"direct").await;
            }
        });
        Self { port, bodies, task }
    }

    pub fn bodies(&self) -> Vec<Vec<u8>> {
        self.bodies.lock().unwrap().clone()
    }
}

impl Drop for Site {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// 本机的名称解析，记录被查询的名称，由测试决定何时返回。
///
/// `*.unreachable.test` 解析到没有路由的地址，`missing.test` 不存在，其余都是回环。
#[derive(Clone, Default)]
pub struct Names(Arc<Gate>);

#[derive(Default)]
struct Gate {
    held: Mutex<bool>,
    released: Condvar,
    asked: Mutex<Vec<String>>,
}

impl Names {
    fn lookup(&self, host: &str) -> Result<Addresses> {
        self.0.asked.lock().unwrap().push(host.to_owned());
        drop(self.0.released.wait_while(self.0.held.lock().unwrap(), |held| *held).unwrap());
        let address = match host.to_lowercase().as_str() {
            "missing.test" => return Err(Fault::new("ENOTFOUND", "getaddrinfo ENOTFOUND missing.test")),
            // 文档专用网段，没有路由或没有应答。
            host if host.ends_with("unreachable.test") => "[2001:db8::1]:0",
            _ => "127.0.0.1:0",
        };
        Ok(vec![address.parse().unwrap()])
    }

    fn resolver(&self) -> Resolver {
        let names = self.clone();
        Resolver::with_lookup(Duration::ZERO, move |host, _| names.lookup(host))
    }

    pub fn hold(&self) {
        *self.0.held.lock().unwrap() = true;
    }

    pub fn release(&self) {
        *self.0.held.lock().unwrap() = false;
        self.0.released.notify_all();
    }

    pub fn asked(&self) -> Vec<String> {
        self.0.asked.lock().unwrap().clone()
    }

    pub async fn wait_asked(&self, host: &str) {
        eventually(|| self.asked().iter().any(|asked| asked == host)).await;
    }
}

/// 规则库在状态目录中的副本，随测试结束删除。
pub struct Rules(PathBuf);

impl Rules {
    pub fn new(name: &str) -> Self {
        let directory = std::env::temp_dir().join(format!("routing-{name}-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        Self(directory.join("rules.json"))
    }

    pub fn path(&self) -> &str {
        self.0.to_str().unwrap()
    }

    /// 只有 `foreign` 属于境外分组。
    pub fn write(&self, version: &str, foreign: &str) {
        let database = json!({
            "version": version, "geosite": {"cn": ["domestic.test"], "foreign": [foreign]},
            "geoip": {"cn": ["203.0.113.0/24"], "foreign": ["192.0.2.0/24"]},
        });
        fs::write(&self.0, database.to_string()).unwrap();
    }
}

impl Drop for Rules {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.0.parent().unwrap());
    }
}

/// 一条指向测试出口的线路。
#[derive(Clone)]
pub struct Line {
    pub id: &'static str,
    kind: &'static str,
    endpoint: &'static str,
    host: &'static str,
    port: u16,
}

pub fn line(id: &'static str, kind: &'static str, port: u16) -> Line {
    Line { id, kind, endpoint: "exit", host: LOCAL, port }
}

impl Line {
    pub fn at(self, endpoint: &'static str) -> Self {
        Self { endpoint, ..self }
    }

    /// 写进配置的线路。组件的本地端点不属于配置，由状态给出。
    fn route(&self) -> Value {
        let transport = match self.kind {
            "uu" => json!({"uu": {"deviceID": "device", "exitHost": LOCAL, "exitPort": 57723}}),
            "cloudflare" => json!({"cloudflare": {"hostname": "exit.example.com"}}),
            _ => json!({"dialHost": self.host, "dialPort": self.port}),
        };
        let mut route = json!({"id": self.id, "endpointID": self.endpoint, "kind": self.kind});
        route.as_object_mut().unwrap().extend(transport.as_object().unwrap().clone());
        route
    }

    pub fn host(self, host: &'static str) -> Self {
        Self { host, ..self }
    }

    /// 已就绪的状态，`change` 覆盖其中的字段。
    pub fn status(&self, change: Value) -> RouteStatus {
        let mut status = json!({
            "id": self.id, "endpointID": self.endpoint, "kind": self.kind, "componentGeneration": 1,
            "state": "ready", "dialHost": self.host, "dialPort": self.port,
        });
        let fields = status.as_object_mut().unwrap();
        if self.kind == "uu" {
            let session = json!({
                "session": "connected", "identity": "authorized", "generation": 1, "route": "p2p", "connections": 0,
            });
            fields.extend(session.as_object().unwrap().clone());
        }
        fields.extend(change.as_object().unwrap().clone());
        serde_json::from_value(status).unwrap()
    }
}

pub fn identity() -> Identity {
    let ca = fs::read(format!("{FIXTURES}/tls-ca.pem")).unwrap();
    Identity { name: "localhost".into(), tls: ClientTls::new(&Trust::from_pem(&ca)), token: Token::new(TOKEN) }
}

/// 首条线路是所选线路。`options` 并入配置，另有：`routePolicy`（所选出口的线路策略）、`direct`（默认出口是
/// 本机）、`connectMs`（建链期限）、`fixed`（固定 TCP 映射）。
pub fn plan(lines: &[Line], mut options: Value) -> Plan {
    let fields = options.as_object_mut().unwrap();
    let mut take = |name: &str, default: Value| fields.shift_remove(name).unwrap_or(default);
    let selection = json!({
        "direct": take("direct", json!(false)), "routeID": lines.first().map(|line| line.id),
        "policy": take("routePolicy", json!("automatic")),
    });
    let fixed = take("fixed", json!(false)) == true;
    let inbound = json!({
        "listenPort": 0, "connectTimeoutMs": take("connectMs", json!(20_000)), "stallTimeoutMs": 20_000,
        "fixedTarget": fixed.then_some("fixed.test:1"),
    });
    let mut owners: Vec<_> = lines.iter().map(|line| line.endpoint).collect();
    owners.sort_unstable();
    owners.dedup();
    let mut configuration = json!({
        "version": 2, "inbound": inbound, "selection": selection, "policy": {"mode": "proxy"},
        "endpoints": owners.iter().map(|id| json!({"id": id})).collect::<Vec<_>>(),
        "routes": lines.iter().map(Line::route).collect::<Vec<_>>(),
    });
    configuration.as_object_mut().unwrap().extend(fields.clone().into_iter().filter(|(_, value)| !value.is_null()));
    Plan::new(Configuration::parse(configuration).unwrap()).unwrap()
}

/// 记录不再使用的线路。
pub type Released = Arc<Mutex<Vec<LineID>>>;

/// 选路环境，全部出口使用同一份测试身份。
pub struct Setup {
    pub options: Options,
    pub released: Released,
}

impl Setup {
    pub fn new(names: &Names) -> Self {
        let identities = ["exit", "other", "other-exit"].map(|id| (id.to_owned(), identity())).into();
        let network_id = Some("wifi/one".to_owned());
        let options = Options { identities, resolver: names.resolver(), network_id, ..Options::default() };
        Self { options, released: Released::default() }
    }

    pub fn start(&self, plan: Plan, states: Vec<RouteStatus>) -> Arc<Router> {
        let released = self.released.clone();
        let notify = Arc::new(move |line: &LineID| released.lock().unwrap().push(line.clone()));
        Router::new(plan, states, self.options.clone(), notify).unwrap()
    }
}

pub fn states(lines: &[Line]) -> Vec<RouteStatus> {
    lines.iter().map(|line| line.status(json!({}))).collect()
}

/// `options` 见 [`plan`]，另可用 `rulesFile` 和 `networkID`。
pub fn network_with(lines: &[Line], names: &Names, mut options: Value, notify: Option<Notify>) -> Arc<Router> {
    let mut setup = Setup::new(names);
    let fields = options.as_object_mut().unwrap();
    if let Some(network) = fields.shift_remove("networkID") {
        setup.options.network_id = network.as_str().map(str::to_owned);
    }
    setup.options.rules_file = fields.shift_remove("rulesFile").map(|path| path.as_str().unwrap().into());
    setup.options.notify = notify;
    setup.start(plan(lines, options), states(lines))
}

pub fn network(lines: &[Line], names: &Names, options: Value) -> Arc<Router> {
    network_with(lines, names, options, None)
}

/// 开始探测线路。监听地址与任何线路都不冲突。
pub fn bind(network: &Arc<Router>) {
    network.bind(Target::new(LOCAL, 1)).unwrap();
}

pub fn target(host: &str, port: u16) -> Destination {
    Target::new(host, port).into()
}

pub fn from_app(app: &str, host: &str, port: u16) -> Destination {
    Destination { app: Some(app.to_owned()), capture: Some("transparent"), ..target(host, port) }
}

pub async fn open(network: &Router, destination: &Destination, purpose: Purpose, watch: &Recorder) -> Result<Ready> {
    let deadline = Tick::now() + Duration::from_secs(20);
    soon(network.tcp(destination, purpose, &Abort::new(), deadline, watch)).await
}

/// 提交一次完整的请求，返回应答者的名称和报告过的过程。
pub async fn post(network: &Router, destination: &Destination, body: &'static str) -> (Result<String>, Recorder) {
    let watch = Recorder::default();
    let reply = match open(network, destination, Purpose::Business, &watch).await.and_then(Ready::hand_over) {
        Ok(channel) => soon(exchange(&channel, body)).await,
        Err(fault) => Err(fault),
    };
    (reply, watch)
}

pub async fn exchange(channel: &Channel, body: &'static str) -> Result<String> {
    channel.write(Bytes::from_static(body.as_bytes())).await?;
    channel.finish()?;
    let mut reply = BytesMut::new();
    while let Some(chunk) = channel.read().await? {
        reply.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8(reply.to_vec()).unwrap())
}

/// 记录报告过的阶段和去向。
#[derive(Clone, Default)]
pub struct Recorder(Arc<Mutex<(Vec<&'static str>, Vec<Path>)>>);

impl Recorder {
    pub fn stages(&self) -> Vec<&'static str> {
        self.0.lock().unwrap().0.clone()
    }

    pub fn paths(&self) -> Vec<Path> {
        self.0.lock().unwrap().1.clone()
    }

    /// 最后一次报告的去向。
    pub fn path(&self) -> Value {
        json!(self.paths().last().expect("没有报告去向"))
    }
}

impl Watch for Recorder {
    fn stage(&self, stage: &'static str) {
        self.0.lock().unwrap().0.push(stage);
    }

    fn path(&self, path: Path) {
        self.0.lock().unwrap().1.push(path);
    }
}

/// 一条线路当前的采样。
pub fn sample(network: &Router, id: &str) -> Value {
    let sample = Value::Object(network.sample());
    let routes = sample["routes"].as_array().unwrap();
    routes.iter().find(|route| route["id"] == id).unwrap().clone()
}

/// 等到线路的采样满足条件。
pub async fn settled(network: &Router, id: &str, condition: impl Fn(&Value) -> bool) -> Value {
    eventually(|| condition(&sample(network, id))).await;
    sample(network, id)
}

pub fn healthy(route: &Value) -> bool {
    route["healthy"] == true
}
