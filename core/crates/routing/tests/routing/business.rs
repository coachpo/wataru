//! TCP 业务的真实落点、换线与不重放。

use crate::support::*;
use serde_json::json;
use std::time::Duration;
use wataru_base::{Abort, clock::Tick};
use wataru_dns::{Context, Transport};
use wataru_routing::{Destination, Purpose};
use wataru_tunnel::{packet::Request, proto::status};

fn rule(host: &str, action: &str, extra: serde_json::Value) -> serde_json::Value {
    let mut rule = json!({"id": host, "type": "domain", "value": host, "action": action});
    rule.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    rule
}

fn bodies(exit: &Exit) -> Vec<Vec<u8>> {
    let bodies =
        exit.business().into_iter().filter_map(|seen| if let Seen::Body(body) = seen { Some(body) } else { None });
    bodies.collect()
}

/// 同一端口的四个目标：规则决定由谁解析、从哪里到达，别处完全不知道这次访问。
#[tokio::test]
async fn each_target_only_reaches_the_place_its_rule_names() {
    let (near, far, site, names) =
        (Exit::start("near").await, Exit::start("far").await, Site::start().await, Names::default());
    let lines = [line("plain", "tcp", near.port), line("other", "tcp", far.port).at("other-exit")];
    let network = network(
        &lines,
        &names,
        json!({
            "capture": {"mode": "system"},
            "policy": {"mode": "smart", "rules": [rule("forced.test", "proxy", json!({"endpointID": "other-exit"}))]},
        }),
    );
    for (host, reply, path) in [
        ("www.baidu.com", "direct", json!({"action": "direct", "reason": "GeoSite · 中国大陆"})),
        (
            "github.com",
            "near",
            json!({"action": "proxy", "reason": "GeoSite · 境外", "endpointID": "exit", "routeID": "plain"}),
        ),
        ("known.local", "direct", json!({"action": "direct", "reason": "内网名称"})),
        (
            "forced.test",
            "far",
            json!({
                "action": "proxy", "reason": "用户规则 1 · domain forced.test", "ruleID": "forced.test",
                "endpointID": "other-exit", "routeID": "other",
            }),
        ),
    ] {
        let (answer, watch) = post(&network, &target(host, site.port), "once").await;
        assert_eq!(answer.as_deref(), Ok(reply), "{host}");
        let mut expected = path;
        expected["capture"] = json!("system");
        if reply != "direct" {
            expected["componentGeneration"] = json!(1);
        }
        assert_eq!(watch.path(), expected);
        let stages: &[_] = if reply == "direct" { &["DIRECT"] } else { &["TCP/TLS", "AUTH", "OPEN/RESULT"] };
        assert_eq!(watch.stages(), stages);
    }
    assert_eq!(names.asked(), ["www.baidu.com", "known.local"]);
    assert_eq!(site.bodies().len(), 2);
    assert_eq!(near.business(), [Seen::Open(format!("github.com:{}", site.port)), Seen::Body(b"once".into())]);
    assert_eq!(far.business(), [Seen::Open(format!("forced.test:{}", site.port)), Seen::Body(b"once".into())]);
    let sample = network.sample();
    assert_eq!((&sample["learned"], &sample["activeRouteID"]), (&json!([]), &json!("other")));
    assert!(["plain", "other"].iter().all(|id| healthy(&crate::support::sample(&network, id))));
}

#[tokio::test]
async fn expired_routes_neither_resolve_nor_dial() {
    let (exit, names, site) = (Exit::start("exit").await, Names::default(), Site::start().await);
    for mode in ["direct", "auto", "proxy"] {
        let network = network(&[line("plain", "tcp", exit.port)], &names, json!({"policy": {"mode": mode}}));
        let destination = target("a.test", site.port);
        let (watch, signal) = (Recorder::default(), Abort::new());
        let result = network.tcp(&destination, Purpose::Business, &signal, Tick::now(), &watch).await;
        assert_eq!(result.err().expect("到期后仍建链").code(), "ETIMEDOUT");
        assert!(names.asked().is_empty() && exit.business().is_empty());
    }
}

/// 未分类的目标先直连，网络不通才走代理；结论只在当前网络有效。明确要求直连的目标从不走代理。
#[tokio::test]
async fn unknown_targets_fall_back_to_the_exit_and_the_result_is_remembered() {
    let (exit, names) = (Exit::start("exit").await, Names::default());
    let network = network(
        &[line("plain", "tcp", exit.port)],
        &names,
        json!({
            "routePolicies": {"wired": "locked"}, "connectMs": 6000,
            "policy": {"mode": "smart", "rules": [rule("forced.unreachable.test", "direct", json!({}))]},
        }),
    );
    let unknown = target("Unreachable.test", 80);
    let (answer, watch) = post(&network, &unknown, "first").await;
    assert_eq!(answer.as_deref(), Ok("exit"));
    let paths = watch.paths();
    assert_eq!((watch.stages()[0], json!(paths[0])["action"].clone()), ("DIRECT", json!("direct")));
    assert_eq!(paths[0].reason, "未分类目标");
    assert!(paths.last().unwrap().reason.starts_with("直连建链失败 · E"), "{paths:?}");
    let (answer, watch) = post(&network, &unknown, "second").await;
    assert_eq!((answer.as_deref(), watch.stages()[0]), (Ok("exit"), "TCP/TLS"));
    assert_eq!(watch.path()["reason"], "当前网络近期建链成功");
    assert_eq!(names.asked(), ["Unreachable.test"]);

    let sample = network.sample();
    let learned = &sample["learned"][0];
    assert_eq!((&learned["host"], &learned["action"]), (&json!("Unreachable.test"), &json!("proxy")));
    assert_eq!((&learned["networkID"], &learned["protocol"]), (&json!("wifi/one"), &json!("tcp")));
    network.network_changed(Some("wired/two".into()));
    let sample = network.sample();
    assert_eq!((&sample["routePolicy"], &sample["learned"]), (&json!("locked"), &json!([])));
    assert_eq!(post(&network, &unknown, "third").await.0.as_deref(), Ok("exit"));
    network.current().clear_learning();
    assert_eq!(network.sample()["learned"], json!([]));
    assert_eq!(post(&network, &unknown, "fourth").await.0.as_deref(), Ok("exit"));

    let (refused, watch) = post(&network, &target("forced.unreachable.test", 80), "never").await;
    assert!(refused.is_err());
    assert_eq!((watch.stages(), watch.path()["ruleID"].clone()), (vec!["DIRECT"], json!("forced.unreachable.test")));
    let direct = ["Unreachable.test", "Unreachable.test", "Unreachable.test", "forced.unreachable.test"];
    assert_eq!(names.asked(), direct);
    assert_eq!(bodies(&exit), [&b"first"[..], b"second", b"third", b"fourth"]);
}

/// 直连迟迟没有应答时只用掉一半期限，剩下的留给代理。
#[tokio::test]
async fn a_silent_target_leaves_time_for_the_exit() {
    let (exit, silent, names) = (Exit::start("exit").await, Blackhole::start().await, Names::default());
    let options = json!({"policy": {"mode": "auto"}, "connectMs": 4000});
    let network = network(&[line("plain", "tcp", exit.port)], &names, options);
    let started = Tick::now();
    let (answer, watch) = post(&network, &target("silent.test", silent.port), "once").await;
    assert_eq!(answer.as_deref(), Ok("exit"));
    assert!(started.elapsed() >= Duration::from_secs(2));
    assert_eq!(watch.path()["reason"], "直连建链失败 · ETIMEDOUT");
    assert_eq!(network.sample()["learned"][0]["action"], "proxy");
    assert_eq!(bodies(&exit), [b"once"]);
}

/// 建链成功不等于业务已经交接。没有交接的结论不留下记录。
#[tokio::test]
async fn an_unused_connection_teaches_nothing() {
    let (exit, site, names) = (Exit::start("exit").await, Site::start().await, Names::default());
    let options = json!({"policy": {"mode": "auto"}, "connectMs": 6000});
    let network = network(&[line("plain", "tcp", exit.port)], &names, options);
    for (host, action) in [("unreachable.test", "proxy"), ("reachable.test", "direct")] {
        let destination = target(host, site.port);
        let watch = Recorder::default();
        drop(open(&network, &destination, Purpose::Business, &watch).await.unwrap());
        assert_eq!(network.sample()["learned"], json!([]));
        // 交接之前已经清空过，这次的结论不再写入。
        let stale = open(&network, &destination, Purpose::Business, &watch).await.unwrap();
        network.current().clear_learning();
        drop(stale.hand_over().unwrap());
        assert_eq!(network.sample()["learned"], json!([]));
        drop(open(&network, &destination, Purpose::Business, &watch).await.unwrap().hand_over().unwrap());
        assert_eq!(network.sample()["learned"][0]["action"], action);
        network.current().clear_learning();
    }
}

/// 直连刚接通，尚未把通道交给入口。切网必须撤销旧通道，即使又切回同名网络。
#[tokio::test]
async fn a_connected_direct_stream_remains_pending_until_handoff() {
    let (site, names) = (Site::start().await, Names::default());
    let network = network(&[line("plain", "tcp", 1)], &names, json!({"policy": {"mode": "auto"}}));
    let destination = target("reachable.test", site.port);
    let ready = open(&network, &destination, Purpose::Business, &Recorder::default()).await.unwrap();
    network.network_changed(Some("wired/two".into()));
    network.network_changed(Some("wifi/one".into()));
    assert_eq!(ready.hand_over().err().unwrap().code(), "ERR_NETWORK_CHANGED");
    assert_eq!(network.sample()["learned"], json!([]));
}

/// 自动模式只在网络不通时改走代理。目标明确拒绝、名称解析失败和回指本地都不行。
#[tokio::test]
async fn refusals_lookups_and_loops_are_not_retried_through_the_exit() {
    let (exit, site, names) = (Exit::start("exit").await, Site::start().await, Names::default());
    let lines = [line("plain", "tcp", exit.port)];
    let start = |ms| network(&lines, &names, json!({"policy": {"mode": "auto"}, "connectMs": ms}));
    let network = start(20_000);
    network.bind(wataru_base::Target::new(LOCAL, site.port)).unwrap();
    let closed = Closed::new();
    let looped = Destination { ip: Some(LOCAL.into()), ..target("loop.test", site.port) };
    for (destination, code, stage) in [
        (target("refuses.test", closed.port), "ECONNREFUSED", None),
        (target("missing.test", 80), "ENOTFOUND", Some("DNS")),
        (looped, "ERR_SELF", None),
        // 解析之后才发现回指。
        (target("alias.test", site.port), "ERR_SELF", None),
    ] {
        let (answer, watch) = post(&network, &destination, "never").await;
        let fault = answer.unwrap_err();
        assert_eq!((fault.code(), fault.stage.as_deref()), (code, stage), "{destination:?}");
        assert_eq!(watch.stages(), ["DIRECT"]);
    }
    // 系统解析迟迟不返回时，用完直连的一半期限就结束，不能当成连接超时。
    names.hold();
    let fault = post(&start(300), &target("stalled.test", 80), "never").await.0.unwrap_err();
    assert_eq!((fault.code(), fault.stage.as_deref()), ("ETIMEDOUT", Some("DNS")));
    assert_eq!(fault.to_string(), "stalled.test:80 连接超时（150ms）");
    names.release();
    assert!(site.bodies().is_empty() && exit.business().is_empty());
}

/// 系统流已经给出地址时直连使用它，不再解析域名。
#[tokio::test]
async fn direct_flows_keep_the_address_the_system_chose() {
    let (exit, site, names) = (Exit::start("exit").await, Site::start().await, Names::default());
    let network = network(&[line("plain", "tcp", exit.port)], &names, json!({"policy": {"mode": "direct"}}));
    let destination =
        Destination { ip: Some(LOCAL.into()), ..from_app("org.test.viewer", "unreachable.test", site.port) };
    let (answer, watch) = post(&network, &destination, "hello").await;
    assert_eq!(answer.as_deref(), Ok("direct"));
    assert_eq!(
        watch.path(),
        json!({"action": "direct", "reason": "本机回环或系统保留地址", "app": "org.test.viewer", "capture": "transparent"})
    );
    assert!(names.asked().is_empty());
}

/// 固定映射不看规则，回环目标指的也是出口自己。
#[tokio::test]
async fn fixed_mappings_always_leave_through_the_exit() {
    let (exit, site, names) = (Exit::start("exit").await, Site::start().await, Names::default());
    let network =
        network(&[line("plain", "tcp", exit.port)], &names, json!({"policy": {"mode": "direct"}, "fixed": true}));
    let watch = Recorder::default();
    let destination = target(LOCAL, site.port);
    let ready = open(&network, &destination, Purpose::Fixed, &watch).await.unwrap();
    assert_eq!(soon(exchange(&ready.hand_over().unwrap(), "fixed")).await.as_deref(), Ok("exit"));
    assert_eq!(watch.path()["reason"], "固定 TCP · 出口目标");
    exit.set(|behaviour| _ = behaviour.refused.insert(LOCAL.into(), status::NOT_ALLOWED));
    let fault = open(&network, &destination, Purpose::Fixed, &watch).await.err().unwrap();
    assert_eq!((fault.code(), fault.status, fault.stage.as_deref()), ("ERR_TARGET", Some(2), Some("OPEN/RESULT")));
    assert_eq!(exit.opened().len(), 2);
    assert!(site.bodies().is_empty() && names.asked().is_empty());
}

/// 检查只验证所选线路，不寻找替代，也不改变业务正在使用的线路。
#[tokio::test]
async fn checks_only_use_the_selected_line() {
    let (first, second, names) = (Exit::start("first").await, Exit::start("second").await, Names::default());
    let lines = [line("first", "tcp", first.port), line("second", "cloudflare", second.port)];
    let network = network(&lines, &names, json!({"routePolicy": "preferCloudflare", "policy": {"mode": "direct"}}));
    let destination = target("known.local", 443);
    let watch = Recorder::default();
    open(&network, &destination, Purpose::Fixed, &watch).await.unwrap();
    assert_eq!(network.sample()["activeRouteID"], "second");
    open(&network, &destination, Purpose::Check, &watch).await.unwrap();
    assert_eq!((first.opened().len(), second.opened().len()), (1, 1));
    assert_eq!(network.sample()["activeRouteID"], "second");
    first.stop().await;
    let fault = open(&network, &destination, Purpose::Check, &watch).await.err().unwrap();
    assert_eq!((fault.code(), fault.stage.as_deref()), ("ECONNREFUSED", Some("TCP/TLS")));
    assert_eq!(second.opened().len(), 1);
}

/// 首选线路故障时新业务走另一条，恢复后回到首选，全部离线时失败。每个请求只到达一次。
#[tokio::test]
async fn preferred_lines_fail_over_and_recover_without_replays() {
    for (policy, preferred, standby) in [("preferUU", "uu", "cloudflare"), ("preferCloudflare", "cloudflare", "uu")] {
        let (first, second, names) = (Exit::start("uu").await, Exit::start("cloudflare").await, Names::default());
        let lines = [line("uu", "uu", first.port), line("cloudflare", "cloudflare", second.port)];
        let network = network(&lines, &names, json!({"routePolicy": policy}));
        bind(&network);
        for id in ["uu", "cloudflare"] {
            settled(&network, id, healthy).await;
        }
        let github = target("github.com", 443);
        assert_eq!(post(&network, &github, "one").await.0.as_deref(), Ok(preferred));
        assert_eq!(network.sample()["activeRouteID"], preferred);
        let main = lines.iter().find(|line| line.id == preferred).unwrap();
        let lost = if preferred == "uu" { json!({"session": "reconnecting"}) } else { json!({"state": "backoff"}) };
        network.update(vec![main.status(lost)]);
        assert_eq!(post(&network, &github, "two").await.0.as_deref(), Ok(standby));
        network.update(vec![main.status(json!({"componentGeneration": 2}))]);
        settled(&network, preferred, healthy).await;
        assert_eq!(post(&network, &github, "three").await.0.as_deref(), Ok(preferred));
        first.stop().await;
        second.stop().await;
        let fault = post(&network, &github, "never").await.0.unwrap_err();
        assert_eq!((fault.code(), fault.stage.as_deref()), ("ECONNREFUSED", Some("TCP/TLS")));
        let mut received = [bodies(&first), bodies(&second)].concat();
        received.sort();
        assert_eq!(received, [&b"one"[..], b"three", b"two"]);
        assert!(names.asked().is_empty());
    }
}

/// 组件报告就绪，但外层连接被拒绝：同一个请求改走备用线路，之后优先使用可达的线路。
#[tokio::test]
async fn an_unreachable_first_choice_costs_one_attempt() {
    let (backup, names) = (Exit::start("backup").await, Names::default());
    let closed = Closed::new();
    let lines = [line("main", "uu", closed.port), line("backup", "cloudflare", backup.port)];
    let network = network(&lines, &names, json!({"routePolicy": "preferUU"}));
    let github = target("github.com", 443);
    let (answer, watch) = post(&network, &github, "one").await;
    assert_eq!(answer.as_deref(), Ok("backup"));
    let tried: Vec<_> = watch.paths().into_iter().filter_map(|path| path.route_id).collect();
    assert_eq!(tried, ["main", "backup"]);
    let main = sample(&network, "main");
    assert_eq!(
        (&main["healthy"], &main["code"], &main["stage"]),
        (&json!(false), &json!("ECONNREFUSED"), &json!("TCP/TLS"))
    );
    let (_, watch) = post(&network, &github, "two").await;
    assert_eq!(watch.paths().into_iter().filter_map(|path| path.route_id).collect::<Vec<_>>(), ["backup"]);
}

/// 锁定、凭据、证书和目标的错误都不能改走另一条线路，也不会让目标再收到一次请求。
#[tokio::test]
async fn no_error_slips_past_the_chosen_line() {
    let expired = "tls-expired-server.pem";
    for (condition, code, stage) in [
        ("locked", "ECONNREFUSED", "TCP/TLS"),
        ("auth", "ERR_TUNNEL_AUTH", "AUTH"),
        ("certificate", "CERT_HAS_EXPIRED", "TCP/TLS"),
        ("target", "ERR_TARGET", "OPEN/RESULT"),
    ] {
        let certificate = if condition == "certificate" { expired } else { "tls-server.pem" };
        let token = if condition == "auth" { [1; 32] } else { [9; 32] };
        let main = Exit::with("main", certificate, token, 0).await;
        let (backup, names) = (Exit::start("backup").await, Names::default());
        let lines = [line("main", "uu", main.port), line("backup", "cloudflare", backup.port)];
        let policy = if condition == "locked" { "locked" } else { "preferUU" };
        let network = network(&lines, &names, json!({"routePolicy": policy}));
        match condition {
            "locked" => main.stop().await,
            "target" => main.set(|behaviour| _ = behaviour.refused.insert("github.com".into(), status::NOT_ALLOWED)),
            _ => {}
        }
        let (answer, watch) = post(&network, &target("github.com", 443), "one").await;
        let fault = answer.unwrap_err();
        assert_eq!((fault.code(), fault.stage.as_deref()), (code, Some(stage)), "{condition}");
        assert_eq!(watch.path()["routeID"], "main");
        assert!(backup.business().is_empty() && names.asked().is_empty() && bodies(&main).is_empty());
        let route = sample(&network, "main");
        if condition == "target" {
            // 目标的错误不说明线路有问题。
            assert_eq!(route.get("healthy"), None);
        } else {
            assert_eq!((&route["healthy"], &route["code"]), (&json!(false), &json!(code)));
        }
    }
}

/// 出口已经收到目标之后线路中断。目标可能已被访问，不能再从备用线路提交一次。
#[tokio::test]
async fn a_break_after_the_target_is_final() {
    let (main, backup, names) = (Exit::start("main").await, Exit::start("backup").await, Names::default());
    let relay = Relay::start(&main).await;
    let lines = [line("main", "uu", relay.port), line("backup", "cloudflare", backup.port)];
    let network = network(&lines, &names, json!({"routePolicy": "preferUU"}));
    main.hold(Step::Request);
    let github = target("github.com", 443);
    let ((answer, watch), ()) = tokio::join!(post(&network, &github, "never"), async {
        main.received(Seen::Open("github.com:443".into())).await;
        relay.cut();
    });
    let fault = answer.unwrap_err();
    assert_eq!((fault.code(), fault.stage.as_deref()), ("ECONNRESET", Some("OPEN/RESULT")));
    assert_eq!(
        (watch.stages(), watch.path()["routeID"].clone()),
        (vec!["TCP/TLS", "AUTH", "OPEN/RESULT"], json!("main"))
    );
    assert!(backup.business().is_empty());

    // 同样的中断发生在提交目标之前，可以换线。
    main.drained().await;
    main.hold(Step::Auth);
    let ((answer, _), ()) = tokio::join!(post(&network, &github, "once"), async {
        main.occupied(|sessions| sessions == 1).await;
        relay.cut();
    });
    assert_eq!(answer.as_deref(), Ok("backup"));
    assert_eq!((main.opened().len(), bodies(&backup)), (1, vec![b"once".to_vec()]));
    main.hold(None);
}

/// 组件在认证途中重启，这条连接注定作废。目标不能经它收到请求，改由另一条线路提交。
#[tokio::test]
async fn a_restart_during_authentication_spares_the_target() {
    let (main, backup, names) = (Exit::start("main").await, Exit::start("backup").await, Names::default());
    let lines = [line("main", "uu", main.port), line("backup", "cloudflare", backup.port)];
    let network = network(&lines, &names, json!({"routePolicy": "preferUU"}));
    main.hold(Step::Auth);
    let github = target("github.com", 443);
    let ((answer, _), ()) = tokio::join!(post(&network, &github, "once"), async {
        main.occupied(|sessions| sessions == 1).await;
        network.update(vec![lines[0].status(json!({"componentGeneration": 2}))]);
        main.hold(None);
    });
    assert_eq!(answer.as_deref(), Ok("backup"));
    main.drained().await;
    assert!(main.business().is_empty());
    assert_eq!(bodies(&backup), [b"once"]);
    // 旧连接的结果与新的组件无关。
    assert!(sample(&network, "main").get("healthy").is_none());
}

/// 一条线路接受连接却不应答。它的探测和建链各自只能用掉一份时间，备用线路仍在期限内接通。
#[tokio::test]
async fn a_silent_line_cannot_use_up_the_budget_of_the_others() {
    let (silent, good, names) = (Exit::start("silent").await, Exit::start("good").await, Names::default());
    silent.hold(Step::Accept);
    let lines = [line("one", "tcp", silent.port), line("two", "tcp", good.port)];
    let network = network(&lines, &names, json!({"connectMs": 9000}));
    bind(&network);
    silent.occupied(|sessions| sessions > 0).await;
    let (watch, signal) = (Recorder::default(), Abort::new());
    let started = Tick::now();
    let limit = Duration::from_secs(9);
    let github = target("github.com", 443);
    let opening = network.tcp(&github, Purpose::Business, &signal, started + limit, &watch);
    let ready = tokio::time::timeout(limit, opening).await.expect("超过总期限").unwrap();
    assert_eq!(exchange(&ready.hand_over().unwrap(), "once").await.as_deref(), Ok("good"));
    assert_eq!(network.sample()["activeRouteID"], "two");
    assert_eq!(bodies(&good), [b"once"]);
    // 被业务抢占的探测不留下结论；随后的建链超时才说明线路不通。
    let one = sample(&network, "one");
    assert_eq!((&one["code"], &one["stage"]), (&json!("ETIMEDOUT"), &json!("TCP/TLS")));
}

/// 外层拨号地址不受固定目标的编码限制。出口只接受一条连接时，探测不与业务争用。
#[tokio::test]
async fn a_single_connection_exit_serves_business_and_probes_in_turn() {
    let (exit, names) = (Exit::with("exit", "tls-server.pem", [9; 32], 1).await, Names::default());
    let network = network(&[line("plain", "tcp", exit.port).host("::ffff:127.0.0.1")], &names, json!({}));
    bind(&network);
    settled(&network, "plain", healthy).await;
    exit.drained().await;
    for body in ["one", "two", "three"] {
        assert_eq!(post(&network, &target("github.com", 443), body).await.0.as_deref(), Ok("exit"));
        exit.drained().await;
    }
    assert_eq!(bodies(&exit), [&b"one"[..], b"two", b"three"]);
}

/// 每条业务都带着建链状态，嵌套的 future 过大会占满内存和线程栈。各入口还要能放进独立的任务。
#[tokio::test]
async fn opening_stays_small() {
    fn measure(future: impl Future + Send) -> usize {
        size_of_val(&future)
    }
    let (exit, names) = (Exit::start("exit").await, Names::default());
    let network = network(&[line("plain", "tcp", exit.port)], &names, json!({}));
    let (destination, signal, watch) = (target("a.test", 1), Abort::new(), Recorder::default());
    let request = Request::Udp(destination.target.clone());
    let context = Context { host: "192.0.2.1", port: 53, protocol: Transport::Udp, app: None, component: None };
    let sizes = [
        measure(network.tcp(&destination, Purpose::Business, &signal, Tick::now(), &watch)),
        measure(network.datagrams(&request, &destination, &signal, &watch)),
        measure(network.answer_dns(&[], &context, &signal)),
    ];
    assert!(sizes.iter().all(|size| *size < 12 * 1024), "{sizes:?} 字节");
}
