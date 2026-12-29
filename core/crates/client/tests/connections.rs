//! 连接列表中的地址，连接结束后留下的回执，以及目标名称由谁解析。

#[path = "support/lab.rs"]
mod lab;
#[path = "support/reset.rs"]
mod reset;
#[path = "support/http.rs"]
mod support;

use base64::{Engine, engine::general_purpose::STANDARD};
use lab::*;
use rustls::{
    ClientConfig, RootCertStore, crypto::aws_lc_rs::default_provider, pki_types::CertificateDer, version::TLS13,
};
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    os::fd::AsFd,
    sync::{Arc, Mutex},
    time::Duration,
};
use support::*;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
};
use tokio_rustls::{TlsConnector, client::TlsStream};
use wataru_base::{Fault, Target, config::Common, ipc, resolve::Resolver, service::listen, sock};
use wataru_client::{
    bridge,
    connection::Local,
    desktop::Desktop,
    fixed, http,
    metrics::{self, Metrics},
    open::{Egress, open},
    socks5,
};
use wataru_routing::{Network, Notify, Options};
use wataru_tls::BridgeIdentity;
use wataru_tunnel::Tcp;

const HOST: &str = "127.0.0.1";
/// 只有连接列表才有的地址字段。
const ADDRESSES: [&str; 5] = ["peerHost", "peerPort", "localHost", "localPort", "realIP"];

fn sample(metrics: &Metrics) -> Value {
    metrics.sample().into()
}

fn addresses(row: &Value) -> [&Value; 5] {
    ADDRESSES.map(|name| row.get(name).unwrap_or(&Value::Null))
}

/// 应用连接的两端在列表中的写法。
fn endpoints(app: &TcpStream) -> [Value; 4] {
    let (own, entry) = (app.local_addr().unwrap(), app.peer_addr().unwrap());
    [json!(own.ip()), json!(own.port()), json!(entry.ip()), json!(entry.port())]
}

/// 已结束的连接：除阶段和时长外与最后一次采样相同，字段次序也固定。
fn receipt(row: &Value, closed: &Value) -> Value {
    let mut fields = row.as_object().unwrap().clone();
    let (Some(_), Some(_)) = (fields.shift_remove("elapsedMs"), fields.shift_remove("phase")) else { panic!("{row}") };
    fields.insert("phase".into(), "closed".into());
    fields.insert("elapsedMs".into(), closed["elapsedMs"].clone());
    fields.into()
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Protocol {
    Tcp,
    Socks5,
    Connect,
    Http,
}

/// 以一种协议请求访问 `host:port`。固定 TCP 没有请求。
fn request(protocol: Protocol, host: &str, port: u16) -> Vec<u8> {
    match protocol {
        Protocol::Tcp => Vec::new(),
        Protocol::Socks5 => {
            let length = host.len() as u8;
            [&[5, 1, 0, 5, 1, 0, 3, length][..], host.as_bytes(), &port.to_be_bytes()].concat()
        }
        Protocol::Connect => format!("CONNECT {host}:{port} HTTP/1.1\r\n\r\n").into(),
        Protocol::Http => format!("GET http://{host}:{port}/ HTTP/1.1\r\nHost: h\r\n\r\n").into(),
    }
}

/// 应用经入口建立一条连接，直到它出现在列表里。
async fn enter(lab: &mut TestEntry, protocol: Protocol, host: &str, port: u16) -> (TcpStream, Value) {
    let (mut app, local) = local().await;
    let (entry, target) = (lab.entry.clone(), Target::new(host, port));
    tokio::spawn(async move {
        match protocol {
            Protocol::Tcp => fixed::serve(&entry, local, &target).await,
            Protocol::Socks5 => socks5::serve(&entry, local).await,
            Protocol::Connect | Protocol::Http => http::serve(entry, local).await,
        }
    });
    app.write_all(&request(protocol, host, port)).await.unwrap();
    let opened = lab.event().await;
    assert_eq!(opened["kind"], "tunnel.opened", "{opened}");
    (app, opened)
}

/// 列表给出应用连接的两端；直连另给出实际连到的地址，经出口时不能用转发器或出口冒充。事件里都没有。
#[tokio::test]
async fn addresses_stay_in_the_list_and_never_name_a_relay() {
    let mut gateway = Gateway::start(LONG).await;
    let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let near = site.local_addr().unwrap().port();
    for protocol in [Protocol::Tcp, Protocol::Socks5, Protocol::Connect, Protocol::Http] {
        for direct in [false, true] {
            // 固定目标总是经过出口。
            if direct && protocol == Protocol::Tcp {
                continue;
            }
            // 目标端口恰好等于隧道的对端端口，也不能把隧道的对端当作目标。
            let (mut lab, host, port) = if direct {
                (support::direct(), "localhost", near)
            } else {
                (patient(gateway.address), "h.test", gateway.address.port())
            };
            let opening = enter(&mut lab, protocol, host, port);
            // 上游要保留到采样之后。
            let accepting = async {
                if direct {
                    let mut stream = Wire::new(soon(site.accept()).await.unwrap().0, usize::MAX);
                    if protocol == Protocol::Http {
                        stream.until("\r\n\r\n").await;
                    }
                    (Some(stream), None)
                } else {
                    let mut session = gateway.next().await;
                    session.grant();
                    if protocol == Protocol::Http {
                        session.until("\r\n\r\n").await;
                    }
                    (None, Some(session))
                }
            };
            let ((app, opened), upstream) = tokio::join!(opening, accepting);
            let metrics = lab.entry.metrics.clone().unwrap();
            let live = sample(&metrics);
            let row = &live["tunnels"][0];
            let real = if direct { json!(HOST) } else { Value::Null };
            let [peer, peer_port, local, local_port] = &endpoints(&app);
            assert_eq!(addresses(row), [peer, peer_port, local, local_port, &real], "{protocol:?} {direct}");
            assert_eq!((&row["host"], &row["port"]), (&json!(host), &json!(port)));
            let names: Vec<_> = row.as_object().unwrap().keys().skip_while(|name| *name != "openedAt").collect();
            let real = if direct { &ADDRESSES[4..] } else { &[] };
            let expected =
                [&["openedAt", "openMs"], &ADDRESSES[..4], real, &["upBytes", "downBytes", "elapsedMs", "phase"]];
            assert_eq!(names, expected.concat());
            assert_eq!(live["recentClosed"], json!([]), "进行中的连接没有回执");

            drop((app, upstream));
            let closed = lab.event().await;
            assert_eq!(closed["tunnelID"], row["tunnelID"]);
            let total = sample(&metrics);
            assert_eq!(total["activeCount"], 0);
            assert_eq!(total["recentClosed"].to_string(), json!([receipt(row, &closed)]).to_string());
            for event in [opened, closed] {
                assert_eq!(addresses(&event), [&Value::Null; 5], "{event}");
            }
        }
    }
}

/// 双栈监听看到的是映射地址。控制台按套接字查找来源进程，写法须与系统接口一致。
#[tokio::test]
async fn a_dual_stack_listener_reports_mapped_addresses() {
    let mut gateway = Gateway::start(LONG).await;
    let lab = patient(gateway.address);
    let listening = listen("::", 0).await.unwrap();
    let port = listening.address.port();
    let (mut app, accepted) = tokio::join!(TcpStream::connect((HOST, port)), listening.socket.accept());
    let app = app.as_mut().unwrap();
    let (stream, peer) = accepted.unwrap();
    let local = Local { tcp: Tcp::new(stream), peer: peer.to_string(), check: None };
    let entry = lab.entry.clone();
    tokio::spawn(async move { socks5::serve(&entry, local).await });
    app.write_all(&request(Protocol::Socks5, "h.test", 443)).await.unwrap();
    let session = gateway.next().await;
    session.grant();
    soon(app.read_exact(&mut [0; 12])).await.unwrap();
    let live = sample(lab.entry.metrics.as_ref().unwrap());
    let mapped = [json!("::ffff:127.0.0.1"), json!(app.local_addr().unwrap().port()), json!(port), Value::Null];
    let [host, own, listener, real] = &mapped;
    assert_eq!(addresses(&live["tunnels"][0]), [host, own, host, listener, real]);
}

/// 只有一条线路的选路。`mode` 是没有命中规则时的去向，`exit` 是线路的端点，`resolver` 是本机的名称解析。
fn network(mode: &str, exit: SocketAddr, common: &Common, resolver: Resolver, notify: Option<Notify>) -> Arc<Network> {
    network_for("transparent", mode, exit, common, resolver, notify)
}

fn network_for(
    capture: &str,
    mode: &str,
    exit: SocketAddr,
    common: &Common,
    resolver: Resolver,
    notify: Option<Notify>,
) -> Arc<Network> {
    let line =
        json!({"id": "tcp", "endpointID": "exit", "kind": "tcp", "dialHost": exit.ip(), "dialPort": exit.port()});
    let profile = json!({
        "routes": [line], "endpointID": "exit", "selectedRouteID": "tcp", "routePolicy": "locked",
        "policy": {"mode": mode}, "capture": {"mode": capture},
    });
    let mut state = line;
    (state["state"], state["componentGeneration"]) = (json!("ready"), json!(1));
    let options = Options { common: common.clone(), identity: Some(identity(TOKEN)), rules_file: None, notify };
    let states = serde_json::from_value(json!([state])).unwrap();
    Network::with_resolver(serde_json::from_value(profile).unwrap(), states, options, resolver).unwrap()
}

/// 线路通知发生在 RESULT 成功后的同一次轮询内。检查本地连接时业务尚未交接。
async fn interrupted_handoff(change_network: bool) {
    let mut gateway = Gateway::start(LONG).await;
    let mut lab = patient(gateway.address);
    let entry = Arc::get_mut(&mut lab.entry).unwrap();
    let (leave, departed) = tokio::sync::oneshot::channel();
    let leave = Mutex::new(Some(leave));
    let notify = Box::new(move |_: &str, _| leave.lock().unwrap().take().unwrap().send(()).unwrap());
    // 文档专用网段不可达，自动模式转向唯一的线路；不启动后台探测。
    let resolver = Resolver::with_lookup(Duration::ZERO, |_, _| Ok(vec!["[2001:db8::1]:0".parse().unwrap()]));
    let network = network("auto", gateway.address, &entry.common, resolver, Some(notify));
    entry.egress = Egress::Network(network.clone());
    let (_app, local) = local().await;
    let origin = local.origin(metrics::Protocol::Socks5);
    let destination = Target::new("unreachable.test", 443).into();
    let opening = open(entry, origin, &destination, async {
        departed.await.unwrap();
        if change_network {
            network.network_changed(Some("metered/b".into()));
            // 应用仍然在线，只有选路所依据的网络已经失效。
            return std::future::pending().await;
        }
        Fault::aborted("应用离开")
    });
    let granting = async {
        let session = gateway.next().await;
        session.grant();
        session
    };
    let (result, session) = tokio::join!(opening, granting);
    let code = if change_network { "ERR_NETWORK_CHANGED" } else { "ABORT_ERR" };
    assert_eq!(result.err().expect("已撤销的业务仍然交接成功").code, code);
    assert_eq!(network.sample()["learned"], json!([]));
    let event = lab.event().await;
    assert_eq!((&event["kind"], &event["code"]), (&json!("tunnel.failed"), &json!(code)));
    session.cancelled().await;
    assert_eq!(gateway.connections(), 1);
}

#[tokio::test]
async fn departure_during_the_final_poll_neither_opens_nor_teaches_a_path() {
    interrupted_handoff(false).await;
}

#[tokio::test]
async fn a_network_change_during_the_final_poll_cancels_the_unclaimed_connection() {
    interrupted_handoff(true).await;
}

/// HTTP 外层刚检查完应用，正在同一次轮询内推进其中一条建链。扣住线路确认，
/// 直到应用复位确已到达，不能把缓存的 POST 交给已接通的出口。
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn http_rechecks_the_application_at_the_actual_handoff() {
    let mut gateway = Gateway::start(LONG).await;
    let mut lab = patient(gateway.address);
    let (mut app, local) = local().await;
    let witness = local.tcp.stream().as_fd().try_clone_to_owned().unwrap();
    let witness = TcpStream::from_std(witness.into()).unwrap();
    let (notify, connected) = tokio::sync::oneshot::channel();
    let (release, resume) = std::sync::mpsc::channel();
    let gate = Mutex::new(Some((notify, resume)));
    let notify = Box::new(move |_: &str, _| {
        let (notify, resume) = gate.lock().unwrap().take().unwrap();
        // 只扣住本次 HTTP 轮询；同一运行时的 I/O 驱动仍要能通知观察套接字复位。
        tokio::task::block_in_place(|| {
            notify.send(()).unwrap();
            resume.recv_timeout(LONG).expect("未等到复位");
        });
    });
    let resolver = Resolver::with_lookup(Duration::ZERO, |_, _| Ok(vec!["[2001:db8::1]:0".parse().unwrap()]));
    let network = network("auto", gateway.address, &lab.entry.common, resolver, Some(notify));
    Arc::get_mut(&mut lab.entry).unwrap().egress = Egress::Network(network.clone());
    let serving = tokio::spawn(http::serve(lab.entry.clone(), local));
    app.write_all(b"POST http://unreachable.test/ HTTP/1.1\r\nHost: h\r\nContent-Length: 4\r\n\r\nonce").await.unwrap();
    let session = gateway.next().await;
    session.grant();
    soon(connected).await.unwrap();
    sock::reset(app, false);
    // 不取走套接字错误，让入口决定交接结果。
    soon(sock::broken(&witness)).await;
    drop(witness);
    release.send(()).unwrap();
    soon(serving).await.unwrap();
    let event = lab.event().await;
    assert_eq!((&event["kind"], &event["code"]), (&json!("tunnel.failed"), &json!("ABORT_ERR")));
    assert!(soon(session.tunnel.read()).await.is_err(), "应用复位后仍提交了请求");
    assert_eq!(network.sample()["learned"], json!([]));
    let total = sample(lab.entry.metrics.as_ref().unwrap());
    assert_eq!([&total["activeCount"], &total["upBytes"], &total["downBytes"]], [0, 0, 0]);
    assert_eq!(total["recentClosed"], json!([]));
    assert_eq!(gateway.connections(), 1);
}

/// 同一轮询里先收到 RESULT，应用带着早到数据复位，不能发布成功、转发或学习。
async fn reset_during_confirmation(protocol: Protocol) {
    let mut gateway = Gateway::start(LONG).await;
    let mut lab = patient(gateway.address);
    let (mut app, local) = local().await;
    let target = Target::new("unreachable.test", 443);
    let mut input = if protocol == Protocol::Http {
        b"POST http://unreachable.test/ HTTP/1.1\r\nHost: h\r\nContent-Length: 4\r\n\r\n".to_vec()
    } else {
        request(protocol, &target.host, target.port)
    };
    input.extend_from_slice(b"once");
    app.write_all(&input).await.unwrap();
    let reset = reset::reset_now(app, local.tcp.stream());
    let notify = Box::new(move |_: &str, _| reset());
    let resolver = Resolver::with_lookup(Duration::ZERO, |_, _| Ok(vec!["[2001:db8::1]:0".parse().unwrap()]));
    let network = network("auto", gateway.address, &lab.entry.common, resolver, Some(notify));
    let entry = Arc::get_mut(&mut lab.entry).unwrap();
    entry.egress = Egress::Network(network.clone());
    entry.target = (protocol == Protocol::Tcp).then_some(target.clone());
    let entry = lab.entry.clone();
    let serving = tokio::spawn(async move {
        match protocol {
            Protocol::Tcp => fixed::serve(&entry, local, &target).await,
            Protocol::Socks5 => socks5::serve(&entry, local).await,
            Protocol::Connect | Protocol::Http => http::serve(entry, local).await,
        }
    });
    let session = gateway.next().await;
    session.grant();
    soon(serving).await.unwrap();
    let event = lab.event().await;
    assert_eq!((&event["kind"], &event["code"]), (&json!("tunnel.failed"), &json!("ABORT_ERR")), "{protocol:?}");
    assert!(soon(session.tunnel.read()).await.is_err(), "应用复位后仍交付了早到数据");
    assert_eq!(network.sample()["learned"], json!([]));
    let total = sample(lab.entry.metrics.as_ref().unwrap());
    assert_eq!([&total["activeCount"], &total["upBytes"], &total["downBytes"]], [0, 0, 0]);
    assert_eq!(total["recentClosed"], json!([]));
    assert_eq!(gateway.connections(), 1);
}

#[tokio::test]
async fn fixed_tcp_checks_the_socket_before_handoff() {
    reset_during_confirmation(Protocol::Tcp).await;
}

#[tokio::test]
async fn socks_checks_the_socket_before_handoff() {
    reset_during_confirmation(Protocol::Socks5).await;
}

#[tokio::test]
async fn connect_checks_the_socket_before_handoff() {
    reset_during_confirmation(Protocol::Connect).await;
}

#[tokio::test]
async fn http_checks_the_socket_before_handoff() {
    reset_during_confirmation(Protocol::Http).await;
}

/// AUTH 已成功、OPEN 尚未发送时复位，同样不能等待异步错误通知。
#[tokio::test]
async fn a_reset_during_authentication_cannot_submit_the_target() {
    use wataru_base::{Abort, clock::Tick, config::Token};
    use wataru_client::checks::Progress;
    use wataru_tls::ServerTls;
    use wataru_tunnel::{handshake::admit, open::stage};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let lab = patient(listener.local_addr().unwrap());
    let (app, mut local) = local().await;
    let (peer, entry) = local.origin(metrics::Protocol::Connect).ends.unwrap();
    let reset = reset::reset_now(app, local.tcp.stream());
    let report = move |progress| {
        if progress == Progress::Stage(stage::OPEN) {
            reset();
        }
    };
    let _registration = lab.checks.register(peer, entry, &Abort::new(), Tick::now() + LONG, report);
    local.check = Some(lab.checks.claim(peer, entry).unwrap());
    let origin = local.origin(metrics::Protocol::Connect);
    let target = Target::new("held.test", 443).into();
    let opening = open(&lab.entry, origin, &target, local.gone());
    let exit = async {
        let read = |file| std::fs::read(format!("{FIXTURES}/{file}")).unwrap();
        let tls = ServerTls::new(&read("tls-server.pem"), &read("tls-server-key.pem")).unwrap();
        let (tls, _) = tls.accept(listener.accept().await.unwrap().0).await.unwrap();
        let tunnel = admit(tls, &Token::parse(TOKEN).unwrap(), LONG, LONG).await.unwrap();
        tunnel.read().await
    };
    let (result, first) = soon(async { tokio::join!(opening, exit) }).await;
    assert_eq!(result.err().unwrap().code, "ABORT_ERR");
    assert!(first.is_err(), "应用复位后仍发出 OPEN: {first:?}");
}

/// 交给代理的名称只由出口解析。本机哪怕多查一次，用户访问的域名就会泄漏给当地的解析器。
#[tokio::test]
async fn proxied_names_are_never_looked_up_locally() {
    let mut gateway = Gateway::start(LONG).await;
    let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = site.local_addr().unwrap().port();
    for protocol in [Protocol::Tcp, Protocol::Socks5, Protocol::Connect, Protocol::Http] {
        for mode in ["proxy", "direct"] {
            let direct = mode == "direct";
            // 固定目标总是经过出口。
            if direct && protocol == Protocol::Tcp {
                continue;
            }
            let mut lab = patient(gateway.address);
            let asked = Arc::new(Mutex::new(Vec::new()));
            let log = asked.clone();
            let resolver = Resolver::with_lookup(Duration::ZERO, move |host, _| {
                log.lock().unwrap().push(host.to_owned());
                Ok(vec!["127.0.0.1:0".parse().unwrap()])
            });
            let entry = Arc::get_mut(&mut lab.entry).unwrap();
            entry.egress = Egress::Network(network(mode, gateway.address, &entry.common, resolver, None));
            let opening = enter(&mut lab, protocol, "h.test", port);
            let accepting = async {
                if direct {
                    return (Some(soon(site.accept()).await.unwrap()), None);
                }
                let session = gateway.next().await;
                session.grant();
                assert_eq!(session.target, Target::new("h.test", port));
                (None, Some(session))
            };
            let (_, _upstream) = tokio::join!(opening, accepting);
            // 直连由本机解析，作为记录确实有效的对照。
            let expected: &[&str] = if direct { &["h.test"] } else { &[] };
            assert_eq!(*asked.lock().unwrap(), expected, "{protocol:?} {mode}");
        }
    }
}

/// 系统扩展经本机桥接入的一侧。
struct Extension {
    metrics: Arc<Metrics>,
    supervisor: ipc::Sender,
    messages: ipc::Receiver,
    bridge: Value,
}

impl Extension {
    /// `mode` 是没有命中规则时的去向，`exit` 是唯一一条线路的端点。
    async fn start(capture: &str, mode: &str, exit: SocketAddr) -> Self {
        let ((supervisor, messages), peer) = ipc::pair().unwrap();
        let (sender, inbox) = ipc::adopt(peer).unwrap();
        let desktop = Desktop::new(sender);
        let common =
            Common { host: HOST.into(), port: 0, connect: LONG, heartbeat: LONG, stall: LONG, max_connections: 0 };
        let network = network_for(capture, mode, exit, &common, Resolver::new(Duration::ZERO), None);
        tokio::spawn(desktop.clone().listen(inbox, Some(network.clone()), exit, false));
        let metrics = desktop.metrics.clone();
        let bridge = bridge::start(&common, network, desktop, 0, &BridgeIdentity::create()).await.unwrap();
        Self { metrics, supervisor, messages, bridge }
    }

    async fn request(&self, request: Value) -> TlsStream<TcpStream> {
        let decode = |key: &str| STANDARD.decode(self.bridge[key].as_str().unwrap()).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from(decode("certificate"))).unwrap();
        let mut config = ClientConfig::builder_with_provider(Arc::new(default_provider()))
            .with_protocol_versions(&[&TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![b"wataru/local-1".to_vec()];
        let port = self.bridge["bridgePort"].as_u64().unwrap() as u16;
        let stream = TcpStream::connect((HOST, port)).await.unwrap();
        let connecting = TlsConnector::from(Arc::new(config)).connect(HOST.try_into().unwrap(), stream);
        let mut tls = soon(connecting).await.unwrap();
        tls.write_all(&decode("token")).await.unwrap();
        assert_eq!(soon(tls.read_u8()).await.unwrap(), 0, "令牌没有得到确认");
        tls.write_all(format!("{request}\n").as_bytes()).await.unwrap();
        tls
    }

    /// 发出一个请求，等到内核确认接管。
    async fn open(&self, request: Value) -> TlsStream<TcpStream> {
        let mut tls = self.request(request).await;
        let mut answer = [0; 12];
        soon(tls.read_exact(&mut answer)).await.unwrap();
        assert_eq!(&answer, b"{\"ok\":true}\n");
        tls
    }

    async fn event(&mut self) -> Value {
        soon(self.messages.recv::<Value>()).await.unwrap()["event"].take()
    }
}

/// 先接通出口，扣住监管者的外层采样，尚未向扩展确认。
async fn pending_ip() -> (Extension, TlsStream<TcpStream>, wataru_tunnel::Tunnel, Value) {
    use wataru_base::config::Token;
    use wataru_tls::ServerTls;
    use wataru_tunnel::{handshake::admit, packet::Request};

    let listener = listen(HOST, 0).await.unwrap();
    let mut extension = Extension::start("tun", "proxy", listener.address).await;
    let ip = extension.request(json!({"kind": "ip"})).await;
    let read = |file| std::fs::read(format!("{FIXTURES}/{file}")).unwrap();
    let server = ServerTls::new(&read("tls-server.pem"), &read("tls-server-key.pem")).unwrap();
    let (tls, _) = server.accept(soon(listener.socket.accept()).await.unwrap().0).await.unwrap();
    let tunnel = admit(tls, &Token::parse(TOKEN).unwrap(), LONG, LONG).await.unwrap();
    assert_eq!(soon(Request::read(&tunnel)).await.unwrap(), Request::Ip { mtu: 1280 });
    tunnel.push(&[0, 2, 5, 0][..]).unwrap();
    let refresh = soon(extension.messages.recv::<Value>()).await.unwrap();
    assert_eq!(refresh["type"], "refreshOutside");
    (extension, ip, tunnel, refresh["id"].clone())
}

#[tokio::test]
async fn ip_end_before_confirmation_refuses_the_bridge_without_waiting_for_outside() {
    let (mut extension, mut ip, tunnel, _) = pending_ip().await;
    tunnel.finish();
    let event = extension.event().await;
    assert_eq!((&event["kind"], &event["code"]), (&json!("tunnel.failed"), &json!("ERR_TUNNEL_CLOSED")));
    assert_eq!(soon(tunnel.read()).await.unwrap(), None, "没有收到反向 END");
    soon(tunnel.closed()).await.unwrap();
    let mut routes = extension.request(json!({"kind": "routes"})).await;
    for channel in [&mut ip, &mut routes] {
        let mut response = Vec::new();
        soon(channel.read_to_end(&mut response)).await.unwrap();
        let refused = serde_json::from_slice::<Value>(&response).unwrap();
        assert_eq!(refused, json!({"ok": false, "code": "ERR_TUNNEL_CLOSED"}));
    }
    let metrics = sample(&extension.metrics);
    assert_eq!(metrics["activeCount"], 0);
    assert_eq!(metrics["recentClosed"], json!([]));
}

#[tokio::test]
async fn ip_end_after_confirmation_delivers_the_final_packet_before_closing() {
    use std::io::ErrorKind;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let (mut extension, mut ip, tunnel, id) = pending_ip().await;
    extension.supervisor.send(&json!({"type": "outside", "id": id, "states": []}));
    let mut response = String::new();
    soon(BufReader::new(&mut ip).read_line(&mut response)).await.unwrap();
    let plan = serde_json::from_str::<Value>(&response).unwrap();
    assert_eq!((&plan["ok"], &plan["mtu"]), (&json!(true), &json!(1280)));
    let mut routes = extension.open(json!({"kind": "routes"})).await;
    let mut update = String::new();
    soon(BufReader::new(&mut routes).read_line(&mut update)).await.unwrap();
    assert_eq!(serde_json::from_str::<Value>(&update).unwrap(), plan);
    assert_eq!(extension.event().await["kind"], "tunnel.opened");
    let mut packet = vec![0; 22];
    packet[..6].copy_from_slice(&[0, 20, 0x45, 0, 0, 20]);
    tunnel.push(packet.clone()).unwrap();
    tunnel.finish();
    // 扣住扩展的数据读取，直到出口已释放。此时订阅断开会触发 PacketTunnelProvider
    // 撤销同代 IP 通道，即使包已经到达本机套接字也无法交付。
    assert_eq!(soon(tunnel.read()).await.unwrap(), None);
    soon(tunnel.closed()).await.unwrap();
    tokio::time::pause();
    let disconnected = tokio::time::timeout(LONG / 2, routes.read_u8()).await;
    tokio::time::resume();
    if let Ok(result) = disconnected {
        drop(ip);
        panic!("IP 尾包尚未交付，路由订阅已中断或仍在推送: {result:?}");
    }
    let mut received = Vec::new();
    soon(ip.read_to_end(&mut received)).await.unwrap();
    assert_eq!(received, packet);
    assert_eq!(sample(&extension.metrics)["activeCount"], 1);
    ip.shutdown().await.unwrap();
    let closed = soon(routes.read_u8()).await.unwrap_err();
    assert!(matches!(closed.kind(), ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset), "{closed}");
    assert_eq!(extension.event().await["kind"], "tunnel.closed");
    let metrics = sample(&extension.metrics);
    assert_eq!((&metrics["activeCount"], &metrics["downBytes"]), (&json!(0), &json!(20)));
    assert_eq!((&metrics["upBytes"], &metrics["recentClosed"][0]["downBytes"]), (&json!(0), &json!(20)));
}

/// 桥上看到的是扩展自己的连接，不是应用的，拿它的端口会查到错误的来源进程。数据报会话两样都不给出。
#[tokio::test]
async fn flows_from_the_extension_carry_no_socket_of_their_own() {
    let mut gateway = Gateway::start(LONG).await;
    let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let datagrams = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let (tcp, udp) = (site.local_addr().unwrap().port(), datagrams.local_addr().unwrap().port());
    let exit = gateway.address;
    for (mode, request, protocol, real) in [
        ("direct", json!({"kind": "tcp", "host": HOST, "port": tcp, "domain": "h.test"}), "TCP", json!(HOST)),
        ("direct", json!({"kind": "udp", "host": HOST, "port": udp}), "UDP", Value::Null),
        // 端口与出口相同，也不能把出口当作目标。
        ("proxy", json!({"kind": "tcp", "host": "192.0.2.1", "port": exit.port()}), "TCP", Value::Null),
    ] {
        let mut extension = Extension::start("transparent", mode, exit).await;
        let granting = async {
            if mode == "proxy" {
                let session = gateway.next().await;
                session.grant();
                return Some(session);
            }
            None
        };
        let (tls, session) = tokio::join!(extension.open(request.clone()), granting);
        let live = sample(&extension.metrics);
        let row = &live["tunnels"][0];
        assert_eq!((&row["protocol"], &row["capture"]), (&json!(protocol), &json!("transparent")), "{request}");
        let nothing = &Value::Null;
        assert_eq!(addresses(row), [nothing, nothing, nothing, nothing, &real], "{request}");
        drop((tls, session));
        let events = [extension.event().await, extension.event().await];
        assert_eq!(sample(&extension.metrics)["recentClosed"], json!([receipt(row, &events[1])]));
        for event in events {
            assert_eq!(addresses(&event), [nothing; 5], "{event}");
        }
    }
}
