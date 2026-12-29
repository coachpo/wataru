//! 新连接的判定：规则次序、来源、入口与预览。

use super::{
    super::{config::Listeners, decider::Report, preview::evaluate},
    *,
};
use std::{cell::Cell, time::Duration};
use tokio::{sync::oneshot, time::advance};

fn rules(rules: Value) -> Value {
    json!({ "mode": "proxy", "rules": rules })
}

/// 从预览入口判定同一份配置。
fn preview(config: &Value, request: Value) -> Value {
    let mut request = request;
    request["config"] = config.clone();
    evaluate(&request.to_string(), false).unwrap()
}

fn app(process: &str) -> Owner {
    Owner { process: Some(process.to_owned()), ..Owner::default() }
}

/// 由套接字确认的应用。
fn confirmed(process: &str, pid: i64) -> Owner {
    Owner { pid: Some(pid), origin_status: Some("socket".to_owned()), ..app(process) }
}

fn status(status: &str) -> Owner {
    Owner { origin_status: Some(status.to_owned()), ..Owner::default() }
}

fn now(owner: Owner) -> LocalBoxFuture<'static, Owner> {
    std::future::ready(owner).boxed_local()
}

#[tokio::test(flavor = "local")]
async fn selected_names_get_virtual_addresses_in_both_families_that_lead_back_to_the_name() {
    let rules = rules(json!([rule("keyword", "Admin", "b"), rule("suffix", "app.test", "a")]));
    let lab = Lab::new(plan(json!({ "profile": rules })));
    let four = lab.resolve("Admin.App.test", A).await.unwrap();
    let six = lab.resolve("admin.app.test", AAAA).await.unwrap();
    assert!(four.starts_with("198.18.") || four.starts_with("198.19."), "{four}");
    assert!(six.starts_with("fd7a:7761:7461:7275:"), "{six}");
    let again = lab.exchange("admin.app.test", A, 200).await.unwrap();
    assert_eq!((word(&again, 0), address(&again)), (200, Some(four.clone())));
    assert_eq!(lab.resolve("otherapp.test", A).await, None);
    assert_eq!(lab.resolve("app.test", 65).await.unwrap(), "NODATA");
    for (id, address) in [(0, &four), (1, &six)] {
        assert_eq!(lab.open(id, address).await, proxied(12002, "admin.app.test"));
    }
    let bare = lab.resolve("app.test", A).await.unwrap();
    assert_eq!(port(&lab.open(3, &bare).await), Some(12001));
    let matched: Vec<_> = lab.events().iter().map(|event| event["ruleID"].clone()).collect();
    assert_eq!(matched, ["keyword", "keyword", "suffix"]);
    let log = json!(lab.events()).to_string();
    for private in ["app.test", "12002", "192.0"] {
        assert!(!log.contains(private), "{private}");
    }
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn expired_unallocated_and_unselected_addresses_are_never_ordinary_targets() {
    let lab = Lab::new(plan(json!({})));
    let known = lab.resolve("app.test", A).await.unwrap();
    assert_eq!(port(&lab.open(1, &known).await), Some(12001));
    advance(Duration::from_secs(31)).await;
    for (address, reason) in [
        (&*known, "stale_fake"),
        ("198.18.0.1", "stale_fake"),
        ("fd7a:7761:7461:7275::2", "stale_fake"),
        ("127.1.2.3", "loop"),
        ("::ffff:127.0.0.1", "loop"),
        ("::1", "loop"),
        ("fe80::1", "loop"),
        ("224.0.0.251", "loop"),
        ("203.0.113.1", "loop"),
        ("192.0.3.2", "outside"),
    ] {
        assert_eq!(lab.open(2, address).await, Action::Reject, "{address}");
        assert_eq!(
            lab.last(),
            json!({ "event": "decision", "id": 2, "action": "reject", "reason": reason }),
            "{address}"
        );
    }
    assert_ne!(lab.resolve("other.app.test", A).await.unwrap(), known);
    assert_eq!(lab.resolve("app.test", A).await.unwrap(), known);
    let trailing = [query("app.test", A, 8), vec![0]].concat();
    for packet in [&[1][..], &[], &trailing] {
        assert_eq!(lab.decider.dns(8, packet, &|| true).await, None);
    }

    let plain = Lab::new(plan(json!({ "fakeIP": false })));
    assert_eq!(plain.resolve("app.test", A).await, None);
    assert_eq!(plain.open(1, &known).await, Action::Reject);
}

/// 映射写法就是同一个 IPv4 目标，不能借它绕过接管范围和地址族。
#[tokio::test(flavor = "local")]
async fn a_mapped_address_is_the_ipv4_target() {
    let lab = Lab::new(plan(json!({ "physical6": null, "defaultEntry": "direct" })));
    assert_eq!(lab.open(1, "::ffff:192.0.2.9").await, Action::Direct { target: "192.0.2.9".parse().unwrap() });
}

#[tokio::test(flavor = "local")]
async fn only_an_explicit_direct_rule_resolves_and_only_through_eligible_servers() {
    let answers = Rc::new(RefCell::new(vec!["127.0.0.1", "192.0.2.17", "198.18.12.2", "203.0.113.1"]));
    let upstream = answers.clone();
    let mut calls = Lookups::default();
    let servers = json!(["127.0.0.1", "198.18.0.1", "192.0.2.1", "203.0.113.53", "fe80::1%en0", "dns.test"]);
    let rules = rules(json!([rule("domain", "direct.app.test", "direct")]));
    let lab = Lab::with(plan(json!({ "physicalDNS": servers, "profile": rules })), |host| {
        calls = resolving(host, move || {
            let addresses = upstream.borrow().iter().map(|address| address.parse().unwrap()).collect();
            std::future::ready(Some(addresses)).boxed_local()
        });
    });
    let four = lab.resolve("direct.app.test", A).await.unwrap();
    let other = lab.resolve("app.test", A).await.unwrap();
    assert_eq!(port(&lab.open(1, &other).await), Some(12001));
    assert!(calls.borrow().is_empty());
    assert_eq!(lab.open(2, &four).await, Action::Reject);
    let expected = ("direct.app.test".to_owned(), Family::V4, vec!["203.0.113.53".parse().unwrap()]);
    assert_eq!(*calls.borrow(), [expected]);
    let refused = json!({
        "event": "decision", "id": 2, "action": "reject", "reason": "loop", "ruleID": "domain", "entryID": "direct",
    });
    assert_eq!(lab.last(), refused);

    answers.replace(vec!["203.0.113.9"]);
    assert_eq!(lab.open(3, &four).await, Action::Direct { target: "203.0.113.9".parse().unwrap() });
    let six = lab.resolve("direct.app.test", AAAA).await.unwrap();
    assert_eq!(lab.open(4, &six).await, Action::Reject);
    answers.replace(vec!["2001:db9::1"]);
    assert_eq!(lab.open(5, &six).await, Action::Direct { target: "2001:db9::1".parse().unwrap() });
    assert_eq!(calls.borrow().len(), 4);

    let mut unused = Lookups::default();
    let config = plan(json!({ "defaultEntry": "direct", "physicalDNS": [], "physical4": null }));
    let isolated = Lab::with(config, |host| unused = resolved(host, &["203.0.113.9"]));
    assert_eq!(isolated.open(6, "192.0.2.2").await, Action::Reject);
    assert_eq!(isolated.last()["reason"], "loop");
    let six = isolated.resolve("app.test", AAAA).await.unwrap();
    assert_eq!(isolated.open(7, &six).await, Action::Reject);
    assert_eq!(isolated.last()["reason"], "dns_failed");
    assert!(unused.borrow().is_empty());
}

#[tokio::test(flavor = "local")]
async fn the_first_enabled_rule_wins_and_a_missing_owner_cannot_bypass_a_forced_one() {
    let mut disabled = rule("ip", "192.0.2.2", "b");
    disabled["enabled"] = false.into();
    let rules = rules(json!([
        disabled,
        rule("port", "80-81", "b"),
        rule("bundle", "com.example.One", "b"),
        rule("process", "Demo", "a"),
        rule("cidr", "2001:db8::/48", "direct"),
    ]));
    let source = Rc::new(RefCell::new(Owner::default()));
    let current = source.clone();
    let mut calls = Rc::default();
    let lab = Lab::with(plan(json!({ "defaultEntry": "direct", "profile": rules })), |host| {
        calls = identify(host, move |_| now(current.borrow().clone()));
    });
    assert_eq!(port(&lab.open_port(1, "192.0.2.2", 81).await), Some(12002));
    assert!(calls.borrow().is_empty(), "先命中的规则不需要来源");
    assert_eq!(lab.open(2, "192.0.2.2").await, Action::Reject);
    assert_eq!(lab.last()["reason"], "owner_unknown");
    source.replace(app("Demo"));
    assert_eq!(lab.open(3, "192.0.2.2").await, Action::Reject);
    let bundled = |bundle: &str, process: &str| Owner { bundle: Some(bundle.to_owned()), ..app(process) };
    source.replace(bundled("com.example.One", "Demo"));
    assert_eq!(port(&lab.open(4, "192.0.2.2").await), Some(12002));
    source.replace(bundled("different", "Demo"));
    assert_eq!(port(&lab.open(5, "2001:db8::12").await), Some(12001));
    source.replace(bundled("different", "different"));
    assert_eq!(lab.open(6, "2001:db8::12").await, Action::Direct { target: "2001:db8::12".parse().unwrap() });
    assert_eq!(lab.last()["ruleID"], "cidr");
    assert_eq!(*calls.borrow(), [2, 3, 4, 5, 6], "每条连接只查询一次");
    let log = json!(lab.events()).to_string();
    for private in ["Demo", "example", "192.0"] {
        assert!(!log.contains(private), "{private}");
    }
}

#[tokio::test(flavor = "local")]
async fn preview_and_connections_share_the_order_of_addresses_and_offline_categories() {
    let rules =
        rules(json!([rule("ip", "8.8.8.8", "a"), rule("geosite", "foreign", "b"), rule("geoip", "foreign", "b")]));
    let config = plan(json!({
        "domains": ["github.com"], "networks": ["1.1.1.1/32", "8.8.8.8/32"], "profile": rules,
    }));
    let lab = Lab::new(config.clone());
    let virtual_address = lab.resolve("github.com", A).await.unwrap();
    for (id, host, address, expected) in [
        (1, "8.8.8.8", "8.8.8.8", "ip"),
        (2, "1.1.1.1", "1.1.1.1", "geoip"),
        (3, "github.com", &*virtual_address, "geosite"),
    ] {
        let plan = preview(&config, json!({ "host": host, "port": 443 }));
        assert!(port(&lab.open(id, address).await).is_some(), "{host}");
        assert_eq!(plan["ruleID"], expected);
        for field in ["entryID", "ruleID"] {
            assert_eq!(plan[field], lab.last()[field], "{host}");
        }
    }
}

#[tokio::test(flavor = "local")]
async fn only_an_unreachable_listener_permits_the_next_entry_and_affects_health() {
    let groups = json!([{ "id": "both", "mode": "fallback", "members": ["a", "b"] }]);
    let config = plan(json!({ "defaultEntry": "group:both", "groups": groups }));
    let lab = Lab::with(config, |host| host.clock.now = Rc::new(|| 10.0));
    let report = |id, port, success, unavailable| {
        lab.decider.report(&Report { id, port, success, latency_ms: 42, unavailable });
    };
    let both = Action::Proxy { port: 12001, target: "192.0.2.2".to_owned(), alternatives: vec![12002] };
    assert_eq!(lab.open(1, "192.0.2.2").await, both);
    report(1, 12001, false, false);
    report(1, 12002, true, false);
    assert_eq!(lab.events_named("result").len(), 1, "目标错误之后不再接受后备入口的结果");
    assert_eq!(port(&lab.open(2, "192.0.2.2").await), Some(12001));
    report(2, 12002, true, false);
    assert_eq!(lab.events_named("result").len(), 1, "还没有轮到的入口不能报告");
    report(2, 12001, false, true);
    report(2, 12002, true, false);
    assert_eq!(port(&lab.open(3, "192.0.2.2").await), Some(12002));
    report(3, 12002, false, true);
    assert_eq!(lab.open(4, "192.0.2.2").await, Action::Reject);
    assert_eq!(lab.last()["reason"], "no_entry");
}

/// 直连的结果以端口 0 报告，逾期的结果不再采用。
#[tokio::test(flavor = "local")]
async fn dial_results_belong_to_one_recent_connection() {
    let time = Rc::new(Cell::new(0.0));
    let clock = time.clone();
    let lab = Lab::with(plan(json!({ "defaultEntry": "direct" })), |host| {
        host.clock.now = Rc::new(move || clock.get());
    });
    let direct = |id| Report { id, port: 0, success: true, latency_ms: 7, unavailable: false };
    lab.open(1, "192.0.2.2").await;
    lab.open(2, "192.0.2.2").await;
    time.set(119_999.0);
    lab.decider.report(&direct(1));
    let expected = json!({ "event": "result", "id": 1, "entryID": "direct", "success": true, "latencyMs": 7 });
    assert_eq!(lab.last(), expected);
    time.set(120_000.0);
    lab.decider.report(&direct(1));
    lab.decider.report(&direct(2));
    lab.decider.report(&direct(3));
    assert_eq!(lab.events_named("result").len(), 1);
}

#[tokio::test(flavor = "local")]
async fn invalid_selectors_foreign_endpoints_and_conflicting_scopes_never_become_ready() {
    let mut routed = rule("ip", "192.0.2.2", "b");
    routed["routeID"] = "other".into();
    let mut unnamed = rule("ip", "192.0.2.2", "b");
    unnamed["id"] = "with space".into();
    let mut undecided = rule("ip", "192.0.2.2", "b");
    undecided["enabled"] = "yes".into();
    let mut misdirected = rule("ip", "192.0.2.2", "direct");
    misdirected["endpointID"] = "b".into();
    let disguised = json!({ "id": "x", "type": "port", "value": "1", "action": "proxy", "endpointID": "direct" });
    let profiles = [
        json!([rule("port", "90-80", "b")]),
        json!([rule("port", "0", "b")]),
        json!([rule("port", "65536", "b")]),
        json!([rule("port", "1-2-3", "b")]),
        json!([rule("bundle", "", "b")]),
        json!([rule("process", "a\0b", "b")]),
        json!([rule("app", "com.example", "b")]),
        json!([rule("ip", "192.0.2.0/24", "b")]),
        json!([rule("geoip", "moon", "b")]),
        json!([rule("ip", "192.0.2.1", "missing")]),
        json!([rule("port", "1", "b"), rule("port", "2", "b")]),
        json!([routed]),
        json!([unnamed]),
        json!([undecided]),
        json!([misdirected]),
        json!([disguised]),
    ];
    let mut changes = vec![
        json!({ "defaultEntry": "missing" }),
        json!({ "entries": [{ "id": "a", "host": "192.0.2.3", "port": 80 }] }),
        json!({ "entries": [{ "id": "a", "port": 0 }] }),
        json!({ "entries": [{ "id": "a", "port": 80 }, { "id": "b", "port": 80 }] }),
        json!({ "entries": [{ "id": "a", "port": 80 }, { "id": "a", "port": 81 }] }),
        json!({ "entries": [{ "id": "a", "port": 80 }, { "id": "direct", "port": 81 }] }),
        json!({ "entries": [{ "id": "a", "port": 80 }, { "id": "group:a", "port": 81 }] }),
        json!({ "entries": [{ "id": "a", "port": 80 }, { "id": "a b", "port": 81 }] }),
        json!({ "networks": ["127.0.0.1"] }),
        json!({ "networks": ["192.0.2.0/24"], "exclude": ["192.0.2.12"] }),
        json!({ "networks": ["198.18.0.0/15"] }),
        json!({ "networks": ["fd7a:7761:7461:7275::/64"] }),
        json!({ "exclude": ["198.18.0.0/16"] }),
        json!({ "exclude": ["fe80::1%en0"] }),
        json!({ "domains": ["localhost"] }),
        json!({ "domains": ["example.localhost"] }),
        json!({ "domains": ["test"] }),
        json!({ "exclude": ["relay.app.test"] }),
        json!({ "profilePath": "relative.json" }),
        json!({ "activity": true, "dnsControlPath": "relative.json" }),
        json!({ "profile": { "mode": "direct", "rules": [] } }),
    ];
    changes.extend(profiles.map(|rules| json!({ "profile": { "rules": rules } })));
    for change in changes {
        assert!(Lab::try_new(plan(change.clone()), |_| {}).is_err(), "{change}");
    }
    // 停用的规则只占用标识，内容不完整也不妨碍其他规则。
    let unfinished = json!([{ "id": "draft", "enabled": false }, rule("port", "443", "b")]);
    assert!(Lab::try_new(plan(json!({ "profile": { "rules": unfinished } })), |_| {}).is_ok());
}

/// 运行清单放在 `folder` 的 `active` 里。
fn listed(folder: &Folder, changes: Value) -> Value {
    let mut config = plan(changes);
    config["activePath"] = json!(folder.file("active"));
    config
}

const BOTH: &str = r#"[{"id":"a","port":12001},{"id":"b","port":12002}]"#;

#[tokio::test(flavor = "local")]
async fn revoking_a_listener_affects_new_connections_and_a_replacement_port_gets_nothing() {
    let folder = Folder::new();
    let groups = json!([{ "id": "both", "mode": "balance", "members": ["a", "b"] }]);
    let config = listed(
        &folder,
        json!({
            "defaultEntry": "group:both", "groups": groups, "exclude": ["bootstrap.test"],
            "profile": rules(json!([rule("port", "80", "a")])),
        }),
    );
    let lab = Lab::new(config);
    assert_eq!(lab.open(1, "192.0.2.2").await, Action::Reject);
    assert_eq!(lab.last()["reason"], "no_entry");
    folder.publish("active", BOTH);
    assert_eq!(port(&lab.open(2, "192.0.2.2").await), Some(12001));
    folder.publish("active", r#"[{"id":"a","port":11000},{"id":"b","port":12002}]"#);
    assert_eq!(lab.open_port(3, "192.0.2.2", 80).await, Action::Reject);
    let refused = json!({ "event": "decision", "id": 3, "action": "reject", "reason": "no_entry", "ruleID": "port" });
    assert_eq!(lab.last(), refused);
    for id in [4, 5] {
        assert_eq!(lab.open(id, "192.0.2.2").await, proxied(12002, "192.0.2.2"));
    }
    lab.decider.report(&Report { id: 2, port: 12001, success: true, latency_ms: 8, unavailable: false });
    let result = json!({ "event": "result", "id": 2, "entryID": "a", "success": true, "latencyMs": 8 });
    assert_eq!(lab.last(), result);
    folder.publish("active", "{invalid");
    assert_eq!(lab.open(6, "192.0.2.2").await, Action::Reject);
    folder.publish("active", BOTH);
    assert_eq!(port(&lab.open_port(7, "192.0.2.2", 80).await), Some(12001));
}

/// 协议栈在每次拨号前再按同一份清单核对端口。
#[test]
fn a_port_may_be_dialed_only_while_its_own_entry_is_listed() {
    let folder = Folder::new();
    let config = serde_json::from_value(listed(&folder, json!({}))).unwrap();
    let listeners = Listeners::new(&config);
    assert!(!listeners.allows(12001), "没有清单时不能拨号");
    for (content, allowed) in [
        (BOTH, [true, true]),
        (r#"[{"id":"b","port":12002}]"#, [false, true]),
        (r#"[{"id":"a","port":12002},{"id":"b","port":12001}]"#, [false, false]),
        (r#"[{"id":"new","port":12003}]"#, [false, false]),
        ("[]", [false, false]),
        ("{}", [false, false]),
    ] {
        folder.publish("active", content);
        assert_eq!([12001, 12002].map(|port| listeners.allows(port)), allowed, "{content}");
        assert!(!listeners.allows(12003), "{content}");
    }
}

/// 助手中途退出时，强制的应用规则不能变成默认直连。
#[tokio::test(flavor = "local")]
async fn a_lost_attribution_pipe_refuses_instead_of_falling_through() {
    let folder = Folder::new();
    let helper = folder.helper("exit 0");
    let rules = rules(json!([rule("process", "Demo", "b")]));
    let lab = Lab::new(plan(json!({ "defaultEntry": "direct", "ownerHelper": helper, "profile": rules })));
    let (first, second) = tokio::join!(lab.open(1, "192.0.2.2"), lab.open(2, "192.0.2.2"));
    let third = lab.open(3, "192.0.2.2").await;
    assert_eq!([first, second, third], [Action::Reject, Action::Reject, Action::Reject]);
    assert_eq!(lab.events().len(), 3);
    assert!(lab.events().iter().all(|event| event["reason"] == "owner_unknown"));
}

/// 控制台核实过的监听进程，PID 依次为 800、801。
fn guarded(changes: Value) -> Value {
    let mut config = plan(changes);
    config["protectForwarders"] = true.into();
    config["workerProof"] = json!([
        { "id": "a", "pid": 800, "openedAtMs": 1111 }, { "id": "b", "pid": 801, "openedAtMs": 1111 },
    ]);
    config
}

#[tokio::test(flavor = "local")]
async fn protection_identifies_the_origin_before_any_rule_or_default_applies() {
    let by_id = |id: u64| {
        now(match id {
            1 => status("forwarder"),
            2 => Owner::default(),
            3 => confirmed("Browser", 200),
            5 => confirmed("node", 801),
            _ => status("socket"),
        })
    };
    let (mut calls, mut lookups) = (Rc::default(), Lookups::default());
    let config = guarded(json!({ "profile": rules(json!([rule("port", "443", "direct")])) }));
    let lab = Lab::with(config, |host| {
        calls = identify(host, by_id);
        lookups = resolved(host, &["198.51.100.1"]);
    });
    let address = lab.resolve("app.test", A).await.unwrap();
    for id in [1, 2, 4, 5] {
        assert_eq!(lab.open(id, &address).await, Action::Reject, "{id}");
    }
    assert!(lookups.borrow().is_empty());
    let reasons: Vec<_> = lab.events().iter().map(|event| event["reason"].clone()).collect();
    assert_eq!(reasons, ["loop", "owner_unknown", "owner_unknown", "loop"]);
    assert_eq!(lab.open(3, &address).await, Action::Direct { target: "198.51.100.1".parse().unwrap() });
    assert_eq!(calls.borrow().len(), 5);

    let shown = Lab::with(guarded(json!({ "activity": true })), |host| _ = identify(host, by_id));
    shown.open(5, &address).await;
    settle().await;
    let origins = shown.events_named("origin");
    assert_eq!(origins.len(), 1);
    assert_eq!(origins[0]["originStatus"], "forwarder");
    assert!(origins[0].get("process").is_none() && origins[0].get("pid").is_none());

    // 只给出其中一项也要保护；两项同时存在时，每个入口都要有恰好一条有效的证明。
    let proof = |id: &str, pid: i64, opened: i64| json!({ "id": id, "pid": pid, "openedAtMs": opened });
    for invalid in [
        json!({ "workerProof": null }),
        json!({ "workerProof": [] }),
        json!({ "workerProof": [proof("a", 800, 1111), proof("a", 800, 1111)] }),
        json!({ "workerProof": [proof("a", -1, 1111), proof("b", 801, 1111)] }),
        json!({ "workerProof": [proof("a", 800, 0), proof("b", 801, 1111)] }),
        json!({ "workerProof": [proof("a", 800, 1111), proof("c", 801, 1111)] }),
        json!({ "workerProof": [proof("a", 2_147_483_648, 1111), proof("b", 801, 1111)] }),
    ] {
        for protecting in [true, false] {
            let mut config = plan(invalid.clone());
            config["protectForwarders"] = protecting.into();
            assert!(Lab::try_new(config, |_| {}).is_err(), "{invalid}");
        }
    }
    assert!(Lab::try_new(plan(json!({ "protectForwarders": true })), |_| {}).is_err());
    let mut proven = guarded(json!({}));
    proven["protectForwarders"] = false.into();
    let lab = Lab::with(proven, |host| _ = identify(host, by_id));
    assert_eq!(lab.open(2, "192.0.2.2").await, Action::Reject);
    assert_eq!(lab.last()["reason"], "owner_unknown");
}

#[tokio::test(flavor = "local")]
async fn only_the_proven_listener_of_the_selected_entry_is_verified() {
    let folder = Folder::new();
    // 核验请求必须逐字段相符；对端端口 52002 得到错型的应答。
    let expected =
        r#"{"verifyPID":800,"srcIP":"127.0.0.1","srcPort":12001,"ip":"127.0.0.1","port":52000,"openedAtMs":1111}"#;
    let helper = folder.helper(&format!(
        r#"case "$q" in
            '{expected}') echo '{{"verified":true}}';;
            *'"port":52002'*) echo '{{}}';;
            *verifyPID*) echo '{{"verified":false}}';;
            *) echo '{{"originStatus":"socket","pid":200,"process":"Browser"}}';;
        esac"#
    ));
    folder.publish("active", BOTH);
    let mut config = guarded(json!({ "ownerHelper": helper }));
    config["activePath"] = json!(folder.file("active"));
    let lab = Lab::new(config);
    let (selected, verified) = tokio::join!(lab.open(1, "192.0.2.2"), lab.decider.verify(12001, 52000));
    assert_eq!(port(&selected), Some(12001));
    assert!(verified);
    assert!(!lab.decider.verify(12002, 52000).await);
    assert!(!lab.decider.verify(12003, 52000).await);
    assert!(!lab.decider.verify(12001, 52001).await);
    assert!(!lab.decider.verify(12001, 12001).await, "连接两端不能是同一个端口");
    assert!(!lab.decider.verify(12001, 0).await);
    folder.publish("active", "[]");
    assert!(!lab.decider.verify(12001, 52000).await);
    folder.publish("active", BOTH);
    assert!(lab.decider.verify(12001, 52000).await);
    assert!(!lab.decider.verify(12001, 52002).await);
}

/// 核对期间撤回了入口，核对的结论不再有效。
#[tokio::test(flavor = "local")]
async fn revoking_an_entry_while_it_is_being_verified_denies_it() {
    let folder = Folder::new();
    let helper =
        folder.helper(r#"printf '[]' > "${0%/*}/next"; mv "${0%/*}/next" "${0%/*}/active"; echo '{"verified":true}'"#);
    folder.publish("active", BOTH);
    let mut config = guarded(json!({ "ownerHelper": helper }));
    config["activePath"] = json!(folder.file("active"));
    let lab = Lab::new(config);
    assert!(!lab.decider.verify(12001, 52000).await);
    assert_eq!(fs::read(folder.file("active")).unwrap(), b"[]");
}

#[tokio::test(flavor = "local")]
async fn activity_is_opt_in_and_late_attribution_neither_blocks_nor_relabels() {
    let (release, pending) = oneshot::channel::<Owner>();
    let pending = Cell::new(Some(pending));
    let answer = move |id| {
        if id == 1 {
            let pending = pending.take().unwrap();
            return async move { pending.await.unwrap() }.boxed_local();
        }
        now(Owner { bundle: Some("invalid command".to_owned()), ..app("/private/hidden") })
    };
    let groups = json!([{ "id": "both", "mode": "balance", "members": ["a", "b"] }]);
    let config = plan(json!({ "activity": true, "defaultEntry": "group:both", "groups": groups }));
    let mut calls = Rc::default();
    let lab = Lab::with(config, |host| calls = identify(host, answer));
    let address = lab.resolve("device.app.test", A).await.unwrap();
    let first = lab.open(1, &address).now_or_never();
    assert!(port(&first.expect("展示来源不能拖住判定")).is_some());
    lab.open(2, "192.0.2.2").await;
    settle().await;
    let mut second = json!({
        "event": "origin", "id": 2, "host": "192.0.2.2", "ip": "192.0.2.2", "port": 443, "dnsMethod": "ip",
        "sourceIP": "192.0.2.1", "sourcePort": 52000, "groupID": "group:both",
    });
    assert_eq!(lab.events_named("origin"), [second.clone()]);
    let first = Owner {
        process: Some("First App".to_owned()),
        bundle: Some("org.example.First".to_owned()),
        pid: Some(987),
        process_path: Some("/private/bin/First App".to_owned()),
        signing_id: Some("org.example.First".to_owned()),
        parent_bundle: Some("org.example.Parent".to_owned()),
        app_name: Some("First App".to_owned()),
        origin_status: Some("socket".to_owned()),
    };
    release.send(first).unwrap();
    settle().await;
    let expected = json!({
        "event": "origin", "id": 1, "host": "device.app.test", "port": 443, "ip": address, "dnsMethod": "proxy",
        "sourceIP": "192.0.2.1", "sourcePort": 52000, "groupID": "group:both", "originStatus": "socket",
        "process": "First App", "bundle": "org.example.First", "signingID": "org.example.First",
        "parentBundle": "org.example.Parent", "pid": 987, "processPath": "/private/bin/First App",
        "appName": "First App",
    });
    // 字段的次序也相同。
    assert_eq!(lab.last().to_string(), expected.to_string());
    let log = json!(lab.events()).to_string();
    for private in ["hidden", "invalid command"] {
        assert!(!log.contains(private), "{private}");
    }

    // 拒绝和没有组的连接也有来源，但不说明由谁解析。
    lab.open(3, "192.0.3.2").await;
    settle().await;
    second = json!({
        "event": "origin", "id": 3, "host": "192.0.3.2", "ip": "192.0.3.2", "port": 443, "dnsMethod": "none",
        "sourceIP": "192.0.2.1", "sourcePort": 52000,
    });
    assert_eq!(lab.last(), second);
    assert_eq!(*calls.borrow(), [1, 2, 3]);

    let mut unused = Rc::default();
    let silent = Lab::with(plan(json!({})), |host| unused = identify(host, |_| now(app("Demo"))));
    silent.open(4, "192.0.2.2").await;
    settle().await;
    assert!(unused.borrow().is_empty());
    assert!(silent.events_named("origin").is_empty());
}

/// 不合格的来源字段逐项丢弃，不影响其余字段。
#[tokio::test(flavor = "local")]
async fn origin_fields_that_could_carry_commands_or_control_characters_are_dropped() {
    let odd = Owner {
        process: Some(" ".to_owned()),
        bundle: Some("x".repeat(256)),
        pid: Some(0),
        process_path: Some("relative".to_owned()),
        signing_id: Some("org.example".to_owned()),
        parent_bundle: Some(String::new()),
        app_name: Some("a\nb".to_owned()),
        origin_status: Some("guessed".to_owned()),
    };
    let long = Owner {
        process: Some("x".repeat(256)),
        pid: Some(1),
        process_path: Some(format!("/{}", "x".repeat(1024))),
        app_name: Some("a/b".to_owned()),
        ..Owner::default()
    };
    let config = plan(
        json!({ "activity": true, "defaultEntry": "direct", "dns": { "mode": "custom", "upstreams": ["203.0.113.54"] } }),
    );
    let lab = Lab::with(config, |host| {
        resolved(host, &["198.51.100.1"]);
        identify(host, move |id| now(if id == 1 { odd.clone() } else { long.clone() }));
    });
    let address = lab.resolve("app.test", A).await.unwrap();
    for (id, field, value) in [(1, "signingID", json!("org.example")), (2, "pid", json!(1))] {
        lab.open(id, &address).await;
        settle().await;
        let mut expected = json!({
            "event": "origin", "id": id, "host": "app.test", "port": 443, "ip": address, "dnsMethod": "custom",
            "sourceIP": "192.0.2.1", "sourcePort": 52000, "resolvedIP": "198.51.100.1",
        });
        expected[field] = value;
        assert_eq!(lab.last(), expected);
    }
}

#[tokio::test(flavor = "local")]
async fn hot_overrides_apply_to_new_connections_and_a_rejected_version_keeps_the_old_table() {
    let folder = Folder::new();
    let publish = |rules: Value| folder.publish("profile", json!({ "mode": "proxy", "rules": rules }).to_string());
    let (release, pending) = oneshot::channel::<Owner>();
    let pending = async move { pending.await.unwrap() }.boxed_local().shared();
    let mut calls = Rc::default();
    let config = plan(json!({
        "profile": rules(json!([rule("process", "Demo", "b")])), "profilePath": folder.file("profile"), "activity": true,
    }));
    let lab = Lab::with(config, |host| calls = identify(host, move |_| pending.clone().boxed_local()));
    let first = lab.open(1, "192.0.2.2");
    let rest = async {
        settle().await;
        publish(json!([{ "id": "deny", "type": "port", "value": "443", "action": "reject" }]));
        assert_eq!(lab.open(2, "192.0.2.2").await, Action::Reject);
        release.send(app("Demo")).unwrap();
    };
    let (first, ()) = tokio::join!(first, rest);
    assert_eq!(port(&first), Some(12002), "已经在等待来源的连接仍按旧规则判定");
    assert_eq!(calls.borrow().len(), 2);
    settle().await;
    assert_eq!(lab.events_named("origin").iter().filter(|event| event["process"] == "Demo").count(), 2);
    publish(json!([rule("port", "443", "unknown")]));
    assert_eq!(lab.open(3, "192.0.2.2").await, Action::Reject);
    assert_eq!(lab.open(4, "192.0.2.2").await, Action::Reject);
    folder.publish("profile", r#"{"mode":"proxy","rules":[],"defaultEntry":"direct"}"#);
    assert_eq!(lab.open(5, "192.0.2.2").await, Action::Reject);
    publish(json!([rule("port", "443", "b")]));
    assert_eq!(port(&lab.open(6, "192.0.2.2").await), Some(12002));
    // 文件消失不等于清空规则。
    fs::remove_file(folder.file("profile")).unwrap();
    assert_eq!(port(&lab.open(7, "192.0.2.2").await), Some(12002));
    folder.publish("profile", r#"{"rules":[]}"#);
    assert_eq!(port(&lab.open(8, "192.0.2.2").await), Some(12002));
    let adopted = |event: &Value| (event["id"].as_u64().unwrap(), event["ok"].as_bool().unwrap());
    let updates: Vec<_> = lab.events_named("profile").iter().map(adopted).collect();
    assert_eq!(updates, [(2, true), (3, false), (5, false), (6, true), (7, false), (8, false)]);

    let refusing = Lab::new(plan(json!({ "defaultEntry": "reject" })));
    assert_eq!(refusing.open(9, "192.0.2.2").await, Action::Reject);
    let refused = json!({ "event": "decision", "id": 9, "action": "reject", "reason": "default" });
    assert_eq!(refusing.last(), refused);
}

/// 归属工具只承认在连接之前启动的进程。换用新规则所花的时间不能算进连接的时间。
#[tokio::test(flavor = "local")]
async fn the_time_of_a_connection_is_taken_before_new_rules_are_compiled() {
    let folder = Folder::new();
    let config = plan(json!({ "profilePath": folder.file("profile") }));
    let config: Config = serde_json::from_value(config).unwrap();
    let (time, asked) = (Rc::new(Cell::new(1000)), Rc::new(Cell::new(0)));
    let mut host = Host::system(&config);
    let (clock, log) = (time.clone(), asked.clone());
    host.clock.wall = Rc::new(move || clock.get());
    host.identify = Rc::new(move |_, opened_at| {
        log.set(opened_at);
        now(app("Demo"))
    });
    // 编译完成才报告更新，时间此时已经过去。
    let compiled = move |event: Value| time.set(if event["event"] == "profile" { 9000 } else { time.get() });
    let decider = Decider::new(&config, host, Rc::new(compiled)).unwrap();
    folder.publish("profile", rules(json!([rule("process", "Demo", "b")])).to_string());
    let (source, target) = ("192.0.2.1:52000".parse().unwrap(), "192.0.2.2:443".parse().unwrap());
    assert_eq!(port(&decider.tcp(Connection { id: 1, source, target }, &|| true).await), Some(12002));
    assert_eq!(asked.get(), 1000);
}

const SOURCE: &str = "7d3c1c7e-6c1c-4b3c-9d55-0d3f1f0a6b11";
const REVISION: &str = "f2a0b1b4-2f35-4cf4-8f0f-0a9f3f1d2c33";

/// 发布只有一个来源的订阅快照，返回它的路径。规则依次为类型、值、策略和 no-resolve。
fn subscribe(folder: &Folder, rules: &[(&str, &str, &str, bool)], mapping: Value, allow_resolve: bool) -> PathBuf {
    let rules: Vec<_> = (1..)
        .zip(rules)
        .map(|(line, (kind, value, policy, no_resolve))| {
            json!({ "type": kind, "value": value, "policy": policy, "line": line, "noResolve": no_resolve })
        })
        .collect();
    let source = json!({
        "id": SOURCE, "allowResolve": allow_resolve, "mapping": mapping, "providers": [], "rules": rules,
    });
    folder.publish("sources", json!({ "version": 1, "revision": REVISION, "sources": [source] }).to_string());
    folder.file("sources")
}

#[tokio::test(flavor = "local")]
async fn local_rules_precede_subscriptions_which_only_select_configured_targets() {
    let folder = Folder::new();
    let rows = [("PROCESS-NAME", "Demo", "Service", false), ("SRC-PORT", "52000", "REJECT", false)];
    let path = subscribe(&folder, &rows, json!({ "Service": "b", "REJECT": "reject" }), false);
    let config = plan(json!({ "subscriptionsPath": path, "profile": rules(json!([rule("port", "80", "a")])) }));
    let mut calls = Rc::default();
    let lab = Lab::with(config, |host| calls = identify(host, |_| now(app("Demo"))));
    assert_eq!(port(&lab.open_port(1, "192.0.2.2", 80).await), Some(12001));
    assert!(calls.borrow().is_empty());
    assert_eq!(port(&lab.open(2, "192.0.2.2").await), Some(12002));
    assert_eq!(calls.borrow().len(), 1);
    let expected = json!({
        "event": "decision", "id": 2, "action": "proxy", "sourceID": SOURCE, "reason": "rule", "ruleID": "1",
        "entryID": "b",
    });
    assert_eq!(lab.last().to_string(), expected.to_string());

    let config = plan(json!({ "subscriptionsPath": path }));
    let ask = |source_port: u16| {
        preview(&config, json!({ "host": "192.0.2.2", "port": 443, "process": "Other", "srcPort": source_port }))
    };
    assert_eq!(ask(52000)["action"], "reject");
    assert_eq!(ask(51000)["entryID"], "a");
    let unmapped = Folder::new();
    let path = subscribe(&unmapped, &[("MATCH", "", "Missing", false)], json!({ "Missing": "unknown" }), false);
    assert!(Lab::try_new(plan(json!({ "subscriptionsPath": path })), |_| {}).is_err());
}

#[tokio::test(flavor = "local")]
async fn subscriptions_resolve_only_with_consent_and_direct_uses_the_same_answer() {
    let folder = Folder::new();
    let row = ("IP-CIDR", "203.0.113.0/24", "DIRECT", false);
    let mapping = json!({ "DIRECT": "direct" });
    let config = plan(json!({ "subscriptionsPath": subscribe(&folder, &[row], mapping.clone(), true) }));
    let plan_only = preview(&config, json!({ "host": "app.test", "port": 443 }));
    assert_eq!(plan_only, json!({ "action": "reject", "reason": "resolution_required" }));

    let denied = Folder::new();
    let path = subscribe(&denied, &[row], mapping.clone(), false);
    let refusal = Lab::try_new(plan(json!({ "subscriptionsPath": path })), |_| {}).err();
    assert_eq!(refusal, Some(Refusal("subscription_invalid")));

    let skipping = Folder::new();
    let path = subscribe(&skipping, &[(row.0, row.1, row.2, true)], mapping, false);
    let mut calls = Lookups::default();
    let lab = Lab::with(plan(json!({ "subscriptionsPath": path })), |host| calls = resolved(host, &["203.0.113.9"]));
    let address = lab.resolve("app.test", A).await.unwrap();
    assert_eq!(lab.open(1, &address).await, proxied(12001, "app.test"));
    assert!(calls.borrow().is_empty());

    let lab = Lab::with(config, |host| calls = resolved(host, &["203.0.113.9"]));
    let address = lab.resolve("app.test", A).await.unwrap();
    assert_eq!(lab.open(2, &address).await, Action::Direct { target: "203.0.113.9".parse().unwrap() });
    assert_eq!(calls.borrow().len(), 1);
}

#[tokio::test(flavor = "local")]
async fn no_resolve_subscriptions_use_the_address_learned_by_a_missed_local_rule() {
    let folder = Folder::new();
    let rows = [
        ("IP-CIDR", "203.0.113.0/24", "REJECT", true),
        ("IP-CIDR6", "2001:db9::/32", "Service", true),
        ("MATCH", "", "DIRECT", false),
    ];
    let mapping = json!({ "REJECT": "reject", "Service": "b", "DIRECT": "direct" });
    let config = plan(json!({
        "subscriptionsPath": subscribe(&folder, &rows, mapping, false),
        "profile": rules(json!([rule("cidr", "198.51.100.0/24", "a")])),
        "dns": { "matchAddresses": true },
    }));
    let mut calls = Lookups::default();
    let lab = Lab::with(config, |host| calls = resolved(host, &["203.0.113.9", "2001:db9::9"]));
    for (id, kind, expected) in [(1, A, Action::Reject), (2, AAAA, proxied(12002, "app.test"))] {
        let address = lab.resolve("app.test", kind).await.unwrap();
        assert_eq!(lab.open(id, &address).await, expected);
        assert_eq!(lab.last()["sourceID"], SOURCE);
        assert_eq!(lab.last()["ruleID"], id.to_string());
        assert_eq!(calls.borrow().len(), id as usize);
    }
}

#[tokio::test(flavor = "local")]
async fn local_rules_subscriptions_and_recommendations_agree_in_preview_and_connections() {
    let folder = Folder::new();
    let path = subscribe(&folder, &[("DST-PORT", "8000", "Service", false)], json!({ "Service": "a" }), false);
    let recommended = json!({
        "enabled": true, "path": folder.file("recommended.json"), "proxy": "a", "stable": "b", "blockAds": false,
    });
    let config = plan(json!({
        "subscriptionsPath": path, "domains": ["openai.com"], "recommended": recommended,
        "profile": rules(json!([rule("port", "9000", "a")])),
    }));
    let lab = Lab::new(config.clone());
    let host = "api.openai.com";
    let address = lab.resolve(host, A).await.unwrap();
    for (number, entry, source) in [(9000, "a", None), (8000, "a", Some(SOURCE)), (443, "b", Some("recommended"))] {
        let plan = preview(&config, json!({ "host": host, "port": number }));
        assert_eq!(
            lab.open_port(number.into(), &address, number).await,
            proxied(if entry == "a" { 12001 } else { 12002 }, host)
        );
        assert_eq!(plan["entryID"], entry);
        assert_eq!(plan.get("sourceID").and_then(Value::as_str), source);
        let mut event = json!({ "event": "decision", "id": number });
        event.as_object_mut().unwrap().extend(plan.as_object().unwrap().clone());
        assert_eq!(lab.last().to_string(), event.to_string());
    }
}

/// 预览输出的字段与次序，以及无效请求的处理。
#[test]
fn previews_report_the_grounds_known_so_far_in_a_fixed_order() {
    let groups = json!([{ "id": "both", "mode": "balance", "members": ["a", "b"] }]);
    let config = plan(json!({
        "groups": groups, "defaultEntry": "group:both",
        "profile": rules(json!([
            rule("process", "First", "b"), rule("port", "81", "direct"), rule("suffix", "blocked.app.test", "reject"),
        ])),
        "dns": { "exclude": ["public.app.test"] },
    }));
    let process = json!("Other");
    for (request, expected) in [
        (
            json!({ "host": "192.0.2.2", "process": "First", "port": 443 }),
            r#"{"action":"proxy","reason":"rule","ruleID":"process","entryID":"b"}"#,
        ),
        // 轮转的位置不随预览前进。
        (
            json!({ "host": "app.test", "process": process, "port": 443 }),
            r#"{"action":"proxy","reason":"default","entryID":"a"}"#,
        ),
        (
            json!({ "host": "app.test", "process": process, "port": 443 }),
            r#"{"action":"proxy","reason":"default","entryID":"a"}"#,
        ),
        (
            json!({ "host": "App.Test.", "process": process, "port": 81 }),
            r#"{"action":"direct","reason":"rule","ruleID":"port","entryID":"direct"}"#,
        ),
        (
            json!({ "host": "x.blocked.app.test", "process": process, "port": 80 }),
            r#"{"action":"reject","reason":"rule","ruleID":"suffix"}"#,
        ),
        (json!({ "host": "app.test", "port": 443 }), r#"{"action":"reject","reason":"owner_unknown"}"#),
        (json!({ "host": "other.test", "port": 443 }), r#"{"action":"reject","reason":"outside"}"#),
        (json!({ "host": "www.public.app.test", "port": 443 }), r#"{"action":"reject","reason":"outside"}"#),
        (json!({ "host": "192.0.2.2%en0", "port": 443 }), r#"{"action":"reject","reason":"invalid"}"#),
        (json!({ "host": "fe80::1%en0", "port": 443 }), r#"{"action":"reject","reason":"invalid"}"#),
        (json!({ "host": "https://app.test/", "port": 443 }), r#"{"action":"reject","reason":"invalid"}"#),
        (json!({ "host": "app.test", "port": 0 }), r#"{"action":"reject","reason":"invalid"}"#),
        (json!({ "host": "app.test", "port": 65536 }), r#"{"action":"reject","reason":"invalid"}"#),
        (json!({ "port": 443 }), r#"{"action":"reject","reason":"invalid"}"#),
        (json!({ "host": "203.0.113.1", "port": 443 }), r#"{"action":"reject","reason":"loop"}"#),
        (json!({ "host": "198.18.0.9", "port": 443 }), r#"{"action":"reject","reason":"stale_fake"}"#),
    ] {
        assert_eq!(preview(&config, request.clone()).to_string(), expected, "{request}");
    }
    let request = json!({ "config": config, "host": "app.test", "port": 443 }).to_string();
    assert_eq!(evaluate(&request, true), Ok(json!({ "action": "valid" })));
    let broken = json!({ "config": plan(json!({ "defaultEntry": "missing" })), "host": "app.test", "port": 443 });
    for request in ["", "{}", "null", "[]", "{", &broken.to_string()] {
        for validating in [true, false] {
            assert_eq!(evaluate(request, validating), Err(Refusal("invalid")), "{request}");
        }
    }
}
