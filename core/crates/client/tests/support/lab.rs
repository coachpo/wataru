//! 进程内的入口与出口，经真实回环 TLS 连接。只用公开夹具。

#![allow(dead_code, reason = "各测试文件只用到其中一部分")]

use serde_json::{Value, json};
use std::{
    fs,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    task::{JoinHandle, JoinSet},
};
use wataru_base::{
    Abort, Target,
    config::Token,
    events::{Notice, Publisher, Subscription},
    resolve::Resolver,
    service::{Slots, listen, serve},
    tasks::Tasks,
};
use wataru_client::{checks::Checks, connection::Local, metrics::Metrics, open::Entry};
use wataru_config::{Configuration, Plan};
use wataru_routing::{Options, Router};
use wataru_server::{Config, Server};
use wataru_tls::{ClientTls, ServerTls, Trust};
use wataru_tunnel::{Tcp, open::Identity};

pub const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../test/fixtures");
/// 公开的测试凭据。
pub const TOKEN: &str = "_jgluoPAuWfa9knrocl1d8UL95tDSN4u25CmhQnCAzU";

pub async fn soon<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), work).await.expect("等待超时")
}

pub fn identity(token: &str) -> Identity {
    let ca = fs::read(format!("{FIXTURES}/tls-ca.pem")).unwrap();
    Identity {
        name: "localhost".into(),
        tls: ClientTls::new(&Trust::from_pem(&ca)),
        token: Token::parse(token).unwrap(),
    }
}

/// 进程内出口，丢弃时停止接入。
pub struct TestExit {
    pub address: SocketAddr,
    pub slots: Slots,
    sessions: Arc<Mutex<JoinSet<()>>>,
    task: JoinHandle<()>,
}

impl TestExit {
    pub async fn start(change: impl FnOnce(&mut Config)) -> Self {
        let read = |name: &str| fs::read(format!("{FIXTURES}/{name}")).unwrap();
        let tls = ServerTls::new(&read("tls-server.pem"), &read("tls-server-key.pem")).unwrap();
        let mut config = Config::new(Token::parse(TOKEN).unwrap(), tls);
        change(&mut config);
        let slots = Slots::new(config.common.max_connections);
        let server = Arc::new(Server::new(config));
        let listening = listen("127.0.0.1", 0).await.unwrap();
        let address = listening.address;
        let used = slots.clone();
        let sessions = Arc::new(Mutex::new(JoinSet::new()));
        let running = sessions.clone();
        let task = tokio::spawn(async move {
            let accept = |stream, peer: SocketAddr, slot| {
                let server = server.clone();
                running.lock().unwrap().spawn(async move {
                    server.serve(stream, &peer.to_string(), &Abort::new()).await;
                    drop(slot);
                });
            };
            match serve(&listening, &used, |_| {}, accept).await {}
        });
        Self { address, slots, sessions, task }
    }

    /// 等到全部会话释放名额。会话中的 panic 在产品里会结束整个出口，这里同样视为失败。
    pub async fn drained(&self) {
        soon(async {
            while self.slots.used() > 0 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await;
        while let Some(session) = self.sessions.lock().unwrap().try_join_next() {
            session.expect("会话异常结束");
        }
    }
}

impl Drop for TestExit {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// 只有一个出口、一条 TCP 线路的入口环境，附带事件接收端。
pub struct TestEntry {
    pub entry: Arc<Entry>,
    pub events: Subscription,
    pub checks: Checks,
}

/// 到 `server` 的唯一一条线路。`options` 并入配置。
pub fn plan(server: SocketAddr, options: Value) -> Plan {
    let mut configuration = json!({
        "version": 2, "inbound": {"listenPort": 0, "maxConnections": 0}, "endpoints": [{"id": "exit"}],
        "routes": [{
            "id": "tcp", "endpointID": "exit", "kind": "tcp", "dialHost": server.ip(), "dialPort": server.port(),
        }],
        "selection": {"routeID": "tcp", "policy": "locked"}, "policy": {"mode": "proxy"},
    });
    for (name, value) in options.as_object().unwrap() {
        match (&mut configuration[name], value) {
            (Value::Object(known), Value::Object(more)) => known.extend(more.clone()),
            (known, value) => *known = value.clone(),
        }
    }
    Plan::new(Configuration::parse(configuration).unwrap()).unwrap()
}

pub fn router(plan: Plan, token: &str, resolver: Resolver) -> Arc<Router> {
    router_with(plan, token, Options { resolver, ..Options::default() })
}

pub fn router_with(plan: Plan, token: &str, options: Options) -> Arc<Router> {
    let options = Options { identities: [("exit".to_owned(), identity(token))].into(), ..options };
    Router::new(plan, Vec::new(), options, Arc::new(|_| {})).unwrap()
}

pub fn millis(limit: Duration) -> Value {
    json!(limit.as_millis() as u64)
}

impl TestEntry {
    pub fn new(server: SocketAddr) -> Self {
        Self::with(server, TOKEN, None, Duration::from_secs(5), Duration::from_secs(5))
    }

    /// 不分流，全部目标都交给出口。
    pub fn with(server: SocketAddr, token: &str, target: Option<Target>, connect: Duration, stall: Duration) -> Self {
        let inbound = json!({
            "connectTimeoutMs": millis(connect), "stallTimeoutMs": millis(stall), "heartbeatTimeoutMs": 5000,
        });
        let router = router(plan(server, json!({"inbound": inbound})), token, Resolver::new(Duration::ZERO));
        Self::over(router, target, true)
    }

    pub fn over(router: Arc<Router>, target: Option<Target>, unfiltered: bool) -> Self {
        let publisher = Publisher::default();
        let events = publisher.subscribe();
        let metrics = Metrics::new(publisher, Tasks::new());
        Self { entry: Arc::new(Entry { router, target, unfiltered, metrics }), events, checks: Checks::default() }
    }

    /// 下一条事件。
    pub async fn event(&mut self) -> Value {
        match soon(self.events.next()).await {
            Some(Notice::Event(event)) => event.into(),
            other => panic!("没有得到事件：{other:?}"),
        }
    }

    pub async fn events_until(&mut self, kind: &str) -> Vec<Value> {
        let mut found = Vec::new();
        loop {
            let event = self.event().await;
            let done = event["kind"] == kind;
            found.push(event);
            if done {
                return found;
            }
        }
    }
}

/// 一对已连接的套接字：（应用侧，入口侧的 [`Local`]）。
pub async fn local() -> (TcpStream, Local) {
    let (app, accepted) = sockets().await;
    let peer = accepted.peer_addr().unwrap().to_string();
    (app, Local { tcp: Tcp::new(accepted), peer, check: None })
}

pub async fn sockets() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (client, server) = tokio::join!(TcpStream::connect(listener.local_addr().unwrap()), listener.accept());
    (client.unwrap(), server.unwrap().0)
}
