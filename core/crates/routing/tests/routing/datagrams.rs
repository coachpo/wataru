//! UDP 与 IP 会话的去向，以及切网后的回收。

use crate::support::*;
use bytes::Bytes;
use serde_json::json;
use tokio::net::UdpSocket;
use wataru_base::{Abort, Fault, Result};
use wataru_routing::{Datagrams, Destination, Path, Purpose, Router, Watch};
use wataru_tunnel::{
    Tunnel,
    packet::{Capabilities, Framer, Request, payloads},
};

use std::sync::{Arc, OnceLock, Weak};

const IP: Request = Request::Ip { mtu: 1280 };

fn ip_session() -> Destination {
    Destination { capture: Some("tun"), ..target("10.77.0.1", 0) }
}

async fn udp(network: &Arc<Router>, destination: &Destination, watch: &Recorder) -> Result<Datagrams> {
    let request = Request::Udp(destination.target.clone());
    soon(network.datagrams(&request, destination, &Abort::new(), watch)).await
}

async fn ip(network: &Arc<Router>) -> Result<Datagrams> {
    soon(network.datagrams(&IP, &ip_session(), &Abort::new(), &Recorder::default())).await
}

fn session(datagrams: Datagrams) -> Tunnel {
    let Datagrams::Session { tunnel, .. } = datagrams else { panic!("应当经过出口") };
    tunnel
}

/// 发出一个报文并等到它从出口送回。
async fn echoes(tunnel: &Tunnel, packet: &[u8]) -> bool {
    let framed = [&(packet.len() as u16).to_be_bytes()[..], packet].concat();
    if tunnel.write(framed).await.is_err() {
        return false;
    }
    let mut framer = Framer::udp();
    loop {
        let Ok(Some(chunk)) = soon(tunnel.read()).await else { return false };
        if let Some(echo) = payloads(framer.accept(chunk).unwrap()).next() {
            return echo == Bytes::copy_from_slice(packet);
        }
    }
}

/// 同一目标由不同应用访问时走不同的路。指定线路故障后不能改走另一条，也不能改为直连。
#[tokio::test]
async fn the_application_decides_where_a_datagram_goes() {
    let (first, second, names) = (Exit::start("first").await, Exit::start("second").await, Names::default());
    let site = UdpSocket::bind((LOCAL, 0)).await.unwrap();
    let port = site.local_addr().unwrap().port();
    let rule = json!({"id": "named", "type": "app", "value": "org.test.proxy", "action": "proxy", "routeID": "second"});
    let network = network(
        &[line("first", "tcp", first.port), line("second", "tcp", second.port)],
        &names,
        json!({"capture": {"mode": "transparent"}, "policy": {"mode": "direct", "rules": [rule]}}),
    );
    let watch = Recorder::default();
    let local = from_app("org.test.local", "github.com", port);
    let Datagrams::Direct { socket, .. } = udp(&network, &local, &watch).await.unwrap() else { panic!("应当直连") };
    socket.send(b"direct").await.unwrap();
    let mut buffer = [0; 16];
    let (length, _) = soon(site.recv_from(&mut buffer)).await.unwrap();
    assert_eq!(&buffer[..length], b"direct");
    let expected = json!({"action": "direct", "reason": "全局直连", "app": "org.test.local", "capture": "transparent"});
    assert_eq!((watch.path(), names.asked()), (expected, vec!["github.com".to_owned()]));

    let proxied = from_app("org.test.proxy", "github.com", port);
    let tunnel = session(udp(&network, &proxied, &watch).await.unwrap());
    assert!(echoes(&tunnel, b"proxied").await);
    assert_eq!(
        watch.path(),
        json!({
            "action": "proxy", "reason": "用户规则 1 · app org.test.proxy", "ruleID": "named", "endpointID": "exit",
            "routeID": "second", "componentGeneration": 1, "app": "org.test.proxy", "capture": "transparent",
        })
    );
    assert_eq!(second.business(), [Seen::Udp(format!("github.com:{port}"))]);
    second.stop().await;
    assert_eq!(udp(&network, &proxied, &watch).await.err().unwrap().code(), "ECONNREFUSED");
    let stream = open(&network, &proxied, Purpose::Business, &watch).await;
    assert_eq!(stream.err().unwrap().code(), "ECONNREFUSED");
    assert!(first.business().is_empty());
    assert_eq!(names.asked().len(), 1);
}

/// UDP 没有可以判断目标是否可达的握手，自动模式不为试探重发，直接使用系统给出的地址。
#[tokio::test]
async fn undecided_datagrams_stay_direct() {
    let (exit, names) = (Exit::start("exit").await, Names::default());
    let network = network(&[line("plain", "tcp", exit.port)], &names, json!({"policy": {"mode": "auto"}}));
    let watch = Recorder::default();
    let destination = Destination { ip: Some(LOCAL.into()), ..from_app("a", "unreachable.test", 9) };
    let Datagrams::Direct { socket, .. } = udp(&network, &destination, &watch).await.unwrap() else {
        panic!("应当直连")
    };
    assert_eq!(socket.peer_addr().unwrap().to_string(), "127.0.0.1:9");
    assert_eq!((&watch.path()["action"], watch.stages()), (&json!("direct"), vec!["DIRECT"]));
    let missing = udp(&network, &from_app("a", "missing.test", 9), &watch).await.err().unwrap();
    assert_eq!(missing.code(), "ERR_TARGET_DNS");
    assert!(exit.business().is_empty());
}

/// IP 包在接管之前已经按规则筛选过，不再看分流模式。
#[tokio::test]
async fn ip_sessions_always_leave_through_the_exit() {
    let (exit, names) = (Exit::start("exit").await, Names::default());
    let network = network(&[line("plain", "tcp", exit.port)], &names, json!({"policy": {"mode": "direct"}}));
    let watch = Recorder::default();
    let opened = soon(network.datagrams(&IP, &ip_session(), &Abort::new(), &watch)).await.unwrap();
    let Datagrams::Session { grant, .. } = &opened else { panic!("应当经过出口") };
    assert_eq!((grant.mtu, exit.business()), (1280, vec![Seen::Ip(1280)]));
    assert_eq!(
        watch.path(),
        json!({
            "action": "proxy", "reason": "系统 IP 路由", "endpointID": "exit", "routeID": "plain",
            "componentGeneration": 1, "capture": "tun",
        })
    );
    assert_eq!(watch.stages(), ["TCP/TLS", "AUTH", "OPEN/RESULT"]);
    drop(opened);
    exit.drained().await;
}

/// 出口明确说明不具备能力时改用另一条线路，已知不具备的排在最后。
#[tokio::test]
async fn lines_without_the_feature_give_way() {
    let (plain, full, names) = (Exit::start("plain").await, Exit::start("full").await, Names::default());
    plain.set(|behaviour| behaviour.capabilities = Capabilities::default());
    let lines = [line("plain", "tcp", plain.port), line("full", "tcp", full.port)];
    let network = network(&lines, &names, json!({}));
    let destination = target("a.test", 7);
    let watch = Recorder::default();
    for _ in 0..2 {
        session(udp(&network, &destination, &watch).await.unwrap());
        session(ip(&network).await.unwrap());
    }
    // 第一次会话之后，成功的线路就是当前线路。
    assert_eq!(plain.business(), [Seen::Udp("a.test:7".into())]);
    assert_eq!(full.business().len(), 4);
    let sampled = sample(&network, "full");
    assert_eq!((&sampled["udp"], &sampled["ip"], &sampled["healthy"]), (&json!(true), &json!(true), &json!(true)));
    // 缺少能力不是线路故障。
    assert!(sample(&network, "plain").get("healthy").is_none());

    full.set(|behaviour| behaviour.capabilities = Capabilities::default());
    let fault = udp(&network, &destination, &watch).await.err().unwrap();
    assert_eq!((fault.code(), fault.stage.as_deref()), ("ERR_TUNNEL_CAPABILITY", Some("OPEN/RESULT")));
}

/// 路径刚确定时切网，不能拿着旧决策在新网络上解析、拨号或交接。
#[tokio::test]
async fn a_network_change_at_path_selection_invalidates_direct_and_proxied_datagrams() {
    struct Change<'a>(&'a Arc<Router>);
    impl Watch for Change<'_> {
        fn stage(&self, _: &'static str) {}

        fn path(&self, path: Path) {
            if path.route_id.is_none() {
                self.0.network_changed(Some("wired/two".into()));
            }
        }
    }

    let (exit, names) = (Exit::start("exit").await, Names::default());
    let destination = target("a.test", 53);
    let udp = Request::Udp(destination.target.clone());
    for (mode, request) in [("proxy", &udp), ("proxy", &IP), ("direct", &udp)] {
        let network = network(&[line("plain", "tcp", exit.port)], &names, json!({"policy": {"mode": mode}}));
        let signal = Abort::new();
        let result = soon(network.datagrams(request, &destination, &signal, &Change(&network))).await;
        assert_eq!(result.err().expect("切网后仍交接了会话").code(), "ERR_NETWORK_CHANGED");
        assert!(!signal.is_aborted());
        assert!(names.asked().is_empty() && exit.business().is_empty());
    }
}

/// 会话还要承载之后的新报文。新网络锁定另一条线路时必须结束，仍然允许时保留。
#[tokio::test]
async fn sessions_follow_the_lock_of_the_new_network() {
    let (standby, names) = (Exit::start("standby").await, Names::default());
    let lines = [line("main", "uu", 1), line("standby", "tcp", standby.port)];
    let network = network(&lines, &names, json!({"routePolicies": {"metered": "locked"}}));
    network.update(vec![lines[0].status(json!({"state": "failed"}))]);
    let watch = Recorder::default();
    let datagram = session(udp(&network, &target("a.test", 7), &watch).await.unwrap());
    let packets = session(ip(&network).await.unwrap());
    let ready = open(&network, &target("a.test", 80), Purpose::Business, &watch).await.unwrap();
    let stream = ready.hand_over().unwrap();
    network.network_changed(Some("wired/next".into()));
    network.update(vec![lines[1].status(json!({"outside": ["192.0.2.1"]}))]);
    assert!(echoes(&datagram, b"still here").await);
    network.network_changed(Some("metered/next".into()));
    // 不让出线程。必须在切网返回前撤销，立即切回也不能再接收新报文。
    for tunnel in [&datagram, &packets] {
        assert_eq!(tunnel.failure().expect("切网未同步撤销会话").code(), "ERR_NETWORK_CHANGED");
    }
    network.network_changed(Some("wired/next".into()));
    for tunnel in [datagram, packets] {
        assert_eq!(tunnel.write(&b"\x00\x00"[..]).await.unwrap_err().code(), "ERR_NETWORK_CHANGED");
        let fault = soon(tunnel.closed()).await.unwrap_err();
        assert_eq!((fault.code(), fault.to_string()), ("ERR_NETWORK_CHANGED", "网络环境已变更，请新建连接".into()));
    }
    network.network_changed(Some("metered/next".into()));
    // 已交接的 TCP 不迁移也不中断。
    assert_eq!(soon(exchange(&stream, "tcp")).await.as_deref(), Ok("standby"));
    assert_eq!(ip(&network).await.err().unwrap().code(), "ERR_ROUTE_UNAVAILABLE");
    standby.drained().await;
}

/// 刚交接、尚未从 datagrams 返回时，线路可用通知里就可能发生连续两次切网。
#[tokio::test]
async fn a_lock_during_handover_cannot_be_missed_even_if_it_is_lifted_immediately() {
    let standby = Exit::start("standby").await;
    let lines = [line("main", "uu", 1), line("standby", "tcp", standby.port)];
    let owner = Arc::new(OnceLock::<Weak<Router>>::new());
    let change = owner.clone();
    let notify = Arc::new(move |_: &str, _: u16| {
        let network = change.get().unwrap().upgrade().unwrap();
        network.network_changed(Some("metered/locked".into()));
        network.network_changed(Some("wifi/one".into()));
    });
    let options = json!({"routePolicies": {"metered": "locked"}});
    let network = network_with(&lines, &Names::default(), options, Some(notify));
    owner.set(Arc::downgrade(&network)).unwrap();
    network.update(vec![lines[0].status(json!({"state": "failed"}))]);
    let fault = ip(&network).await.err().expect("交接时遗漏了线路锁定");
    assert_eq!(fault.code(), "ERR_NETWORK_CHANGED");
    standby.drained().await;
}

/// 切网只撤销建链；仍然允许的会话继续听从原调用方，而不是旧网络的信号。
#[tokio::test]
async fn permitted_sessions_remain_cancellable_by_their_caller() {
    let exit = Exit::start("selected").await;
    let lines = [line("selected", "tcp", exit.port)];
    let options = json!({"routePolicies": {"metered": "locked"}});
    let network = network(&lines, &Names::default(), options);
    let signal = Abort::new();
    let destination = target("a.test", 7);
    let request = Request::Udp(destination.target.clone());
    let opened = soon(network.datagrams(&request, &destination, &signal, &Recorder::default())).await.unwrap();
    let tunnel = session(opened);
    network.network_changed(Some("metered/next".into()));
    assert!(echoes(&tunnel, b"still here").await);
    let reason = Fault::aborted("调用方已离开");
    signal.abort(reason.clone());
    assert_eq!(soon(tunnel.closed()).await, Err(reason));
    exit.drained().await;
}

/// 建链途中离开，出口立即释放名额，不等建链超时。
#[tokio::test]
async fn abandoned_sessions_are_released_at_the_exit() {
    let (exit, names) = (Exit::start("exit").await, Names::default());
    exit.hold(Step::Request);
    let network = network(&[line("plain", "tcp", exit.port)], &names, json!({}));
    let destination = target("a.test", 7);
    let (signal, watch, request) = (Abort::new(), Recorder::default(), Request::Udp(destination.target.clone()));
    tokio::select! {
        _ = network.datagrams(&request, &destination, &signal, &watch) => panic!("出口没有应答"),
        () = exit.received(Seen::Udp("a.test:7".into())) => {}
    }
    exit.drained().await;
}
