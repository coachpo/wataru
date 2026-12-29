//! 入口引擎：启停、固定监听，以及运行中更换出口。
//!
//! 出口都是真实的隧道端，各有自己的身份和标记。每次断言业务到达了预期的地方，也断言其他地方没有收到。

#[path = "support/lab.rs"]
mod lab;

use lab::{FIXTURES, TOKEN, soon};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    future::poll_fn,
    net::SocketAddr,
    sync::{Arc, Mutex},
    task::Poll,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    runtime::Handle,
};
use wataru_base::{Abort, Fault, config::Token, events::Notice, resolve::Resolver};
use wataru_client::{Bridge, Engine, Host, Settings, Standalone, probe::Plan as Checklist};
use wataru_config::{Change, Configuration, RoutePolicy, Selection};
use wataru_policy::{Action, Request};
use wataru_routing::{LineID, Preview};
use wataru_tls::{BridgeIdentity, ClientTls, ServerTls, Trust};
use wataru_tunnel::open::Identity;

/// 一个出口和它专属的凭据。凭据不同，业务不可能误入别的出口而不被发现。
struct Exit {
    id: &'static str,
    engine: wataru_server::Engine,
    address: SocketAddr,
    token: [u8; 32],
    /// 出口替客户端解析过的名称。
    asked: Names,
}

type Names = Arc<Mutex<Vec<String>>>;

/// 全部名称都解析到回环，并记下被问过的名称。
fn recording(asked: &Names) -> Resolver {
    let asked = asked.clone();
    Resolver::with_lookup(Duration::ZERO, move |host, _| {
        asked.lock().unwrap().push(host.to_owned());
        Ok(vec!["127.0.0.1:0".parse().unwrap()])
    })
}

impl Exit {
    async fn start(id: &'static str, seed: u8) -> Self {
        let read = |name: &str| fs::read(format!("{FIXTURES}/{name}")).unwrap();
        let tls = ServerTls::new(&read("tls-server.pem"), &read("tls-server-key.pem")).unwrap();
        let (token, asked) = ([seed; 32], Names::default());
        let config = wataru_server::Config::new(Token::new(token), tls);
        let server = wataru_server::Server::with_resolver(config, recording(&asked));
        let engine = wataru_server::Engine::with_server(server);
        let address = engine.start().await.unwrap();
        Self { id, engine, address, token, asked }
    }

    fn identity(&self) -> Identity {
        let ca = fs::read(format!("{FIXTURES}/tls-ca.pem")).unwrap();
        let tls = ClientTls::new(&Trust::from_pem(&ca));
        Identity { name: "localhost".into(), tls, token: Token::new(self.token) }
    }

    fn route(&self, id: &str) -> Value {
        json!({"id": id, "endpointID": self.id, "kind": "tcp", "dialHost": "127.0.0.1", "dialPort": self.address.port()})
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

/// 目标站点：应答请求行里的路径和它是第几次请求，并记下全部请求。
struct Site {
    port: u16,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Site {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (port, seen) = (listener.local_addr().unwrap().port(), Arc::new(Mutex::new(Vec::new())));
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let mut stream = BufReader::new(listener.accept().await.unwrap().0);
                let log = log.clone();
                tokio::spawn(async move {
                    let mut line = String::new();
                    while stream.read_line(&mut line).await.is_ok_and(|count| count > 0) {
                        let request = line.trim().to_owned();
                        while line != "\r\n" {
                            line.clear();
                            if stream.read_line(&mut line).await.unwrap_or_default() == 0 {
                                return;
                            }
                        }
                        log.lock().unwrap().push(request);
                        if stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await.is_err() {
                            return;
                        }
                        line.clear();
                    }
                });
            }
        });
        Self { port, seen }
    }

    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

struct Lab {
    near: Exit,
    far: Exit,
    site: Site,
    /// 本机替直连目标解析过的名称。
    asked: Names,
}

impl Lab {
    async fn start() -> Self {
        let (near, far) = (Exit::start("near", 1).await, Exit::start("far", 2).await);
        Self { near, far, site: Site::start().await, asked: Names::default() }
    }

    fn configuration(&self, selection: Value, policy: Value) -> Configuration {
        let endpoint = |exit: &Exit| json!({"id": exit.id, "name": exit.id});
        let configuration = json!({
            "version": 2, "inbound": {"listenPort": 0, "stallTimeoutMs": 20_000},
            "endpoints": [endpoint(&self.near), endpoint(&self.far)],
            "routes": [self.near.route("near-lan"), self.far.route("far-lan"), self.near.route("near-spare")],
            "selection": selection, "policy": policy,
        });
        Configuration::parse(configuration).unwrap()
    }

    fn settings(&self, configuration: Configuration) -> Settings {
        let identities: HashMap<_, _> =
            [&self.near, &self.far].map(|exit| (exit.id.to_owned(), exit.identity())).into();
        Settings { identities, resolver: recording(&self.asked), ..Settings::new(configuration) }
    }

    async fn engine(&self, selection: Value, policy: Value) -> Engine {
        let engine = Engine::new(Standalone, self.settings(self.configuration(selection, policy))).unwrap();
        engine.start().await.unwrap();
        engine
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }

    /// 经出口发起过的业务数。
    fn counts(&self) -> [u64; 2] {
        [&self.near, &self.far].map(|exit| exit.engine.snapshot().totals.connections)
    }
}

fn locked(route: &str) -> Value {
    json!({"direct": false, "routeID": route, "policy": "locked"})
}

fn proxy() -> Value {
    json!({"mode": "proxy"})
}

fn choose(route: &str) -> Selection {
    Selection { direct: false, endpoint_id: None, route_id: Some(route.into()), policy: RoutePolicy::Locked }
}

fn direct(last: Option<&str>) -> Selection {
    Selection { direct: true, route_id: last.map(str::to_owned), ..Selection::default() }
}

async fn select(engine: &Engine, selection: Selection) -> u64 {
    soon(engine.select(selection, &Abort::new())).await.unwrap()
}

/// 连接本地入口的应用。
struct App(BufReader<TcpStream>);

impl App {
    async fn connect(engine: &Engine) -> Self {
        let address = engine.snapshot().listening.unwrap().address;
        Self(BufReader::new(soon(TcpStream::connect(address)).await.unwrap()))
    }

    async fn send(&mut self, bytes: impl AsRef<[u8]>) {
        soon(self.0.write_all(bytes.as_ref())).await.unwrap();
    }

    async fn socks5(engine: &Engine, host: &str, port: u16) -> Self {
        let mut app = Self::connect(engine).await;
        app.send([5, 1, 0]).await;
        assert_eq!(app.take(2).await, [5, 0]);
        app.send([&[5, 1, 0, 3, host.len() as u8][..], host.as_bytes(), &port.to_be_bytes()].concat()).await;
        assert_eq!(app.take(10).await[1], 0);
        app
    }

    async fn tunnel(engine: &Engine, host: &str, port: u16) -> Self {
        let mut app = Self::connect(engine).await;
        app.send(format!("CONNECT {host}:{port} HTTP/1.1\r\n\r\n")).await;
        assert!(app.head().await.starts_with("HTTP/1.1 200"));
        app
    }

    async fn take(&mut self, count: usize) -> Vec<u8> {
        let mut buffer = vec![0; count];
        soon(self.0.read_exact(&mut buffer)).await.unwrap();
        buffer
    }

    async fn head(&mut self) -> String {
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            assert!(soon(self.0.read_line(&mut head)).await.unwrap() > 0, "连接提前结束：{head:?}");
        }
        head
    }

    /// 以普通代理请求访问站点，返回状态行。
    async fn get(&mut self, host: &str, port: u16, path: &str) -> String {
        self.send(format!("GET http://{host}:{port}{path} HTTP/1.1\r\nHost: {host}\r\n\r\n")).await;
        self.response().await
    }

    async fn response(&mut self) -> String {
        let head = self.head().await;
        if head.to_lowercase().contains("content-length: 2") {
            assert_eq!(self.take(2).await, b"ok");
        }
        head.lines().next().unwrap().to_owned()
    }

    /// 在已经接通的隧道里直接与站点对话。
    async fn talk(&mut self, path: &str) {
        self.send(format!("GET {path} HTTP/1.1\r\nHost: h\r\n\r\n")).await;
        assert_eq!(self.response().await, "HTTP/1.1 200 OK");
    }
}

/// 没有任何远端出口、身份和凭据时，同一个监听照常服务三种协议，全部由本机解析和连接。
#[tokio::test]
async fn a_local_entry_needs_no_exit_at_all() {
    let (site, asked) = (Site::start().await, Names::default());
    let mut configuration = Configuration::local();
    configuration.inbound.listen_port = 0;
    let settings = Settings { resolver: recording(&asked), ..Settings::new(configuration) };
    let engine = Engine::new(Standalone, settings).unwrap();
    let listening = engine.start().await.unwrap();
    assert_eq!(engine.snapshot().listening, Some(listening));
    App::socks5(&engine, "socks.test", site.port).await.talk("/socks").await;
    App::tunnel(&engine, "connect.test", site.port).await.talk("/connect").await;
    assert_eq!(App::connect(&engine).await.get("http.test", site.port, "/http").await, "HTTP/1.1 200 OK");
    let absolute = format!("GET http://http.test:{}/http HTTP/1.1", site.port);
    assert_eq!(site.seen(), ["GET /socks HTTP/1.1", "GET /connect HTTP/1.1", &absolute]);
    assert_eq!(*asked.lock().unwrap(), ["socks.test", "connect.test", "http.test"]);
    let snapshot = engine.snapshot();
    assert_eq!((snapshot.generation, snapshot.lines.len()), (1, 0));
    engine.stop().await;
}

/// 监听地址在切换前后不变，也不是停下再起来：切换期间保持的连接一直可用。
#[tokio::test]
async fn switching_exits_keeps_the_listener_and_open_tunnels() {
    let lab = Lab::start().await;
    let engine = lab.engine(json!({"direct": true}), proxy()).await;
    let listening = engine.snapshot().listening.unwrap();
    let mut local = App::socks5(&engine, "first.test", lab.site.port).await;
    local.talk("/a").await;

    assert_eq!(select(&engine, choose("near-lan")).await, 2);
    let mut near = App::tunnel(&engine, "second.test", lab.site.port).await;
    near.talk("/b").await;
    assert_eq!(select(&engine, choose("far-lan")).await, 3);
    let mut far = App::socks5(&engine, "third.test", lab.site.port).await;
    far.talk("/c").await;
    assert_eq!(engine.snapshot().listening.unwrap(), listening);
    assert_eq!(lab.counts(), [1, 1]);

    // 三条连接仍在各自原来的路径上。
    for app in [&mut local, &mut near, &mut far] {
        app.talk("/again").await;
    }
    assert_eq!(lab.counts(), [1, 1]);
    assert_eq!(lab.site.seen().len(), 6);
    let routes: Vec<_> = engine.snapshot().connections.into_iter().map(|row| row.route_id).collect();
    assert_eq!(routes, [None, Some("near-lan".into()), Some("far-lan".into())]);
    // 交给代理的名称只由出口解析，直连的只由本机解析。
    assert_eq!((lab.asked(), lab.near.asked()), (vec!["first.test".into()], vec!["second.test".into()]));
    assert_eq!(lab.far.asked(), ["third.test"]);

    // 回到本机直连后，保留的远端选择仍可用来切回。
    select(&engine, direct(Some("far-lan"))).await;
    App::socks5(&engine, "fourth.test", lab.site.port).await.talk("/d").await;
    assert_eq!((lab.counts(), lab.asked().len()), ([1, 1], 2));
    assert_eq!(engine.snapshot().selection.route_id.as_deref(), Some("far-lan"));
    engine.stop().await;
}

/// 普通 HTTP 按请求选路：同一条应用连接上的两个请求可以走不同的出口。
#[tokio::test]
async fn requests_on_one_connection_follow_the_selection_individually() {
    let lab = Lab::start().await;
    let engine = lab.engine(locked("near-lan"), proxy()).await;
    let mut app = App::connect(&engine).await;
    assert_eq!(app.get("one.test", lab.site.port, "/1").await, "HTTP/1.1 200 OK");
    assert_eq!(lab.counts(), [1, 0]);
    select(&engine, choose("far-lan")).await;
    assert_eq!(app.get("two.test", lab.site.port, "/2").await, "HTTP/1.1 200 OK");
    assert_eq!(lab.counts(), [1, 1]);
    select(&engine, direct(None)).await;
    assert_eq!(app.get("three.test", lab.site.port, "/3").await, "HTTP/1.1 200 OK");
    assert_eq!((lab.counts(), lab.asked()), ([1, 1], vec!["three.test".into()]));
    assert_eq!((lab.near.asked(), lab.far.asked()), (vec!["one.test".into()], vec!["two.test".into()]));
}

/// 目标收到请求后断开，恰好又在这时换了出口：请求失败，绝不从新出口再提交一次。
#[tokio::test]
async fn a_submitted_post_is_never_sent_again() {
    let lab = Lab::start().await;
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = origin.local_addr().unwrap().port();
    let engine = lab.engine(locked("near-lan"), proxy()).await;
    let mut app = App::connect(&engine).await;
    app.send(format!("POST http://pay.test:{port}/ HTTP/1.1\r\nHost: h\r\nContent-Length: 3\r\n\r\npay")).await;
    let mut upstream = BufReader::new(soon(origin.accept()).await.unwrap().0);
    let mut received = String::new();
    while !received.ends_with("\r\n\r\n") {
        soon(upstream.read_line(&mut received)).await.unwrap();
    }
    soon(upstream.read_exact(&mut [0; 3])).await.unwrap();
    select(&engine, choose("far-lan")).await;
    drop(upstream);
    assert_eq!(app.response().await, "HTTP/1.1 502 Bad Gateway");
    assert!(tokio::time::timeout(Duration::from_millis(200), origin.accept()).await.is_err());
    assert_eq!(lab.counts(), [1, 0]);
}

/// 候选出口不可用：返回原因，监听、原来的出口和保存的选择都不变。
#[tokio::test]
async fn a_failed_switch_changes_nothing() {
    let lab = Lab::start().await;
    let engine = lab.engine(locked("near-lan"), proxy()).await;
    let mut events = engine.subscribe();
    lab.far.engine.stop().await;
    let fault = soon(engine.select(choose("far-lan"), &Abort::new())).await.unwrap_err();
    assert_eq!((fault.code(), fault.route_id.as_deref()), ("ECONNREFUSED", Some("far-lan")));
    let snapshot = engine.snapshot();
    assert_eq!((snapshot.generation, snapshot.selection.route_id.as_deref()), (1, Some("near-lan")));
    App::socks5(&engine, "kept.test", lab.site.port).await.talk("/kept").await;
    assert_eq!(lab.counts(), [1, 0]);
    let Some(Notice::Event(first)) = events.next().await else { panic!() };
    assert_eq!(first["kind"], "tunnel.opened", "失败的切换不留下“已换用”的记录");
    // 不存在的线路不会被当成允许直连。
    let missing = engine.select(choose("nowhere"), &Abort::new()).await.unwrap_err();
    assert_eq!((missing.code(), missing.field.as_deref()), ("ERR_CONFIG", Some("selection")));
}

/// 正在使用的出口断开后，业务明确失败：同一出口的备用线路都不通时，不改用另一个可用的出口，也不改为直连。
#[tokio::test]
async fn a_broken_exit_never_hands_its_business_to_another() {
    let lab = Lab::start().await;
    let automatic = json!({"endpointID": "near", "policy": "automatic"});
    let engine = lab.engine(automatic, proxy()).await;
    App::socks5(&engine, "before.test", lab.site.port).await.talk("/before").await;
    lab.near.engine.stop().await;
    for (index, host) in ["one.test", "two.test", "three.test"].into_iter().enumerate() {
        let status = App::connect(&engine).await.get(host, lab.site.port, "/lost").await;
        assert_eq!(status, "HTTP/1.1 502 Bad Gateway", "第 {index} 次");
    }
    assert_eq!((lab.site.seen(), lab.asked()), (vec!["GET /before HTTP/1.1".to_owned()], vec![]));
    assert_eq!((lab.far.engine.snapshot().totals.connections, lab.far.asked()), (0, vec![]));
    // 由用户换到另一个出口之后才经过它。
    select(&engine, choose("far-lan")).await;
    App::socks5(&engine, "after.test", lab.site.port).await.talk("/after").await;
    assert_eq!(lab.far.asked(), ["after.test"]);
}

/// 连续快速切换以最后一次为准，被取代的得到明确的结论。
#[tokio::test(flavor = "multi_thread")]
async fn the_last_of_several_quick_switches_wins() {
    let lab = Lab::start().await;
    let engine = lab.engine(locked("near-lan"), proxy()).await;
    let next = |route: &str| Configuration { selection: choose(route), ..engine.configuration() };
    let (signal, limit) = (Abort::new(), Duration::from_secs(20));
    let first = soon(engine.prepare(next("far-lan"), Vec::new(), false, &signal, limit)).await.unwrap();
    let second = soon(engine.prepare(next("near-spare"), Vec::new(), false, &signal, limit)).await.unwrap();
    // 先准备好的那份已经作废，即使它的提交来得更晚。
    assert_eq!(engine.commit(second).unwrap(), 2);
    assert_eq!(engine.commit(first).unwrap_err().code(), "ERR_SUPERSEDED");
    assert_eq!(engine.snapshot().selection.route_id.as_deref(), Some("near-spare"));

    let routes = ["far-lan", "near-lan", "far-lan", "near-spare", "far-lan"];
    let racing = routes.map(|route| {
        let engine = &engine;
        async move { engine.select(choose(route), &Abort::new()).await }
    });
    let results = soon(futures(racing)).await;
    assert!(results.last().unwrap().is_ok(), "{results:?}");
    for result in &results[..results.len() - 1] {
        assert!(result.as_ref().is_ok() || result.as_ref().unwrap_err().code() == "ERR_SUPERSEDED", "{results:?}");
    }
    assert_eq!(engine.snapshot().selection.route_id.as_deref(), Some("far-lan"));
    App::socks5(&engine, "after.test", lab.site.port).await.talk("/x").await;
    assert_eq!((lab.counts(), lab.far.asked()), ([0, 1], vec!["after.test".into()]));
}

/// 依次开始、同时推进，按次序返回结果。
async fn futures<T, F: Future<Output = T>, const N: usize>(work: [F; N]) -> Vec<T> {
    let mut work = work.map(|item| (Box::pin(item), None));
    std::future::poll_fn(|cx| {
        for (item, done) in &mut work {
            if done.is_none()
                && let std::task::Poll::Ready(value) = item.as_mut().poll(cx)
            {
                *done = Some(value);
            }
        }
        if work.iter().all(|(_, done)| done.is_some()) { std::task::Poll::Ready(()) } else { std::task::Poll::Pending }
    })
    .await;
    work.into_iter().map(|(_, done)| done.unwrap()).collect()
}

/// 写明去向的规则不随默认出口改变，也不因为锁定而失效；没有写明的跟随默认出口。
#[tokio::test]
async fn explicit_rules_outlive_every_switch() {
    let lab = Lab::start().await;
    let rule =
        |id: &str, action: &str| json!({"id": id, "type": "domain", "value": format!("{id}.test"), "action": action});
    let mut named = rule("named", "proxy");
    named["endpointID"] = json!("far");
    let policy = json!({"mode": "proxy", "rules": [rule("near", "direct"), rule("forced", "proxy"), named, rule("no", "reject")]});
    let engine = lab.engine(locked("near-lan"), policy).await;
    let visit = async |host: &str| App::connect(&engine).await.get(host, lab.site.port, "/").await;
    for (selection, forced) in
        [(None, "near"), (Some(direct(Some("near-lan"))), "near"), (Some(choose("far-lan")), "far")]
    {
        if let Some(selection) = selection {
            select(&engine, selection).await;
        }
        for exit in [&lab.near, &lab.far] {
            exit.asked.lock().unwrap().clear();
        }
        lab.asked.lock().unwrap().clear();
        for host in ["near.test", "named.test", "forced.test"] {
            assert_eq!(visit(host).await, "HTTP/1.1 200 OK");
        }
        let before = lab.site.seen().len();
        assert_eq!(visit("no.test").await, "HTTP/1.1 403 Forbidden");
        assert_eq!(lab.site.seen().len(), before);
        assert_eq!(lab.asked(), ["near.test"]);
        let expected = if forced == "near" {
            [vec!["forced.test"], vec!["named.test"]]
        } else {
            [vec![], vec!["named.test", "forced.test"]]
        };
        assert_eq!(
            [lab.near.asked(), lab.far.asked()],
            expected.map(|names| names.into_iter().map(str::to_owned).collect::<Vec<_>>())
        );
    }
}

/// 监听、固定目标和接管方式不能热切换，要明确告诉调用方，不能悄悄忽略。
#[tokio::test]
async fn changes_that_need_a_new_listener_are_refused() {
    let lab = Lab::start().await;
    let engine = lab.engine(locked("near-lan"), proxy()).await;
    let current = engine.configuration();
    assert_eq!(engine.compare(current.clone()).unwrap(), Change::None);
    let mut renamed = current.clone();
    renamed.endpoints[0].name = "另一个名字".into();
    assert_eq!(engine.compare(renamed).unwrap(), Change::None);
    let mut moved = current.clone();
    moved.inbound.max_connections = 5;
    assert_eq!(engine.compare(moved.clone()).unwrap(), Change::Restart(vec!["maxConnections"]));
    assert_eq!(soon(engine.apply(moved, &Abort::new())).await.unwrap_err().code(), "ERR_RESTART_REQUIRED");
    let mut faster = current;
    faster.inbound.stall_timeout_ms = 1_000;
    assert_eq!(engine.compare(faster.clone()).unwrap(), Change::Live);
    assert_eq!(soon(engine.apply(faster, &Abort::new())).await.unwrap(), 2);
}

/// 检查一条没有选用的线路：完成认证、不访问目标，也不影响正在使用的出口。
#[tokio::test]
async fn an_idle_line_can_be_checked_on_its_own() {
    let lab = Lab::start().await;
    let engine = lab.engine(json!({"direct": true}), proxy()).await;
    let limit = Duration::from_secs(20);
    let report = soon(engine.check("far-lan", Vec::new(), &Abort::new(), limit)).await.unwrap();
    assert_eq!((report.id.as_str(), report.health.unwrap().healthy), ("far-lan", true));
    lab.near.engine.stop().await;
    let fault = soon(engine.check("near-lan", Vec::new(), &Abort::new(), limit)).await.unwrap_err();
    assert_eq!(fault.code(), "ECONNREFUSED");
    assert_eq!((engine.snapshot().generation, lab.counts()), (1, [0, 0]));
}

/// 用户断开一条连接，两端都看到中断，其他连接不受影响。
#[tokio::test]
async fn one_connection_can_be_closed() {
    let lab = Lab::start().await;
    let engine = lab.engine(locked("near-lan"), proxy()).await;
    let mut kept = App::socks5(&engine, "kept.test", lab.site.port).await;
    let mut closed = App::socks5(&engine, "closed.test", lab.site.port).await;
    let rows = engine.snapshot().connections;
    let target = rows.iter().find(|row| row.host == "closed.test").unwrap();
    assert!(engine.disconnect(&target.id));
    assert_eq!(soon(closed.0.read_u8()).await.unwrap_err().kind(), std::io::ErrorKind::ConnectionReset);
    kept.talk("/kept").await;
    assert_eq!(engine.snapshot().connections.len(), 1);
    assert!(!engine.disconnect(&target.id));
}

#[derive(Clone, Default)]
struct Recorder {
    connected: Arc<Mutex<Vec<String>>>,
    released: Arc<Mutex<Vec<String>>>,
}

impl Host for Recorder {
    fn connected(&self, route_id: &str, _: u16) {
        self.connected.lock().unwrap().push(route_id.into());
    }

    fn released(&self, line: &LineID) {
        self.released.lock().unwrap().push(line.route_id.clone());
    }
}

/// 旧线路要等最后一条连接结束才通知宿主可以停止它的组件。
#[tokio::test]
async fn the_host_learns_when_a_former_line_is_no_longer_used() {
    let lab = Lab::start().await;
    let host = Recorder::default();
    let engine = Engine::new(host.clone(), lab.settings(lab.configuration(locked("near-lan"), proxy()))).unwrap();
    engine.start().await.unwrap();
    let mut long = App::socks5(&engine, "long.test", lab.site.port).await;
    select(&engine, choose("far-lan")).await;
    long.talk("/still").await;
    assert_eq!(*host.released.lock().unwrap(), [""; 0]);
    drop(long);
    soon(async {
        while host.released.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    assert_eq!(*host.released.lock().unwrap(), ["near-lan"]);
    assert!(host.connected.lock().unwrap().contains(&"far-lan".to_owned()));
}

/// 停止后端口立即可用，没有任务、监听或连接留下；同一个引擎和同一进程里的其他引擎都不受影响。
#[tokio::test(flavor = "multi_thread")]
async fn entries_start_and_stop_without_leaving_anything_behind() {
    let lab = Lab::start().await;
    let other = lab.engine(json!({"direct": true}), proxy()).await;
    let engine = Engine::new(Standalone, lab.settings(lab.configuration(locked("near-lan"), proxy()))).unwrap();
    let idle = Handle::current().metrics().num_alive_tasks();
    for round in 1..=3 {
        let address = engine.start().await.unwrap().address;
        assert_eq!(engine.start().await.unwrap_err().code(), "ERR_STATE");
        let mut app = App::socks5(&engine, "used.test", lab.site.port).await;
        let _half = TcpStream::connect(address).await.unwrap();
        engine.stop().await;
        assert!(engine.snapshot().listening.is_none());
        assert_eq!(soon(app.0.read_u8()).await.unwrap_err().kind(), std::io::ErrorKind::ConnectionReset, "{round}");
        TcpListener::bind(address).await.expect("端口已经释放");
        assert!(TcpStream::connect(address).await.is_err());
        assert_eq!(engine.select(choose("far-lan"), &Abort::new()).await.unwrap_err().code(), "ERR_STATE");
    }
    soon(async {
        while Handle::current().metrics().num_alive_tasks() > idle {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    App::socks5(&other, "other.test", lab.site.port).await.talk("/other").await;
}

/// 启动失败时不留下已经打开的本机桥。
#[tokio::test]
async fn a_failed_start_releases_what_it_opened() {
    let lab = Lab::start().await;
    let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut configuration = lab.configuration(locked("near-lan"), proxy());
    configuration.inbound.listen_port = taken.local_addr().unwrap().port();
    let engine = Engine::new(Standalone, lab.settings(configuration)).unwrap();
    assert_eq!(engine.start().await.unwrap_err().code(), "EADDRINUSE");
    assert!(engine.snapshot().listening.is_none());
    drop(taken);
    engine.start().await.unwrap();
}

/// 选择本机直连时，链路检查走的也是直连，不会去碰闲置的出口。
/// 监管者离开或调用方设了期限时，启动会停在解析监听地址这一步，本机桥此时已经在监听。
#[tokio::test]
async fn an_abandoned_start_leaves_nothing_listening() {
    let port = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
    let mut configuration = Configuration::local();
    (configuration.inbound.listen_host, configuration.inbound.listen_port) = ("localhost".into(), 0);
    let bridge = Some(Bridge { identity: BridgeIdentity::create(), port });
    let engine = Engine::new(Standalone, Settings { bridge, ..Settings::new(configuration) }).unwrap();
    {
        let mut starting = Box::pin(engine.start());
        assert!(poll_fn(|cx| Poll::Ready(starting.as_mut().poll(cx).is_pending())).await);
        assert!(TcpListener::bind(("127.0.0.1", port)).await.is_err(), "本机桥应当已经在监听");
    }
    soon(async {
        while TcpListener::bind(("127.0.0.1", port)).await.is_err() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await;
    soon(engine.start()).await.unwrap();
    engine.stop().await;
}

#[tokio::test]
async fn checks_follow_a_local_selection() {
    let lab = Lab::start().await;
    let engine = lab.engine(json!({"direct": true, "routeID": "near-lan"}), proxy()).await;
    let url = format!("http://check.test:{}/", lab.site.port);
    let case = |id: &str, kind: &str, url: &str| json!({"caseID": id, "protocol": kind, "url": url});
    let secure = "https://127.0.0.1:1/";
    let cases = json!([case("s", "SOCKS5", &url), case("h", "HTTP", &url), case("c", "CONNECT", secure)]);
    let plan = Checklist::parse(&json!({"probeID": "p", "mode": "full", "cases": cases}), false).unwrap();
    let results = soon(engine.probe(&plan, &Abort::new(), |_| {})).await.unwrap();
    let passed: Vec<_> = results.iter().map(|report| report.http_status).collect();
    assert_eq!(passed, [Some(200), Some(200), None]);
    assert_eq!((lab.counts(), lab.asked()), ([0, 0], vec!["check.test".into(), "check.test".into()]));
    engine.stop().await;
    assert_eq!(engine.probe(&plan, &Abort::new(), |_| {}).await.unwrap_err().code(), "ERR_STATE");
}

/// 切换途中停止入口：准备随之放弃，不会在停止之后又生效。
#[tokio::test]
async fn stopping_abandons_a_switch_in_progress() {
    let lab = Lab::start().await;
    let engine = lab.engine(locked("near-lan"), proxy()).await;
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut next = engine.configuration();
    let port = silent.local_addr().unwrap().port();
    next.routes[1].transport = wataru_config::Transport::Tcp { dial_host: "127.0.0.1".into(), dial_port: port };
    next.selection = choose("far-lan");
    let signal = Abort::new();
    let switching = engine.apply(next, &signal);
    let stopping = async {
        let _held = silent.accept().await.unwrap();
        engine.stop().await;
    };
    let (result, ()) = tokio::join!(soon(switching), stopping);
    let fault: Fault = result.unwrap_err();
    assert_eq!(fault.code(), "ERR_STATE");
    assert_eq!(engine.configuration().selection.route_id.as_deref(), Some("near-lan"));
    let _ = TOKEN;
}

/// 预览不是另一套推断：它说走哪里，业务就真的走哪里，运行前后的结论也相同。
#[tokio::test]
async fn previews_match_what_actually_happens() {
    let lab = Lab::start().await;
    let rule =
        |id: &str, action: &str| json!({"id": id, "type": "suffix", "value": format!("{id}.test"), "action": action});
    let mut far = rule("far", "proxy");
    far["endpointID"] = "far".into();
    let mut spare = rule("spare", "proxy");
    spare["routeID"] = "near-spare".into();
    let policy = json!({"mode": "proxy", "rules": [rule("deny", "reject"), rule("home", "direct"), far, spare]});
    let configuration = lab.configuration(locked("near-lan"), policy);
    let engine = Engine::new(Standalone, lab.settings(configuration)).unwrap();
    let preview = |host: &str| engine.preview(&Request { host: Some(host), ..Request::default() }).unwrap();
    let hosts = ["a.deny.test", "a.home.test", "a.far.test", "a.spare.test", "a.other.test"];
    let expected = hosts.map(preview);
    let summary = expected.each_ref().map(|preview| {
        let Preview { decision, route_ids } = preview;
        (decision.action, decision.endpoint_id.as_deref(), route_ids.join(","))
    });
    assert_eq!(
        summary.each_ref().map(|(action, exit, routes)| (*action, *exit, routes.as_str())),
        [
            (Action::Reject, None, ""),
            (Action::Direct, None, ""),
            (Action::Proxy, Some("far"), "far-lan"),
            (Action::Proxy, Some("near"), "near-spare"),
            (Action::Proxy, Some("near"), "near-lan"),
        ]
    );
    engine.start().await.unwrap();
    assert_eq!(hosts.map(preview), expected);

    let mut app = App::connect(&engine).await;
    app.send(format!("CONNECT a.deny.test:{} HTTP/1.1\r\n\r\n", lab.site.port)).await;
    assert!(app.head().await.starts_with("HTTP/1.1 403"));
    for (host, preview) in hosts.iter().zip(&expected).skip(1) {
        let _app = App::socks5(&engine, host, lab.site.port).await;
        let connections = engine.snapshot().connections;
        let connection = connections.iter().find(|connection| connection.host == *host).unwrap();
        let Preview { decision, route_ids } = preview;
        assert_eq!((connection.action, connection.reason.as_ref()), (Some(decision.action), Some(&decision.reason)));
        assert_eq!((&connection.rule_id, &connection.endpoint_id), (&decision.rule_id, &decision.endpoint_id));
        assert_eq!(connection.route_id.iter().collect::<Vec<_>>(), route_ids.iter().collect::<Vec<_>>(), "{host}");
    }
    assert_eq!(lab.counts(), [2, 1]);
    engine.stop().await;
}

/// 不做分流的入口跟随默认出口，选择本机时也包括在内。
#[tokio::test]
async fn an_entry_without_rules_follows_the_default_exit() {
    let lab = Lab::start().await;
    let configuration = lab.configuration(json!({"direct": true}), json!({"mode": "proxy"}));
    let engine = Engine::new(Standalone, Settings { unfiltered: true, ..lab.settings(configuration) }).unwrap();
    engine.start().await.unwrap();
    for (selection, counts) in [(direct(None), [0, 0]), (choose("near-lan"), [1, 0]), (direct(None), [1, 0])] {
        select(&engine, selection).await;
        App::socks5(&engine, "localhost", lab.site.port).await.talk("/").await;
        assert_eq!(lab.counts(), counts);
    }
    engine.stop().await;
}

/// 固定映射和不做分流的入口不看规则，连本机地址也交给出口。
#[tokio::test]
async fn entries_without_rules_preview_the_exit() {
    let lab = Lab::start().await;
    let mut fixed = lab.configuration(locked("far-lan"), json!({"mode": "direct"}));
    fixed.inbound.fixed_target = Some("db.test:5432".into());
    let unfiltered = Settings { unfiltered: true, ..lab.settings(lab.configuration(locked("far-lan"), json!({}))) };
    for settings in [lab.settings(fixed), unfiltered] {
        let engine = Engine::new(Standalone, settings).unwrap();
        for start in [false, true] {
            if start {
                engine.start().await.unwrap();
            }
            let preview = engine.preview(&Request { host: Some("127.0.0.1"), ..Request::default() }).unwrap();
            assert_eq!((preview.decision.action, preview.route_ids), (Action::Proxy, vec!["far-lan".to_owned()]));
        }
        engine.stop().await;
    }
}
