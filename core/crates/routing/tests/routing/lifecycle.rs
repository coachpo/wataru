//! 监听、线路更新、切网与规则重载。

use crate::{
    dns::{UDP, ask},
    messages::{A, query},
    support::*,
};
use serde_json::json;
use std::{fs, time::Duration};
use wataru_base::{Abort, Target, clock::Tick};
use wataru_routing::Purpose;

#[tokio::test]
async fn the_entry_cannot_be_its_own_line() {
    let names = Names::default();
    let network = network(&[line("plain", "tcp", 4000).host("::ffff:127.0.0.1")], &names, json!({}));
    let fault = network.bind(Target::new(LOCAL, 4000)).unwrap_err();
    assert_eq!((fault.code(), fault.to_string()), ("ERR_SELF", "转发地址指向本地监听端口".into()));
}

/// 切网先后作废建链和解析。等待的一方可能在两者之间就被别的线程唤醒，报告的原因不能因此改变。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_network_change_is_reported_the_same_on_every_thread() {
    let (exit, names) = (Exit::start("exit").await, Names::default());
    let rule = json!({"id": "direct", "type": "domain", "value": "direct.test", "action": "direct"});
    let options = json!({
        "policy": {"mode": "proxy", "rules": [rule]}, "capture": {"mode": "transparent", "dnsProxy": true},
    });
    let network = network(&[line("plain", "tcp", exit.port)], &names, options);
    names.hold();
    exit.hold(Step::Accept);
    let watch = Recorder::default();
    for round in 1..=20 {
        let mut waiting = tokio::task::JoinSet::new();
        for id in 0..8 {
            let (own, watch) = (network.clone(), watch.clone());
            waiting.spawn(async move {
                let result = open(&own, &target("direct.test", 80), Purpose::Business, &watch).await;
                (result.err().unwrap(), "ERR_NETWORK_CHANGED")
            });
            let own = network.clone();
            waiting.spawn(async move {
                let packet = query(&format!("q{id}.test"), A, id);
                (ask(&own, &packet, UDP).await.unwrap_err(), "ERR_DNS_CHANGED")
            });
        }
        eventually(|| watch.stages().len() == 8 * round).await;
        exit.occupied(|sessions| sessions == 8).await;
        network.network_changed(None);
        while let Some(finished) = soon(waiting.join_next()).await {
            let (fault, expected) = finished.unwrap();
            assert_eq!(fault.code(), expected);
        }
        exit.drained().await;
    }
    names.release();
}

/// 切网取消所有尚未交接的建链。目标可能已经接通，也不能再交出去。
#[tokio::test]
async fn a_network_change_cancels_unfinished_connections() {
    let (exit, names) = (Exit::start("exit").await, Names::default());
    let rule = json!({"id": "direct", "type": "domain", "value": "direct.test", "action": "direct"});
    let network =
        network(&[line("plain", "tcp", exit.port)], &names, json!({"policy": {"mode": "proxy", "rules": [rule]}}));
    names.hold();
    exit.hold(Step::Request);
    for host in ["direct.test", "proxied.test"] {
        let destination = target(host, 80);
        let (result, ()) = tokio::join!(post(&network, &destination, "never"), async {
            if host == "direct.test" {
                names.wait_asked(host).await;
            } else {
                exit.received(Seen::Open(format!("{host}:80"))).await;
            }
            network.network_changed(Some("wired/two".into()));
        });
        let fault = result.0.unwrap_err();
        // 正在解析的直连同时被作废，报告的仍是切网。
        assert_eq!((fault.code(), fault.stage.as_deref()), ("ERR_NETWORK_CHANGED", Some("TRANSPORT")), "{host}");
    }
    exit.drained().await;
    names.release();
}

/// 备用线路反复变化，不影响与它无关的直连。
#[tokio::test]
async fn line_changes_do_not_disturb_direct_flows() {
    let (exit, site, names) = (Exit::start("exit").await, Site::start().await, Names::default());
    let lines = [line("uu", "uu", exit.port), line("cloudflare", "cloudflare", exit.port)];
    let network = network(&lines, &names, json!({"policy": {"mode": "auto"}}));
    names.hold();
    let printer = target("printer.local", site.port);
    let (result, ()) = tokio::join!(post(&network, &printer, "page"), async {
        names.wait_asked("printer.local").await;
        network.update(vec![lines[0].status(json!({"state": "backoff"}))]);
        names.release();
    });
    assert_eq!(result.0.as_deref(), Ok("direct"));
    assert!(exit.business().is_empty());
}

#[tokio::test]
async fn a_broken_database_keeps_the_rules_in_use() {
    let (exit, site, names) = (Exit::start("exit").await, Site::start().await, Names::default());
    let rules = Rules::new("reload");
    rules.write("one", "first.test");
    let network = network(
        &[line("plain", "tcp", exit.port)],
        &names,
        json!({"policy": {"mode": "smart"}, "rulesFile": rules.path()}),
    );
    let destination = target("first.test", site.port);
    let answers = async || post(&network, &destination, "x").await.0.unwrap();
    let state = || {
        let sample = network.sample();
        (sample["databaseVersion"].clone(), sample["learned"].as_array().unwrap().len())
    };
    // 没有分类的名称由自动模式直连，留下一条记录。
    post(&network, &target("unknown.test", site.port), "x").await.0.unwrap();
    assert_eq!((state(), answers().await), ((json!("one"), 1), "exit".into()));

    let mut changes = network.changes();
    fs::write(rules.path(), "{").unwrap();
    let fault = network.reload_rules().unwrap_err();
    assert_eq!((fault.code(), fault.field.as_deref()), ("ERR_POLICY_DATABASE", Some("policy")));
    assert_eq!((state(), answers().await), ((json!("one"), 1), "exit".into()));
    assert!(!changes.has_changed().unwrap());

    rules.write("two", "second.test");
    network.reload_rules().unwrap();
    assert!(changes.has_changed().unwrap());
    changes.borrow_and_update();
    assert_eq!((state(), answers().await), ((json!("two"), 0), "direct".into()));

    // 正在解析的直连依据的是旧规则。
    names.hold();
    let domestic = target("domestic.test", site.port);
    let (result, ()) = tokio::join!(post(&network, &domestic, "never"), async {
        names.wait_asked("domestic.test").await;
        network.reload_rules().unwrap();
    });
    let fault = result.0.unwrap_err();
    assert_eq!((fault.code(), fault.stage.as_deref()), ("ERR_DNS_CHANGED", Some("DNS")));
    names.release();
}

/// 线路组件的外层地址必须留在隧道之外，变化时通知订阅者。
#[tokio::test]
async fn projections_leave_the_outer_connections_alone() {
    let names = Names::default();
    let lines = [line("plain", "tcp", 1), line("edge", "tcp", 1).host("edge.example.test")];
    let network = network(
        &lines,
        &names,
        json!({"capture": {"mode": "tun", "mtu": 1280}, "policy": {"mode": "proxy"}, "dnsServers": ["9.9.9.9"]}),
    );
    let mut changes = network.changes();
    assert_eq!(network.current().outside(), ["edge.example.test"]);
    let outside = |line: &Line, list: &[&str]| line.status(json!({"outside": list}));
    network.update(vec![outside(&lines[0], &["192.0.2.7", "192.0.2.1"]), outside(&lines[1], &["192.0.2.7"])]);
    assert_eq!(network.current().outside(), ["192.0.2.1", "192.0.2.7", "edge.example.test"]);
    assert!(changes.has_changed().unwrap());
    changes.borrow_and_update();
    // 地址相同、次序不同不算变化。
    network.update(vec![outside(&lines[0], &["192.0.2.1", "192.0.2.7"]), outside(&lines[1], &[])]);
    assert!(!changes.has_changed().unwrap());
    network.network_changed(None);
    assert!(changes.has_changed().unwrap());

    let projection = network.routes(&["192.0.2.7".into()]).unwrap();
    assert_eq!(projection.included, ["0.0.0.0/0", "::/0"]);
    assert!(projection.excluded.contains(&"192.0.2.7/32".into()) && projection.unsupported.is_empty());
    let fault = network.routes(&["9.9.9.9".into()]).unwrap_err();
    assert_eq!(fault.code(), "ERR_POLICY_DNS_ROUTE");
    assert_eq!(network.current().plan().remote().unwrap().route_id, "plain");
}

#[tokio::test]
async fn system_resolvers_depend_on_how_traffic_is_taken_over() {
    let names = Names::default();
    let proxy_rule = json!([{"id": "a", "type": "cidr", "value": "192.0.2.0/24", "action": "proxy"}]);
    let disabled = json!([{"id": "a", "type": "cidr", "value": "192.0.2.0/24", "action": "proxy", "enabled": false}]);
    let defaults = vec!["1.1.1.1", "2606:4700:4700::1111"];
    for (mode, dns_proxy, policy, servers, expected) in [
        ("tun", false, json!({"mode": "proxy"}), json!(null), defaults.clone()),
        ("tun", false, json!({"mode": "proxy"}), json!([]), defaults.clone()),
        ("tun", false, json!({"mode": "proxy"}), json!(["9.9.9.9"]), vec!["9.9.9.9"]),
        ("tun", true, json!({"mode": "proxy"}), json!(["9.9.9.9"]), vec![]),
        ("tun", false, json!({"mode": "direct"}), json!(["9.9.9.9"]), vec![]),
        ("tun", false, json!({"mode": "direct", "rules": disabled}), json!(["9.9.9.9"]), vec![]),
        ("tun", false, json!({"mode": "direct", "rules": proxy_rule}), json!(["9.9.9.9"]), vec!["9.9.9.9"]),
        ("transparent", true, json!({"mode": "direct"}), json!(null), defaults),
    ] {
        let options = json!({
            "capture": {"mode": mode, "mtu": 1280, "dnsProxy": dns_proxy}, "policy": policy, "dnsServers": servers,
        });
        let network = network(&[line("plain", "tcp", 1)], &names, options);
        assert_eq!(network.current().resolvers(), expected, "{policy} {servers}");
    }
}

/// 没有备选时等待正在连接的线路，就绪后立即继续。
#[tokio::test]
async fn business_waits_for_a_connecting_session() {
    let (exit, names) = (Exit::start("exit").await, Names::default());
    let lines = [line("uu", "uu", exit.port)];
    let network = network(&lines, &names, json!({}));
    network.update(vec![lines[0].status(json!({"session": "connecting"}))]);
    let (watch, signal, destination) = (Recorder::default(), Abort::new(), target("a.test", 80));
    let deadline = Tick::now() + Duration::from_secs(20);
    let (ready, ()) = soon(async {
        tokio::join!(network.tcp(&destination, Purpose::Business, &signal, deadline, &watch), async {
            eventually(|| watch.stages() == ["UU"]).await;
            assert_eq!(watch.path()["routeID"], "uu");
            network.update(vec![lines[0].status(json!({"generation": 2}))]);
        })
    })
    .await;
    let channel = ready.unwrap().hand_over().unwrap();
    assert_eq!(exchange(&channel, "one").await.as_deref(), Ok("exit"));
    assert_eq!(watch.stages(), ["UU", "TCP/TLS", "AUTH", "OPEN/RESULT"]);
}

/// 业务、离开、线路变化与切网在多个线程上交错。结束后没有残留的连接，名额也已归还，线路仍可探测和使用。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn interleaved_changes_leave_nothing_behind() {
    let (first, second, names) = (Exit::start("exit").await, Exit::start("exit").await, Names::default());
    let lines = [line("first", "uu", first.port), line("second", "cloudflare", second.port)];
    let network = network(&lines, &names, json!({"routePolicies": {"metered": "locked"}}));
    bind(&network);
    let mut tasks = tokio::task::JoinSet::new();
    for index in 0..240u64 {
        let network = network.clone();
        tasks.spawn(async move {
            tokio::time::sleep(Duration::from_millis(index)).await;
            let destination = target("a.test", 80);
            let work = post(&network, &destination, "x");
            if index % 3 == 0 {
                // 应用随时可能离开，建链的 future 在任意等待点被丢弃。
                let _ = tokio::time::timeout(Duration::from_millis(index % 17), work).await;
                return;
            }
            match work.await.0 {
                Ok(reply) => assert_eq!(reply, "exit"),
                Err(fault) => {
                    let expected = ["ERR_NETWORK_CHANGED", "ERR_ROUTE_UNAVAILABLE", "ERR_SESSION"];
                    assert!(expected.contains(&fault.code()), "{fault:?}");
                }
            }
        });
    }
    for round in 0..60u64 {
        tokio::time::sleep(Duration::from_millis(4)).await;
        match round % 4 {
            0 => network.update(vec![lines[0].status(json!({"state": "backoff", "code": "ERR_SESSION"}))]),
            1 => network.update(vec![lines[0].status(json!({"componentGeneration": round}))]),
            2 => network.update(vec![lines[1].status(json!({"componentGeneration": round}))]),
            _ => network.network_changed(Some(if round % 8 == 3 { "metered/x" } else { "wifi/x" }.into())),
        }
    }
    while let Some(finished) = soon(tasks.join_next()).await {
        finished.unwrap();
    }
    network.network_changed(Some("wifi/last".into()));
    network.update(lines.iter().map(|line| line.status(json!({"componentGeneration": 100}))).collect());
    for id in ["first", "second"] {
        let route = settled(&network, id, healthy).await;
        assert_eq!((&route["generation"], &route["stage"]), (&json!(100), &json!("AUTH")));
    }
    assert_eq!(post(&network, &target("a.test", 80), "last").await.0.as_deref(), Ok("exit"));
    drop(network);
    first.drained().await;
    second.drained().await;
}
