//! 进程内的入口与出口，经真实回环 TLS 连接。只用公开夹具。

#![allow(dead_code, reason = "各测试文件只用到其中一部分")]

use serde_json::Value;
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
    Target,
    config::{Common, Env, Token},
    ipc::{self, Receiver},
    resolve::Resolver,
    service::{Slots, listen, serve},
};
use wataru_client::{
    checks::Checks,
    connection::Local,
    events::Publisher,
    metrics::Metrics,
    open::{Egress, Entry},
};
use wataru_server::{Config, Server};
use wataru_tls::{ClientTls, Trust};
use wataru_tunnel::{
    Tcp,
    open::{Exit, Identity},
};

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
    pub async fn start(extra: &[&str]) -> Self {
        let files =
            [format!("--cert-file={FIXTURES}/tls-server.pem"), format!("--key-file={FIXTURES}/tls-server-key.pem")];
        let args = files.into_iter().chain(extra.iter().map(|arg| (*arg).to_owned()));
        let config = Config::load(args, &Env::from_iter([("TUNNEL_TOKEN", TOKEN)])).unwrap().unwrap();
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
                    server.serve(stream, &peer.to_string()).await;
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

/// 直接交给一个出口的入口环境，附带事件接收端。
pub struct TestEntry {
    pub entry: Arc<Entry>,
    pub events: Receiver,
    pub checks: Checks,
}

impl TestEntry {
    pub fn new(server: SocketAddr) -> Self {
        Self::with(server, TOKEN, None, Duration::from_secs(5), Duration::from_secs(5))
    }

    pub fn with(server: SocketAddr, token: &str, target: Option<Target>, connect: Duration, stall: Duration) -> Self {
        let ((_, events), peer) = ipc::pair().unwrap();
        let sender = publisher(peer);
        let heartbeat = Duration::from_secs(5);
        let common = Common { host: "127.0.0.1".into(), port: 0, connect, heartbeat, stall, max_connections: 0 };
        let server = Target::new(server.ip().to_string(), server.port());
        let resolver = Resolver::new(Duration::ZERO);
        let exit = Exit { server, identity: identity(token), resolver, avoid: None, connect, heartbeat, stall };
        let metrics = Some(Metrics::new(Publisher::new(sender)));
        Self {
            entry: Arc::new(Entry { common, egress: Egress::Exit(Box::new(exit)), target, metrics }),
            events,
            checks: Checks::default(),
        }
    }

    /// 下一条事件，去掉每次都不同的标识。
    pub async fn event(&mut self) -> Value {
        let mut message: Value = soon(self.events.recv()).await.expect("事件通道已关闭");
        assert_eq!(message["type"], "event");
        message["event"].take()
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

/// 把通道的另一端包装成发送方。
fn publisher(fd: std::os::fd::OwnedFd) -> ipc::Sender {
    ipc::adopt(fd).unwrap().0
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
