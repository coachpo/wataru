//! 主动探测的时机、结论与让位。

use crate::support::*;
use serde_json::json;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use wataru_base::{Abort, addr::parse_authority, clock::Tick};
use wataru_routing::{Destination, Notify, Purpose};
use wataru_tunnel::packet::{Capabilities, Request};

/// 收到的线路接通通知。
type Notices = Arc<Mutex<Vec<(String, u16)>>>;

fn notices() -> (Notices, Notify) {
    let connected = Notices::default();
    let log = connected.clone();
    (connected, Arc::new(move |route: &str, port| log.lock().unwrap().push((route.to_owned(), port))))
}

/// 探测完成认证并取得能力，不访问任何目标。
#[tokio::test]
async fn a_probe_reports_authentication_and_capabilities() {
    let (exit, names) = (Exit::start("exit").await, Names::default());
    exit.set(|behaviour| behaviour.capabilities = Capabilities { udp: true, ip: false });
    let (connected, notify) = notices();
    let network = network_with(&[line("plain", "tcp", exit.port)], &names, json!({}), Some(notify));
    // 监听之前不访问出口。
    assert_eq!(exit.probes(), 0);
    bind(&network);
    let mut route = settled(&network, "plain", healthy).await;
    let at = route["checkedAt"].take();
    assert!(at.as_str().is_some_and(|at| at.len() == 24 && at.ends_with('Z')), "{at}");
    assert!(route["latencyMs"].take().as_u64().is_some());
    assert_eq!(
        route,
        json!({
            "id": "plain", "endpointID": "exit", "kind": "tcp", "generation": 1, "state": "ready",
            "udp": true, "ip": false, "checkedAt": null, "healthy": true, "stage": "AUTH", "latencyMs": null,
        })
    );
    assert_eq!(*connected.lock().unwrap(), [("plain".to_owned(), exit.port)]);
    assert!(exit.business().is_empty());
}

#[tokio::test]
async fn failed_probes_name_the_step_that_failed() {
    let normal = ("tls-server.pem", [9; 32]);
    for (certificate, token, hold, code, stage) in [
        (normal.0, [1; 32], None, "ERR_TUNNEL_AUTH", "AUTH"),
        ("tls-expired-server.pem", normal.1, None, "CERT_HAS_EXPIRED", "TCP/TLS"),
        (normal.0, normal.1, Some(Step::Accept), "ETIMEDOUT", "TCP/TLS"),
        // 已经通过认证却始终没有应答，同样说明线路不可用。
        (normal.0, normal.1, Some(Step::Request), "ETIMEDOUT", "TCP/TLS"),
    ] {
        let (exit, names) = (Exit::with("exit", certificate, token, 0).await, Names::default());
        exit.hold(hold);
        let limit = if code == "ETIMEDOUT" { 400 } else { 20_000 };
        let network = network(&[line("plain", "tcp", exit.port)], &names, json!({"connectMs": limit}));
        bind(&network);
        let route = settled(&network, "plain", |route| route.get("healthy").is_some()).await;
        assert_eq!((&route["healthy"], &route["code"]), (&json!(false), &json!(code)));
        assert_eq!(route["stage"], stage, "{code} {hold:?}");
    }
    let (closed, names) = (Closed::new(), Names::default());
    let network = network(&[line("plain", "tcp", closed.port)], &names, json!({}));
    bind(&network);
    let route = settled(&network, "plain", |route| route.get("healthy").is_some()).await;
    assert_eq!((&route["code"], &route["stage"]), (&json!("ECONNREFUSED"), &json!("TCP/TLS")));
}

/// 探测与业务都已提交 OPEN，但只有业务可能访问了目标。探测中断要更新健康和新连接的次序。
#[tokio::test]
async fn a_reset_before_the_probe_result_overrides_a_previous_success() {
    let (main, backup, names) = (Exit::start("main").await, Exit::start("backup").await, Names::default());
    let relay = Relay::start(&main).await;
    let lines = [line("main", "uu", relay.port), line("backup", "tcp", backup.port)];
    let network = network(&lines, &names, json!({"routePolicy": "preferUU"}));
    let destination = target("a.test", 80);
    assert_eq!(post(&network, &destination, "before").await.0.as_deref(), Ok("main"));
    assert!(healthy(&sample(&network, "main")));

    main.set(|behaviour| behaviour.hold_probes = true);
    bind(&network);
    main.probed(1).await;
    relay.cut();
    // 同一出口的下一条线路完成探测时，第一条的结果一定已经处理。
    settled(&network, "backup", healthy).await;
    let route = sample(&network, "main");
    assert_eq!((&route["healthy"], &route["code"]), (&json!(false), &json!("ECONNRESET")));
    assert_eq!(route["stage"], "TCP/TLS");
    assert_eq!(post(&network, &destination, "after").await.0.as_deref(), Ok("backup"));
    assert_eq!(main.opened(), ["a.test:80"]);
}

/// 协议错误会使探测失败，但不是外层连接故障，不能据此改变线路偏好。
#[tokio::test]
async fn a_malformed_probe_result_is_reported_without_demoting_the_line() {
    let (main, backup, names) = (Exit::start("main").await, Exit::start("backup").await, Names::default());
    let lines = [line("main", "uu", main.port), line("backup", "tcp", backup.port)];
    let network = network(&lines, &names, json!({"routePolicy": "preferUU"}));
    main.set(|behaviour| behaviour.probe_result = Some([0, 4, 0, 0])); // 未定义的能力位
    bind(&network);
    settled(&network, "backup", healthy).await;
    let route = sample(&network, "main");
    assert_eq!((&route["healthy"], &route["code"]), (&json!(false), &json!("ERR_PACKET_PROTOCOL")));
    assert_eq!(route["stage"], "TCP/TLS");
    assert!(main.business().is_empty());
    assert_eq!(post(&network, &target("a.test", 80), "once").await.0.as_deref(), Ok("main"));
}

/// 没有探测过的线路，由第一次成功的业务证明它已接通。认证没有通过时两种途径都不得上报。
#[tokio::test]
async fn only_an_authenticated_connection_is_reported() {
    let (exit, refusing, names) =
        (Exit::start("exit").await, Exit::with("refusing", "tls-server.pem", [1; 32], 0).await, Names::default());
    let (connected, notify) = notices();
    let network = network_with(&[line("plain", "tcp", exit.port)], &names, json!({}), Some(notify));
    assert_eq!(post(&network, &target("a.test", 80), "tcp").await.0.as_deref(), Ok("exit"));
    assert_eq!(exit.probes(), 0);
    assert_eq!(*connected.lock().unwrap(), [("plain".to_owned(), exit.port)]);

    let (connected, notify) = notices();
    let network = network_with(&[line("refusing", "tcp", refusing.port)], &names, json!({}), Some(notify));
    assert!(post(&network, &target("a.test", 80), "tcp").await.0.unwrap_err().is("ERR_TUNNEL_AUTH"));
    bind(&network);
    settled(&network, "refusing", |route| route["code"] == "ERR_TUNNEL_AUTH").await;
    assert!(connected.lock().unwrap().is_empty());
}

/// 本地无法编码 OPEN，不能把刚接通过的线路记成故障，也不能尝试备用线路。
#[tokio::test]
async fn invalid_opens_preserve_line_health_without_dialing() {
    let (main, backup) = (Exit::start("main").await, Exit::start("backup").await);
    let lines = [line("main", "uu", main.port), line("backup", "tcp", backup.port)];
    let network = network(&lines, &Names::default(), json!({"routePolicy": "preferUU"}));
    assert_eq!(post(&network, &target("a.test", 80), "before").await.0.as_deref(), Ok("main"));
    main.forget();
    let before = network.sample();
    assert!(healthy(&sample(&network, "main")));

    let destination: Destination = parse_authority("[::ffff:192.0.2.1]:443", Some(443)).unwrap().into();
    let udp = Request::Udp(destination.target.clone());
    for (request, code) in [(None, ""), (Some(udp), ""), (Some(Request::Ip { mtu: 1279 }), "ERR_PACKET_PROTOCOL")] {
        let watch = Recorder::default();
        let fault = match &request {
            None => open(&network, &destination, Purpose::Business, &watch).await.err(),
            Some(request) => soon(network.datagrams(request, &destination, &Abort::new(), &watch)).await.err(),
        }
        .expect("不应交接无法编码的请求");
        assert!(watch.stages().is_empty());
        let tried: Vec<_> = watch.paths().into_iter().filter_map(|path| path.route_id).collect();
        assert_eq!(tried, ["main"]);
        assert_eq!(network.sample(), before, "{request:?}: {fault:?}");
        assert_eq!((fault.code(), fault.status, fault.stage.as_deref()), (code, None, Some("OPEN/RESULT")));
    }
    assert!(main.business().is_empty() && backup.business().is_empty());
}

/// 同一出口可能只接受一条连接，它的线路依次探测；其他出口不受影响。
#[tokio::test]
async fn lines_of_one_exit_are_probed_in_turn() {
    let (exit, other, names) = (Exit::start("exit").await, Exit::start("other").await, Names::default());
    exit.set(|behaviour| behaviour.hold_probes = true);
    let lines = [
        line("first", "uu", exit.port),
        line("second", "cloudflare", exit.port),
        line("far", "tcp", other.port).at("other-exit"),
    ];
    // 规则用不到的出口不会启动，也不会被探测。
    let named =
        json!({"id": "far", "type": "domain", "value": "far.test", "action": "proxy", "endpointID": "other-exit"});
    let network = network(&lines, &names, json!({"policy": {"mode": "proxy", "rules": [named]}}));
    bind(&network);
    exit.probed(1).await;
    settled(&network, "far", healthy).await;
    assert_eq!((exit.probes(), exit.sessions()), (1, 1));
    exit.set(|behaviour| behaviour.hold_probes = false);
    for id in ["first", "second"] {
        settled(&network, id, healthy).await;
    }
    assert_eq!(exit.probes(), 2);
}

/// 探测没有应答时只让业务等一份时间，随后取消。被抢占不能算作线路故障。
#[tokio::test]
async fn a_stuck_probe_gives_way_without_blaming_the_line() {
    let (stuck, exit, names) = (Exit::start("stuck").await, Exit::start("exit").await, Names::default());
    stuck.set(|behaviour| behaviour.hold_probes = true);
    let lines = [line("stuck", "cloudflare", stuck.port), line("plain", "uu", exit.port)];
    let network = network(&lines, &names, json!({"connectMs": 90_000, "routePolicy": "preferUU"}));
    bind(&network);
    stuck.probed(1).await;
    let watch = Recorder::default();
    let started = Tick::now();
    let (destination, signal) = (target("a.test", 80), Abort::new());
    // 期限 9 秒，探测和两条线路各占一份。
    let opening = network.tcp(&destination, Purpose::Business, &signal, started + Duration::from_secs(9), &watch);
    let ready = soon(opening).await.unwrap();
    assert!(started.elapsed() >= Duration::from_secs(3));
    assert_eq!(exchange(&ready.hand_over().unwrap(), "one").await.as_deref(), Ok("exit"));
    stuck.drained().await;
    let route = sample(&network, "stuck");
    assert!(route.get("healthy").is_none() && route.get("code").is_none(), "{route}");
}

/// 探测期间组件重启：旧的结果作废，新的组件不等下一个周期就重新探测，但要排在同一出口正在等待的线路之后，
/// 否则反复重启的线路会让其他线路一直得不到探测。下一个周期远在等待上限之后。
#[tokio::test]
async fn a_restarted_component_is_probed_again_after_the_lines_in_waiting() {
    let (first, second, names) = (Exit::start("first").await, Exit::start("second").await, Names::default());
    first.set(|behaviour| behaviour.hold_probes = true);
    let lines = [line("first", "cloudflare", first.port), line("second", "uu", second.port)];
    let network = network(&lines, &names, json!({"connectMs": 90_000}));
    bind(&network);
    first.probed(1).await;
    assert_eq!(second.probes(), 0);
    network.update(vec![lines[0].status(json!({"componentGeneration": 2}))]);
    second.probed(1).await;
    first.probed(2).await;
    assert!(healthy(&sample(&network, "second")));
    assert!(sample(&network, "first").get("healthy").is_none());
    first.set(|behaviour| behaviour.hold_probes = false);
    let route = settled(&network, "first", healthy).await;
    assert_eq!(route["generation"], 2);
}

/// 周期取建链期限与存活期限中较短的一个，至少一秒。
#[tokio::test]
async fn online_lines_are_probed_periodically() {
    let (exit, names) = (Exit::start("exit").await, Names::default());
    let network = network(&[line("plain", "tcp", exit.port)], &names, json!({"connectMs": 500}));
    let started = Tick::now();
    bind(&network);
    exit.probed(2).await;
    assert!(started.elapsed() >= Duration::from_secs(1));
    // 随入口一起结束，不留下后台任务。
    drop(network);
    exit.drained().await;
}

/// 没有业务会经过线路时不访问出口。
#[tokio::test]
async fn a_purely_direct_entry_never_contacts_the_exit() {
    let (exit, site, names) = (Exit::start("exit").await, Site::start().await, Names::default());
    let network = network(&[line("plain", "tcp", exit.port)], &names, json!({"policy": {"mode": "direct"}}));
    bind(&network);
    assert_eq!(post(&network, &target("a.test", site.port), "one").await.0.as_deref(), Ok("direct"));
    network.network_changed(None);
    assert_eq!(post(&network, &target("a.test", site.port), "two").await.0.as_deref(), Ok("direct"));
    assert_eq!((exit.probes(), exit.sessions()), (0, 0));
}
