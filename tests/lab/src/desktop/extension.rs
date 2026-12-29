//! 系统扩展的对端，供 Swift 测试在空目录中启动，`ready.json` 出现即可连接，标准输入关闭后收尾。
//!
//! 默认启动两个真实的内核实例并公布它们的本机桥，另有五个有缺陷的对端。`--scripted` 只终止 TLS，由
//! Swift 在管道上逐字节核对请求和给出应答，不让生产编解码器自证。

use super::{outcome, tls};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    cell::Cell,
    env,
    io::ErrorKind,
    net::{IpAddr, Ipv4Addr},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, split, stdin, stdout},
    net::{TcpListener, TcpStream},
    time::{Instant, sleep},
};
use tokio_rustls::server::TlsStream;
use wataru_lab::{
    HOST,
    console::{Console, Scratch, merge},
    target::{Tcp, Udp},
    until,
};
use wataru_tls::BridgeIdentity;

const ALPN: &[u8] = b"wataru/local-1";
const TOKEN_LENGTH: usize = 32;
/// 没有程序监听的端口，指向它的线路总是被拒绝。
const CLOSED: u16 = 1;
/// 整个夹具的寿命。Swift 一侧停住时不能一直占着后台实例。
const LIFETIME: Duration = Duration::from_secs(30);
/// 测试结束后，扩展放开全部连接的期限。
const SETTLED: Duration = Duration::from_secs(3);

fn token(identity: &BridgeIdentity) -> Vec<u8> {
    STANDARD.decode(&identity.token).expect("令牌是 base64")
}

fn settings(port: u16, identity: &BridgeIdentity) -> Value {
    json!({"bridgePort": port, "token": identity.token, "certificate": identity.certificate})
}

pub async fn scripted() -> ! {
    outcome::begin();
    let relayed = tokio::time::timeout(LIFETIME, relay()).await;
    outcome::finish(relayed.is_ok())
}

/// 接受一条连接，确认扩展先出示令牌并等待应答，随后把 TLS 内的字节与标准输入输出对接。
async fn relay() {
    let identity = BridgeIdentity::create();
    let listener = TcpListener::bind((HOST, 0)).await.expect("监听");
    outcome::publish("ready", &settings(listener.local_addr().expect("已监听").port(), &identity));
    let (stream, _) = listener.accept().await.expect("接入扩展");
    drop(listener);
    let _ = stream.set_nodelay(true);
    let mut tls = tls::bridge(&identity, &[ALPN]).accept(stream).await.expect("TLS 握手");
    assert_eq!(tls.get_ref().1.alpn_protocol(), Some(ALPN));
    let mut received = Vec::new();
    while received.len() < TOKEN_LENGTH {
        assert!(tls.read_buf(&mut received).await.expect("读取令牌") > 0, "扩展没有出示完整令牌");
    }
    assert!(received == token(&identity), "令牌不符，或应答前发送了扩展请求");
    tls.write_all(&[0]).await.expect("应答令牌");
    tls.flush().await.expect("应答令牌");

    let (mut from_extension, mut to_extension) = split(tls);
    let finished = Cell::new(false);
    let answering = async {
        let (mut script, mut buffer) = (stdin(), vec![0; 64 * 1024]);
        loop {
            let count = script.read(&mut buffer).await.expect("读取测试给出的应答");
            if count == 0 {
                finished.set(true);
                // 扩展可能已经先离开。
                let _ = to_extension.shutdown().await;
                return;
            }
            to_extension.write_all(&buffer[..count]).await.expect("发给扩展");
            to_extension.flush().await.expect("发给扩展");
        }
    };
    let observing = async {
        let (mut observed, mut buffer) = (stdout(), vec![0; 64 * 1024]);
        loop {
            match from_extension.read(&mut buffer).await {
                Ok(0) => return,
                // 系统的网络库取消连接时不一定发送 close_notify。
                Err(error) if error.kind() == ErrorKind::UnexpectedEof => return,
                // 应答说完时扩展可能正好离开，我方的结束通知到得更晚，系统以复位回应。
                Err(error) if finished.get() && error.kind() == ErrorKind::ConnectionReset => return,
                received => {
                    let count = received.expect("读取扩展的数据");
                    observed.write_all(&buffer[..count]).await.expect("交给测试");
                    observed.flush().await.expect("交给测试");
                }
            }
        }
    };
    // 扩展结束即收尾，测试靠标准输出随进程关闭得知这一点。
    tokio::pin!(observing);
    tokio::select! {
        () = &mut observing => {}
        () = answering => observing.await,
    }
}

pub async fn run() -> ! {
    outcome::begin();
    let scratches = Arc::new([Scratch::new(), Scratch::new()]);
    let mut work = tokio::spawn(exercise(scratches.clone()));
    let completed = tokio::select! {
        result = &mut work => result.is_ok(),
        () = outcome::terminated() => false,
        () = sleep(LIFETIME) => false,
    };
    if !work.is_finished() {
        work.abort();
        let _ = work.await;
    }
    // 后台实例不随适配器退出，中途失败也要由这里停止。
    let (core, [first, second]) = (PathBuf::from(core()), scratches.each_ref().map(Scratch::state));
    tokio::join!(outcome::reclaim(&core, &first), outcome::reclaim(&core, &second));
    drop(scratches);
    outcome::finish(completed)
}

fn core() -> String {
    env::var("WATARU_CORE").expect("需要 WATARU_CORE")
}

async fn exercise(scratches: Arc<[Scratch; 2]>) {
    let common = json!({
        "dnsServers": [HOST],
        "inbound": {"connectTimeoutMs": 3000, "heartbeatTimeoutMs": 3000, "stallTimeoutMs": 5000},
    });
    let [transparent, tun] = &*scratches;
    let rule = json!({"id": "app", "type": "app", "value": "org.example.proxy", "action": "proxy"});
    let direct = json!({
        "capture": {"mode": "transparent", "dnsProxy": true}, "policy": {"mode": "direct", "rules": [rule]},
    });
    let direct = transparent.config(CLOSED, &merge(common.clone(), &direct));
    let routed = json!({
        "capture": {"mode": "tun", "dnsProxy": true, "mtu": 1280},
        "selection": {"routeID": "tcp", "policy": "automatic"}, "routePolicies": {"other": "locked"},
    });
    let mut routed = tun.config(CLOSED, &merge(common, &routed));
    // 名称需要在隧道外解析的线路。当前网络锁定在另一条线路上，内核不会真的去解析或拨号。
    let routes = routed["configuration"]["routes"].as_array_mut().expect("线路是数组");
    routes.push(merge(routes[0].clone(), &json!({"id": "named", "dialHost": "bootstrap.test"})));

    let states = [transparent.state(), tun.state()];
    let ((mut console, mut ready), (mut other, tunnel)) =
        tokio::join!(start(&states[0], &direct), start(&states[1], &routed));
    let stream = Tcp::start(greet).await;
    let packets = Udp::echo(IpAddr::V4(Ipv4Addr::LOCALHOST)).await;
    let mut impostors = Vec::new();
    for mode in ["wrongCertificate", "missingALPN", "badAck", "eofAck", "joinedAck"] {
        let impostor = Impostor::start(mode).await;
        ready["impostors"][mode] = impostor.settings.clone();
        impostors.push(impostor);
    }
    ready["dnsTunnel"] = tunnel;
    ready["tcp"] = stream.port.into();
    ready["udp"] = packets.address.port().into();
    outcome::publish("ready", &ready);

    let mut control = stdin();
    while control.read(&mut [0; 1024]).await.expect("等待测试结束") > 0 {}
    for impostor in &impostors {
        impostor.verify().await;
    }
    settled(&mut other).await;
    let metrics = settled(&mut console).await;
    for count in ["directUpBytes", "directDownBytes"] {
        assert!(metrics[count].as_u64().is_some_and(|bytes| bytes > 0), "扩展连接没有正确转发：{metrics}");
    }
    console.close().await;
    other.close().await;
}

/// 等实例的业务流全部结束，返回那时的计量。
async fn settled(console: &mut Console) -> Value {
    let deadline = Instant::now() + SETTLED;
    loop {
        let metrics = console.expect("snapshot", json!({})).await["metrics"].take();
        if metrics["activeCount"] == 0 {
            return metrics;
        }
        assert!(Instant::now() < deadline, "扩展连接没有收尾：{metrics}");
        sleep(Duration::from_millis(10)).await;
    }
}

/// 启动一个后台实例，返回它的控制台和本机桥。
async fn start(state: &Path, config: &Value) -> (Console, Value) {
    let mut console = Console::open(core(), state);
    let mut live = console.start(config).await;
    let bridge = live["bridge"].take();
    assert!(bridge.is_object(), "实例没有本机桥");
    (console, bridge)
}

/// 先问候，等对端说完再原样送回。
async fn greet(mut stream: TcpStream) {
    let mut received = Vec::new();
    let served = async {
        stream.write_all(b"welcome:").await?;
        stream.read_to_end(&mut received).await?;
        stream.write_all(&received).await?;
        stream.shutdown().await
    };
    let _ = served.await;
}

/// 有缺陷的对端。扩展必须在错误的地方停下并放开连接：身份不对时不出示令牌，应答不对时不提交目标。
struct Impostor {
    mode: &'static str,
    /// 公布的连接参数。
    settings: Value,
    peer: Tcp,
    /// 收到完整令牌的次数。
    authenticated: Arc<AtomicUsize>,
}

impl Impostor {
    async fn start(mode: &'static str) -> Self {
        let published = BridgeIdentity::create();
        let own = if mode == "wrongCertificate" { BridgeIdentity::create() } else { published.clone() };
        let acceptor = tls::bridge(&own, if mode == "missingALPN" { &[] } else { &[ALPN] });
        // 收到完整令牌之后的应答，空的表示直接结束。`None` 表示根本不该收到令牌。
        let reply: Option<&[u8]> = match mode {
            "wrongCertificate" | "missingALPN" => None,
            "badAck" => Some(&[0x7f]),
            "eofAck" => Some(&[]),
            _ => Some(b"\0{\"ok\":true}\n"),
        };
        let authenticated = Arc::new(AtomicUsize::new(0));
        let (token, count) = (token(&published), authenticated.clone());
        let peer = Tcp::start(move |stream| {
            let (accepting, token, count) = (acceptor.accept(stream), token.clone(), count.clone());
            async move {
                // 扩展拒绝证书时握手不会完成。
                if let Ok(tls) = accepting.await {
                    answer(mode, tls, &token, reply, &count).await;
                }
            }
        })
        .await;
        Self { mode, settings: settings(peer.port, &published), peer, authenticated }
    }

    /// 连接全部结束之后才核对，途中的每个字节都已经检查过。
    async fn verify(&self) {
        until(&format!("{} 的连接收尾", self.mode), SETTLED, || self.peer.open() == 0 || outcome::failed()).await;
        assert!(self.peer.accepted() > 0, "{} 未连接", self.mode);
        if !["wrongCertificate", "missingALPN"].contains(&self.mode) {
            assert!(self.authenticated.load(Relaxed) > 0, "{} 未收到完整令牌", self.mode);
        }
    }
}

async fn answer(
    mode: &str,
    mut tls: TlsStream<TcpStream>,
    token: &[u8],
    reply: Option<&[u8]>,
    authenticated: &AtomicUsize,
) {
    let mut received = Vec::new();
    while tls.read_buf(&mut received).await.is_ok_and(|count| count > 0) {
        let reply = reply.unwrap_or_else(|| panic!("{mode} 收到了令牌或扩展请求"));
        assert!(received.len() <= token.len(), "{mode} 收到了扩展请求");
        if received.len() < token.len() {
            continue;
        }
        assert!(received == token, "{mode} 收到的令牌不符");
        authenticated.fetch_add(1, Relaxed);
        let answered = async {
            if reply.is_empty() {
                return tls.shutdown().await;
            }
            tls.write_all(reply).await?;
            tls.flush().await
        };
        let _ = answered.await;
    }
}
