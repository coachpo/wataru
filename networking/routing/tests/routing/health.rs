//! 主动探测的时机、结论与让位。

use crate::support::*;
use serde_json::json;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use twinferry_base::{Abort, clock::Tick};
use twinferry_routing::{Notify, Purpose};
use twinferry_tunnel::packet::Capabilities;

/// 收到的线路接通通知。
type Notices = Arc<Mutex<Vec<(String, u16)>>>;

fn notices() -> (Notices, Notify) {
    let connected = Notices::default();
    let log = connected.clone();
    (connected, Box::new(move |route: &str, port| log.lock().unwrap().push((route.to_owned(), port))))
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

/// 旧出口没有能力探测。认出它之后不再探测，业务照常使用。
#[tokio::test]
async fn an_old_exit_is_recognised_and_still_used() {
    let (exit, names) = (Exit::start("exit").await, Names::default());
    exit.set(|behaviour| behaviour.legacy = true);
    let lines = [line("plain", "tcp", exit.port)];
    let (connected, notify) = notices();
    let network = network_with(&lines, &names, json!({}), Some(notify));
    bind(&network);
    let route = settled(&network, "plain", |route| route.get("udp").is_some()).await;
    assert_eq!((&route["udp"], &route["ip"], &route["stage"]), (&json!(false), &json!(false), &json!("TCP/TLS")));
    assert!(route.get("healthy").is_none() && route.get("code").is_none());
    // 只有 TLS 成功不算接通，真实业务才算。
    assert!(connected.lock().unwrap().is_empty());
    assert_eq!(post(&network, &target("a.test", 80), "tcp").await.0.as_deref(), Ok("exit"));
    assert!(healthy(&sample(&network, "plain")));
    assert_eq!(*connected.lock().unwrap(), [("plain".to_owned(), exit.port)]);
    // 组件重启后可能连到升级过的出口，重新探测。
    exit.set(|behaviour| behaviour.legacy = false);
    network.update(vec![lines[0].status(json!({"componentGeneration": 2}))]);
    exit.probed(2).await;
    let route = settled(&network, "plain", |route| route["udp"] == true).await;
    assert_eq!((&route["generation"], &route["stage"]), (&json!(2), &json!("AUTH")));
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
    let network = network(&lines, &names, json!({}));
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
    // 期限 3 秒，探测和两条线路各占一份。
    let opening = network.tcp(&destination, Purpose::Business, &signal, started + Duration::from_secs(3), &watch);
    let ready = soon(opening).await.unwrap();
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert_eq!(exchange(&ready.channel, "one").await.as_deref(), Ok("exit"));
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
