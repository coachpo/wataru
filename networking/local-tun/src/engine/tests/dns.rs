//! 分域解析：虚拟地址、直连解析、排除项与缓存管理。

use super::{
    super::{Clock, names::Names},
    *,
};
use futures::poll;
use std::{collections::HashSet, time::Duration};
use tokio::{
    sync::{mpsc::unbounded_channel, oneshot},
    time::advance,
};

const HOST: &str = "www.public.app.test";

/// 与 `plan` 相同，只接管一个地址和一个入口。
fn scope(changes: Value) -> Value {
    let mut config =
        plan(json!({ "entries": [{ "id": "a", "port": 18080 }], "networks": ["192.0.2.1"], "exclude": [] }));
    for (field, value) in changes.as_object().unwrap() {
        config[field] = value.clone();
    }
    config
}

/// 只把 `public.app.test` 及其子域直连的本地规则。
fn public() -> Value {
    json!({ "id": "public", "action": "direct", "type": "suffix", "value": "public.app.test" })
}

fn names_with(config: Value, change: impl FnOnce(&mut Host)) -> Decide<Names> {
    let config: Config = serde_json::from_value(config).map_err(|_| Refusal("invalid"))?;
    let mut host = Host::system(&config);
    change(&mut host);
    Names::new(&config, &host.clock, host.resolve)
}

async fn virtual_address(names: &Names, host: &str, kind: u16) -> Decide<IpAddr> {
    let reply = names.query(&query(host, kind, 7), |_| false).await?;
    Ok(address(&reply).unwrap().parse().unwrap())
}

#[tokio::test(flavor = "local")]
async fn address_rules_resolve_names_only_with_consent_and_proxies_still_get_the_name() {
    let host = "www.app.test";
    let profile = json!({ "rules": [
        { "id": "manual", "action": "proxy", "endpointID": "a", "type": "domain", "value": "manual.app.test" },
        { "id": "block", "action": "reject", "type": "ip", "value": "198.51.100.9" },
        { "id": "net", "action": "proxy", "type": "cidr", "value": "198.51.100.0/24", "endpointID": "a" },
    ] });
    let mut calls = Lookups::default();
    let config = |default: &str, dns: Value| scope(json!({ "defaultEntry": default, "profile": profile, "dns": dns }));
    let without = Lab::with(config("reject", json!({})), |host| calls = resolved(host, &["198.51.100.10"]));
    let virtual_address = without.resolve(host, A).await.unwrap();
    assert_eq!(without.open(2, &virtual_address).await, Action::Reject);
    assert_eq!(without.last()["reason"], "default");
    assert!(calls.borrow().is_empty());

    let lab = Lab::with(config("reject", json!({ "matchAddresses": true })), |host| {
        calls = resolved(host, &["198.51.100.10"]);
    });
    let manual = lab.resolve("manual.app.test", A).await.unwrap();
    assert_eq!(lab.open(3, &manual).await, proxied(18080, "manual.app.test"));
    assert!(calls.borrow().is_empty(), "更早命中的域名规则不需要地址");
    let virtual_address = lab.resolve(host, A).await.unwrap();
    assert_eq!(lab.open(4, &virtual_address).await, proxied(18080, host));
    assert_eq!(lab.last()["ruleID"], "net");
    assert_eq!(calls.borrow().len(), 1, "两条地址规则共用一次解析");

    // 不允许本机解析的域名，不能越过地址规则落到默认直连。
    let config = config("direct", json!({ "matchAddresses": true, "mode": "proxy" }));
    let denied = Lab::with(config, |host| calls = resolved(host, &["198.51.100.10"]));
    let virtual_address = denied.resolve(host, A).await.unwrap();
    assert_eq!(denied.open(5, &virtual_address).await, Action::Reject);
    assert_eq!(denied.last()["reason"], "dns_failed");
    assert!(calls.borrow().is_empty());
}

#[tokio::test(flavor = "local")]
async fn an_excluded_name_leaves_the_pool_only_under_an_exact_direct_rule() {
    let dns = json!({ "exclude": ["public.app.test", "lan"], "mode": "custom", "upstreams": ["203.0.113.54"] });
    let config = |rules: Value| scope(json!({ "dns": dns, "profile": { "rules": rules } }));
    for prior in [
        json!([]),
        json!([{ "id": "protected", "type": "domain", "value": HOST, "action": "proxy" }]),
        json!([{ "id": "unknown", "type": "process", "value": "Private", "action": "proxy" }, public()]),
        json!([{ "id": "bundled", "type": "bundle", "value": "private", "action": "proxy" }, public()]),
        json!([{ "id": "early", "type": "port", "value": "80", "action": "reject" }, public()]),
        json!([{ "id": "address", "type": "ip", "value": "198.51.100.1", "action": "reject" }, public()]),
        json!([{ "id": "word", "type": "keyword", "value": "PUBLIC", "action": "direct" }]),
        json!([{ "id": "first", "type": "keyword", "value": "public", "action": "proxy" }, public()]),
    ] {
        let mut calls = Lookups::default();
        let lab = Lab::with(config(prior.clone()), |host| calls = resolved(host, &["198.51.100.1"]));
        assert_eq!(code(&lab.exchange(HOST, A, 1).await.unwrap()), 5, "{prior}");
        assert!(calls.borrow().is_empty(), "{prior}");
    }

    let mut calls = Lookups::default();
    let unrelated = json!({ "id": "other", "type": "keyword", "value": "private", "action": "proxy" });
    let lab = Lab::with(config(json!([unrelated, public()])), |host| calls = resolved(host, &["198.51.100.1"]));
    let reply = lab.exchange(HOST, A, 1).await.unwrap();
    assert_eq!(address(&reply).unwrap(), "198.51.100.1");
    assert_eq!(reply[reply.len() - 10..reply.len() - 6], [0; 4], "真实地址不能被缓存");
    let server: IpAddr = "203.0.113.54".parse().unwrap();
    assert_eq!(*calls.borrow(), [(HOST.to_owned(), Family::V4, vec![server])]);
    assert_eq!(lab.open(2, "198.51.100.1").await, Action::Reject, "地址不绑定到日后的连接");
    assert_eq!(lab.last()["reason"], "outside");
    // 其他类型没有记录，不必询问上游。
    let nothing = lab.exchange(HOST, 65, 1).await.unwrap();
    assert_eq!((code(&nothing), address(&nothing), calls.borrow().len()), (0, None, 1));

    for unusable in ["127.0.0.1", "192.0.2.1", "198.18.11.44", "2001:db9::1"] {
        let lab = Lab::with(config(json!([public()])), |host| _ = resolved(host, &[unusable]));
        assert_eq!(code(&lab.exchange(HOST, A, 1).await.unwrap()), 2, "{unusable}");
    }
}

#[tokio::test(flavor = "local")]
async fn the_first_matching_suffix_selects_the_upstream_and_protected_names_stay_private() {
    let dns = json!({ "mode": "local", "upstreams": ["203.0.113.54"], "rules": [
        { "mode": "proxy", "suffix": "secure.public.app.test" }, { "mode": "custom", "suffix": "public.app.test" },
    ] });
    let mut local = public();
    local["id"] = "other".into();
    local["value"] = "local.app.test".into();
    let config = scope(json!({ "dns": dns, "profile": { "rules": [public(), local] } }));
    let mut calls = Lookups::default();
    let lab = Lab::with(config, |host| calls = resolved(host, &["198.51.100.1"]));
    let mut actions = Vec::new();
    for (id, host) in [(2, "secure.public.app.test"), (3, "app.test"), (4, "public.app.test"), (5, "local.app.test")] {
        let virtual_address = lab.resolve(host, A).await.unwrap();
        actions.push(lab.open(id, &virtual_address).await);
        let expected = if id < 4 { 0 } else { id as usize - 3 };
        assert_eq!(calls.borrow().len(), expected, "{host}");
    }
    let direct = Action::Direct { target: "198.51.100.1".parse().unwrap() };
    assert_eq!(actions, [Action::Reject, proxied(18080, "app.test"), direct.clone(), direct]);
    let servers: Vec<_> = calls.borrow().iter().map(|(_, _, servers)| servers[0].to_string()).collect();
    assert_eq!(servers, ["203.0.113.54", "203.0.113.53"]);
}

#[tokio::test(flavor = "local")]
async fn scopes_and_resolvers_that_would_loop_or_escape_are_invalid() {
    let custom = |server: &str| json!({ "mode": "custom", "upstreams": [server] });
    let mut settings = vec![
        json!({ "exclude": ["app.test"] }),
        json!({ "exclude": ["test"] }),
        json!({ "exclude": ["*.app.test"] }),
        json!({ "exclude": vec!["public.app.test"; 129] }),
        json!({ "ttl": 0 }),
        json!({ "ttl": 3601 }),
        json!({ "ttl": 5.5 }),
        json!({ "poolSize": 65536 }),
        json!({ "poolSize": 255 }),
        json!({ "mode": "system" }),
        json!({ "mode": null }),
        json!({ "mode": "custom" }),
        json!({ "rules": [{ "suffix": "a.app.test", "mode": "custom" }] }),
        json!({ "rules": [{ "suffix": ".app.test", "mode": "local" }] }),
        json!({ "rules": vec![json!({ "suffix": "a.app.test", "mode": "local" }); 129] }),
        json!({ "mode": "custom", "upstreams": vec!["203.0.113.54"; 9] }),
        // 没有使用的解析器也必须有效。
        json!({ "upstreams": ["127.0.0.1"] }),
    ];
    let servers =
        ["127.0.0.1", "192.0.2.1", "198.18.1.1", "::1", "fd7a:7761:7461:7275::99", "fe80::53%en0", "resolver.test"];
    settings.extend(servers.map(custom));
    for dns in settings {
        assert!(names_with(scope(json!({ "dns": dns })), |_| {}).is_err(), "{dns}");
    }
    for name in ["lan", "example.lan", "site.local", "localhost", "home.arpa", "example.internal", "x.invalid", "app"] {
        assert!(names_with(scope(json!({ "domains": [name] })), |_| {}).is_err(), "{name}");
    }
    for dns in [custom("203.0.113.54"), custom("2001:db9::53"), json!({ "ttl": 5, "poolSize": 256 })] {
        assert!(names_with(scope(json!({ "dns": dns })), |_| {}).is_ok(), "{dns}");
    }
    // 前导的点只是后缀的另一种写法；没有接管域名时，名称不参与校验。
    assert!(names_with(scope(json!({ "domains": [".App.Test"] })), |_| {}).is_ok());
    assert!(names_with(scope(json!({ "domains": ["lan"], "fakeIP": false })), |_| {}).is_ok());
}

#[tokio::test(flavor = "local")]
async fn concurrent_lookups_are_shared_and_clearing_voids_those_in_flight() {
    let (release, pending) = oneshot::channel();
    let pending = async move { pending.await.unwrap() }.boxed_local().shared();
    let mut calls = Lookups::default();
    let names = names_with(scope(json!({})), |host| calls = resolving(host, move || pending.clone().boxed_local()));
    let names = names.unwrap();
    let address: IpAddr = "198.51.100.1".parse().unwrap();
    let clear = async {
        settle().await;
        assert_eq!(calls.borrow().len(), 1);
        names.clear();
        // 清理之后的查询不与上一代合并。
        let next = names.physical("app.test", Family::V4);
        release.send(Some(vec![address])).unwrap();
        next.await
    };
    let lookup = || names.physical("app.test", Family::V4);
    let (first, second, next) = tokio::join!(lookup(), lookup(), clear);
    assert_eq!([first, second], [Err(Refusal("dns_failed")); 2]);
    assert_eq!(next, Ok(address));
    assert_eq!(calls.borrow().len(), 2);
    // 只合并并发的查询，不缓存结果；两个地址族各自查询。
    assert_eq!(lookup().await, Ok(address));
    assert_eq!(names.physical("app.test", Family::V6).await, Err(Refusal("loop")));
    assert_eq!(calls.borrow().len(), 4);
    for (host, family) in [("other.test", Family::V4), ("www.other.test", Family::V6)] {
        assert_eq!(names.physical(host, family).await, Err(Refusal("dns_failed")), "只解析接管的域名");
    }
    assert_eq!(calls.borrow().len(), 4);
}

#[tokio::test(flavor = "local")]
async fn a_lookup_survives_its_first_waiter_but_not_its_last() {
    let (requests, mut upstream) = unbounded_channel();
    let names = names_with(scope(json!({})), |host| {
        resolving(host, move || {
            let (send, reply) = oneshot::channel();
            requests.send(send).unwrap();
            async move { reply.await.unwrap() }.boxed_local()
        });
    })
    .unwrap();
    let lookup = || Box::pin(names.physical(HOST, Family::V4));
    let (mut first, mut second) = (lookup(), lookup());
    assert!(poll!(&mut first).is_pending());
    assert!(poll!(&mut second).is_pending());
    let reply = upstream.try_recv().unwrap();
    assert!(upstream.try_recv().is_err());
    drop(first);
    let ip = "198.51.100.1".parse().unwrap();
    reply.send(Some(vec![ip])).unwrap();
    assert_eq!(second.await, Ok(ip));

    let mut next = lookup();
    assert!(poll!(&mut next).is_pending(), "已完成的应答不能复用");
    let reply = upstream.try_recv().unwrap();
    drop(next);
    assert!(reply.is_closed(), "最后一人离开后仍保留上游查询");
    let mut retry = lookup();
    assert!(poll!(&mut retry).is_pending());
    upstream.try_recv().unwrap().send(Some(vec![ip])).unwrap();
    assert_eq!(retry.await, Ok(ip));
}

/// 失败与没有可用地址是两种原因。
#[tokio::test(flavor = "local")]
async fn failed_lookups_differ_from_unusable_addresses() {
    for (found, expected) in [
        (None, Err(Refusal("dns_failed"))),
        (Some(vec![]), Err(Refusal("loop"))),
        (Some(vec!["203.0.113.1", "::ffff:198.51.100.7"]), Ok("198.51.100.7".parse().unwrap())),
        (Some(vec!["203.0.113.1", "224.0.0.1", "2001:db9::1"]), Err(Refusal("loop"))),
    ] {
        let found =
            found.map(|found| found.into_iter().map(|address| address.parse().unwrap()).collect::<Vec<IpAddr>>());
        let config = scope(json!({ "exclude": ["203.0.113.1"] }));
        let names = names_with(config, |host| {
            resolving(host, move || std::future::ready(found.clone()).boxed_local());
        });
        assert_eq!(names.unwrap().physical("app.test", Family::V4).await, expected);
    }
}

#[tokio::test(flavor = "local")]
async fn a_direct_permission_is_checked_again_before_the_real_address_is_answered() {
    let folder = Folder::new();
    let (release, pending) = oneshot::channel();
    let pending = async move { pending.await.unwrap() }.boxed_local().shared();
    let config = scope(json!({
        "profilePath": folder.file("profile"), "dns": { "exclude": ["public.app.test"] },
        "profile": { "rules": [public()] },
    }));
    let lab = Lab::with(config, |host| _ = resolving(host, move || pending.clone().boxed_local()));
    let change = async {
        settle().await;
        let mut proxied = public();
        proxied["action"] = "proxy".into();
        folder.publish("profile", json!({ "mode": "proxy", "rules": [proxied] }).to_string());
        release.send(Some(vec!["198.51.100.1".parse().unwrap()])).unwrap();
    };
    let (reply, ()) = tokio::join!(lab.exchange("public.app.test", A, 9), change);
    let reply = reply.unwrap();
    assert_eq!((code(&reply), word(&reply, 6)), (2, 0));
    assert_eq!(lab.events(), [json!({ "event": "profile", "id": 9, "ok": true })]);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn leases_are_bounded_per_family_and_addresses_never_move_to_another_name() {
    let names = names_with(scope(json!({ "dns": { "poolSize": 256, "ttl": 5 } })), |_| {}).unwrap();
    let mut issued = Vec::new();
    for index in 0..256 {
        issued.push(virtual_address(&names, &format!("{index}.app.test"), A).await.unwrap());
    }
    assert_eq!(issued.iter().collect::<HashSet<_>>().len(), 256);
    let target = names.identify(issued[0]).unwrap();
    assert_eq!((&*target.host, target.address, target.family), ("0.app.test", None, Some(Family::V4)));
    let exhausted = Err(Refusal("stale_fake"));
    assert_eq!(virtual_address(&names, "new.app.test", A).await, exhausted);
    virtual_address(&names, "new.app.test", AAAA).await.unwrap();
    let page = names.page(0);
    assert_eq!((page.total, page.offset, page.entries.len()), (257, 0, 32));
    assert_eq!(page.entries[0], json!({ "host": "0.app.test", "ip": issued[0], "ttl": 5 }));
    assert_eq!(names.page(256).entries.len(), 1);
    assert!(names.page(257).entries.is_empty());
    advance(Duration::from_millis(4100)).await;
    assert_eq!(names.page(0).entries[0]["ttl"], 1);
    advance(Duration::from_millis(900)).await;
    assert_eq!(names.page(0).total, 0);
    assert_eq!(names.identify(issued[0]), Err(Refusal("stale_fake")));
    let renewed = virtual_address(&names, "new.app.test", A).await.unwrap();
    assert!(!issued.contains(&renewed));
    assert_eq!(virtual_address(&names, "0.app.test", A).await, Ok(issued[0]), "同一个名称沿用原来的地址");
    names.clear();
    assert_eq!(names.identify(renewed), Err(Refusal("stale_fake")));
    assert_eq!(target.host, "0.app.test");
    let next = virtual_address(&names, "new.app.test", A).await.unwrap();
    assert!(next != renewed && !issued.contains(&next));
}

/// 有效期内重复的查询由应答缓存回答：TTL 递减，租约仍按第一次的时间到期。
#[tokio::test(flavor = "local", start_paused = true)]
async fn repeated_queries_count_down_and_do_not_renew_the_lease() {
    let names = names_with(scope(json!({ "dns": { "ttl": 10 } })), |_| {}).unwrap();
    let ask = async |id: u16| {
        let reply = names.query(&query("app.test", A, id), |_| false).await.unwrap();
        let ttl = u32::from_be_bytes(*reply[reply.len() - 10..].first_chunk().unwrap());
        assert_eq!((word(&reply, 0), word(&reply, 2)), (id, 0x8180));
        (address(&reply).unwrap(), ttl)
    };
    let (first, ttl) = ask(1).await;
    assert_eq!(ttl, 10);
    advance(Duration::from_secs(9)).await;
    assert_eq!(ask(2).await, (first.clone(), 1));
    assert_eq!(names.page(0).entries[0]["ttl"], 1);
    advance(Duration::from_secs(1)).await;
    assert!(names.identify(first.parse().unwrap()).is_err());
    assert_eq!(ask(3).await, (first.clone(), 10));
    // 不同类型的查询各自分配或续期；其他类型不产生租约。
    names.query(&query("app.test", 65, 4), |_| false).await.unwrap();
    assert_eq!(names.page(0).total, 1);
    // 清理之后，缓存里的旧应答也不能再用。
    names.clear();
    assert_ne!(ask(5).await.0, first);
}

/// 发给虚拟解析器、但不属于接管范围的查询没有应答，由请求方改用其他解析器。
#[tokio::test(flavor = "local")]
async fn unrelated_and_malformed_queries_are_not_answered() {
    let names = names_with(scope(json!({})), |_| {}).unwrap();
    let mut chaos = query("app.test", A, 1);
    *chaos.last_mut().unwrap() = 3;
    for (packet, reason) in [
        (query("other.test", A, 1), "outside"),
        (query("notapp.test", A, 1), "outside"),
        (chaos, "outside"),
        (query("*.app.test", A, 1), "invalid"),
        (vec![0; 11], "invalid"),
        (vec![0; 12], "invalid"),
    ] {
        assert_eq!(names.query(&packet, |_| true).await, Err(Refusal(reason)));
    }
    let plain = names_with(scope(json!({ "fakeIP": false })), |_| {}).unwrap();
    assert_eq!(plain.query(&query("app.test", A, 1), |_| true).await, Err(Refusal("outside")));
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn the_control_file_only_lists_and_clears_and_nothing_is_written_back() {
    let folder = Folder::new();
    let config = scope(json!({ "activity": true, "dnsControlPath": folder.file("request") }));
    let lab = Lab::new(config.clone());
    let virtual_address = lab.resolve("hidden.app.test", A).await.unwrap();
    let command = async |text: &str| {
        lab.events.borrow_mut().clear();
        folder.publish("request", text);
        tokio::time::sleep(Duration::from_millis(600)).await;
        lab.events_named("dnsCache")
    };
    let page = json!({
        "event": "dnsCache", "id": 0, "serial": 1, "cleared": false, "total": 1, "offset": 0,
        "entries": [{ "host": "hidden.app.test", "ip": virtual_address, "ttl": 30 }],
    });
    // 每个请求只应答一次。
    assert_eq!(command(r#"{"action":"list","serial":1}"#).await, [page]);
    assert_eq!(command(r#"{"action":"list","serial":1,"offset":0}"#).await, [] as [Value; 0], "请求号没有变化");
    for ignored in [
        r#"{"action":"clear"}"#,
        r#"{"action":"clear","serial":0}"#,
        r#"{"action":"clear","serial":2147483648}"#,
        r#"{"action":"clear","serial":2,"offset":-1}"#,
        r#"{"action":"clear","serial":2,"offset":131065}"#,
        r#"{"action":"clear","serial":2,"path":"/etc"}"#,
        r#"{"action":"stop","serial":2}"#,
        "{",
        &format!(r#"{{"action":"clear","serial":2}}{}"#, " ".repeat(256)),
    ] {
        assert_eq!(command(ignored).await, [] as [Value; 0], "{ignored}");
    }
    let far = command(r#"{"action":"list","serial":2,"offset":32}"#).await;
    let expected = json!({
        "event": "dnsCache", "id": 0, "serial": 2, "cleared": false, "total": 1, "offset": 32, "entries": [],
    });
    assert_eq!(far, [expected]);
    let cleared = json!({
        "event": "dnsCache", "id": 0, "serial": 3, "cleared": true, "total": 0, "offset": 0, "entries": [],
    });
    let text = r#"{"serial":3,"action":"clear","offset":9}"#;
    assert_eq!(command(text).await, [cleared]);
    assert_eq!(lab.open(3, &virtual_address).await, Action::Reject);
    let files: Vec<_> = fs::read_dir(&folder.0).unwrap().map(|entry| entry.unwrap().file_name()).collect();
    assert_eq!(files, ["request"]);
    assert_eq!(fs::read(folder.file("request")).unwrap(), text.as_bytes());

    // 没有启用连接列表时不处理请求。
    let mut silent = config;
    silent["activity"] = false.into();
    let silent = Lab::new(silent);
    folder.publish("request", r#"{"action":"list","serial":4}"#);
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(silent.events().is_empty());
}

/// 引擎启动之前就已发布的请求也要应答；链接和其他用户的文件不读取。
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_control_request_published_early_is_answered_and_links_are_ignored() {
    let folder = Folder::new();
    folder.publish("target", r#"{"action":"list","serial":1}"#);
    std::os::unix::fs::symlink(folder.file("target"), folder.file("request")).unwrap();
    let lab = Lab::new(scope(json!({ "activity": true, "dnsControlPath": folder.file("request") })));
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(lab.events().is_empty());
    let early = Lab::new(scope(json!({ "activity": true, "dnsControlPath": folder.file("target") })));
    assert!(early.events().is_empty());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(early.events_named("dnsCache").len(), 1);
}

/// 时钟的两部分各有用途：单调时间从启动算起，系统时间与控制台的时间戳比较。
#[test]
fn the_system_clock_advances_from_the_start() {
    let clock = Clock::system();
    assert!((0.0..1000.0).contains(&(clock.now)()));
    assert!((clock.wall)() > 1_600_000_000_000);
}
