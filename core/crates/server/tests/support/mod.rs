//! 进程内出口与真实回环连接。只用公开夹具。

#![allow(dead_code, reason = "各测试文件只用到其中一部分")]

mod mapping;

pub use mapping::Mapping;
use std::{
    fs,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU32, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinSet,
};
use wataru_base::{
    Abort, Target,
    config::Token,
    dial::Dial,
    resolve::Resolver,
    service::{Slots, listen, serve},
};
use wataru_server::{Config, Server};
use wataru_tls::{ClientTls, ServerTls, TlsDial, TlsStream, Trust};
use wataru_tunnel::open::{Exit, Identity};

pub const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../test/fixtures");
/// 公开的测试凭据。
pub const TOKEN: &str = "_jgluoPAuWfa9knrocl1d8UL95tDSN4u25CmhQnCAzU";
pub const SECOND: Duration = Duration::from_secs(1);

pub async fn soon<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), work).await.expect("等待超时")
}

/// 反复检查，直到条件成立。
pub async fn eventually(what: &str, limit: Duration, mut ready: impl FnMut() -> bool) {
    let waiting = async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    tokio::time::timeout(limit, waiting).await.unwrap_or_else(|_| panic!("等待超时：{what}"));
}

/// 经不传播关闭的映射连接出口，存活期限足够长。
pub async fn mapped(port: u16) -> (Mapping, Exit) {
    let mapping = Mapping::start(port).await;
    let view = Exit { server: Target::new("127.0.0.1", mapping.port), ..client() };
    (mapping, view)
}

/// 早于目标建链和存活期限，且两端都已自行关闭，不能靠丢弃映射释放。
pub async fn released_without_fin(mapping: &Mapping, release: impl Future<Output = ()>) {
    let limit = SECOND * 5;
    tokio::time::timeout(limit, release).await.expect("撤销通知未及时释放对端");
    eventually("映射两端自行关闭", limit, || mapping.connections() == 0).await;
    assert_eq!(mapping.hidden(), 2);
}

/// 由测试控制何时返回的名称解析，并记录被查询的名称。
#[derive(Clone, Default)]
pub struct Names(Arc<Gate>);

#[derive(Default)]
struct Gate {
    held: Mutex<bool>,
    released: Condvar,
    asked: Mutex<Vec<String>>,
    answered: AtomicUsize,
}

impl Names {
    /// 解析到 127.0.0.1，`missing.test` 除外。
    pub fn resolver(&self) -> Resolver {
        let gate = self.0.clone();
        Resolver::with_lookup(Duration::ZERO, move |host, _| {
            gate.asked.lock().unwrap().push(host.to_owned());
            drop(gate.released.wait_while(gate.held.lock().unwrap(), |held| *held).unwrap());
            gate.answered.fetch_add(1, Ordering::Relaxed);
            if host == "missing.test" {
                return Err(wataru_base::Fault::new("ENOTFOUND", "getaddrinfo ENOTFOUND missing.test"));
            }
            Ok(vec!["127.0.0.1:0".parse().unwrap()])
        })
    }

    pub fn hold(&self) {
        *self.0.held.lock().unwrap() = true;
    }

    pub fn release(&self) {
        *self.0.held.lock().unwrap() = false;
        self.0.released.notify_all();
    }

    pub async fn answer_pending(&self) {
        let pending = self.asked().len();
        self.release();
        eventually("迟到的解析返回", SECOND * 5, || self.0.answered.load(Ordering::Relaxed) == pending).await;
    }

    pub fn asked(&self) -> Vec<String> {
        self.0.asked.lock().unwrap().clone()
    }

    pub async fn wait_asked(&self) {
        soon(async {
            while self.asked().is_empty() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
    }
}

impl Drop for Names {
    fn drop(&mut self) {
        self.release();
    }
}

/// 使用公开测试身份的出口参数，存活期限足够长。
pub fn configured(change: impl FnOnce(&mut Config)) -> Config {
    let read = |name: &str| fs::read(format!("{FIXTURES}/{name}")).unwrap();
    let tls = ServerTls::new(&read("tls-server.pem"), &read("tls-server-key.pem")).unwrap();
    let mut config = Config::new(Token::parse(TOKEN).unwrap(), tls);
    change(&mut config);
    config.check().unwrap();
    config
}

/// 持有正确凭据的客户端，由调用方填写拨号地址。
pub fn client() -> Exit {
    let ca = fs::read(format!("{FIXTURES}/tls-ca.pem")).unwrap();
    Exit {
        server: Target::new("127.0.0.1", 0),
        resolver: Resolver::new(Duration::ZERO),
        identity: Identity {
            name: "localhost".into(),
            tls: ClientTls::new(&Trust::from_pem(&ca)),
            token: Token::parse(TOKEN).unwrap(),
        },
        avoid: None,
        connect: Duration::from_secs(5),
        heartbeat: Duration::from_secs(5),
        stall: wataru_base::config::STALL,
    }
}

pub struct TestExit {
    pub address: SocketAddr,
    pub names: Names,
    pub server: Arc<Server>,
    slots: Slots,
    sessions: Arc<Mutex<JoinSet<()>>>,
    task: tokio::task::JoinHandle<()>,
}

impl TestExit {
    pub async fn start(change: impl FnOnce(&mut Config)) -> Self {
        let config = configured(change);
        let slots = Slots::new(config.common.max_connections);
        let names = Names::default();
        let server = Arc::new(Server::with_resolver(config, names.resolver()));
        let listening = listen("127.0.0.1", 0).await.unwrap();
        let address = listening.address;
        let used = slots.clone();
        let shared = server.clone();
        let sessions = Arc::new(Mutex::new(JoinSet::new()));
        let running = sessions.clone();
        let task = tokio::spawn(async move {
            let accept = |stream, peer: SocketAddr, slot| {
                let server = shared.clone();
                running.lock().unwrap().spawn(async move {
                    server.serve(stream, &peer.to_string(), &Abort::new()).await;
                    drop(slot);
                });
            };
            match serve(&listening, &used, |_| {}, accept).await {}
        });
        Self { address, names, server, slots, sessions, task }
    }

    /// 客户端看到的出口。
    pub fn exit(&self) -> Exit {
        Exit { server: Target::new(self.address.ip().to_string(), self.address.port()), ..client() }
    }

    /// 只完成 TLS 和应用协议协商的客户端，之后的字节由用例给出。
    pub async fn raw(&self, packet: bool) -> TlsStream {
        let (exit, signal, resolver) = (self.exit(), Abort::new(), Resolver::new(Duration::ZERO));
        let dial =
            Dial { target: &exit.server, timeout: exit.connect, resolver: &resolver, avoid: None, signal: &signal };
        let dialing = TlsDial { dial, name: &exit.identity.name, tls: &exit.identity.tls, packet };
        soon(dialing.connect()).await.unwrap()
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

    pub fn sessions(&self) -> usize {
        self.slots.used()
    }
}

impl Drop for TestExit {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// 统计接入次数的 TCP 目标。
pub struct Site {
    pub port: u16,
    listener: TcpListener,
}

impl Site {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        Self { port: listener.local_addr().unwrap().port(), listener }
    }

    pub async fn accept(&self) -> TcpStream {
        soon(self.listener.accept()).await.unwrap().0
    }

    /// 一小段时间内没有任何连接到达。
    pub async fn untouched(&self) {
        let accepted = tokio::time::timeout(Duration::from_millis(100), self.listener.accept()).await;
        assert!(accepted.is_err(), "目标不应被访问");
    }
}

/// 假的虚拟接口组件，只验证管道握手、报文边界和回收。
pub struct Helper(PathBuf);

impl Helper {
    pub fn new(script: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!("exit-tun-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let directory = std::env::temp_dir().join(name);
        fs::create_dir(&directory).unwrap();
        let guard = "set -e\n[ -z \"$TUNNEL_TOKEN$HOME\" ]\n[ \"$1\" = --mtu ]\n";
        let record = "echo \"$2\" >> \"$(dirname \"$0\")/opened\"\necho $$ > \"$(dirname \"$0\")/pid\"\n";
        let path = directory.join("wataru-tun");
        // 由子进程写入：并行的用例正在创建进程时，本进程持有的可写描述符会让紧接着的执行报 `ETXTBSY`。
        let write = ["-c", "printf %s \"$1\" > \"$0\" && chmod 700 \"$0\""];
        let text = format!("#!/bin/sh\n{guard}{record}{script}\n");
        let written = std::process::Command::new("/bin/sh").args(write).arg(&path).arg(text).status();
        assert!(written.unwrap().success());
        // macOS 首次执行一个新文件时要先检查它，耗时可能超过建链期限。没有参数时它立即退出。
        assert!(!std::process::Command::new(&path).env_clear().status().unwrap().success());
        Self(directory)
    }

    pub fn path(&self) -> Option<String> {
        Some(self.0.join("wataru-tun").to_string_lossy().into_owned())
    }

    /// 每次启动时收到的 MTU。
    pub fn opened(&self) -> Vec<String> {
        let text = fs::read_to_string(self.0.join("opened")).unwrap_or_default();
        text.lines().map(str::to_owned).collect()
    }

    /// 最近一次启动的进程已经退出并被回收。系统很忙时，它可能还没来得及记下自己就被结束了。
    pub async fn gone(&self) {
        let Ok(pid) = fs::read_to_string(self.0.join("pid")) else { return };
        let process = rustix::process::Pid::from_raw(pid.trim().parse().unwrap()).unwrap();
        soon(async {
            while rustix::process::test_kill_process(process).is_ok() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await;
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn quiet(_: &'static str) {}

pub fn signal() -> Abort {
    Abort::new()
}

/// 状态达到预期后返回。
pub async fn until(mut state: watch::Receiver<bool>) {
    soon(state.wait_for(|reached| *reached)).await.unwrap();
}
