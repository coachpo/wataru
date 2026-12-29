//! 分类优先级、规则校验、冲突提示与 IP 路由投影。

use serde_json::{Value, json};
use std::net::{Ipv4Addr, Ipv6Addr};
use wataru_policy::{Action, Database, Decision, Policy, PolicyProfile, Projection, Request};

fn database(data: Value) -> Database {
    Database::parse(data.to_string().as_bytes()).unwrap()
}

fn sample() -> Database {
    database(json!({
        "version": "test",
        "geosite": { "cn": ["domestic.test", "full:mirror.test"], "foreign": ["overseas.test", "例子.测试"] },
        "geoip": { "cn": ["203.0.113.0/24", "2001:db8:1::/48"], "foreign": ["192.0.2.0/24", "2001:db8:2::/48"] },
    }))
}

fn policy(profile: Value) -> Policy {
    Policy::new(&profile.into(), &sample()).unwrap()
}

fn rule(id: &str, kind: &str, value: &str, action: &str) -> Value {
    json!({ "id": id, "type": kind, "value": value, "action": action })
}

/// 在规则上补充可选字段。
fn with(mut rule: Value, extra: Value) -> Value {
    rule.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    rule
}

fn host(host: &str) -> Request<'_> {
    Request { host: Some(host), ..Request::default() }
}

fn action(policy: &Policy, target: &str) -> Action {
    policy.decide(&host(target)).unwrap().action
}

fn hit(policy: &Policy, target: &str) -> String {
    policy.decide(&host(target)).unwrap().rule_id.unwrap_or_default()
}

fn texts(items: &[&str]) -> Vec<String> {
    items.iter().map(|&item| item.to_owned()).collect()
}

#[test]
fn the_bundled_rules_classify_sites_and_both_address_families_offline() {
    let policy = Policy::new(&PolicyProfile::default(), &Database::bundled()).unwrap();
    assert!(policy.version().len() == 12 && policy.version().bytes().all(|byte| byte.is_ascii_digit()));
    for host in ["www.baidu.com", "Taobao.com.", "music.qq.com", "114.114.114.114", "2400:3200::1"] {
        assert_eq!(action(&policy, host), Action::Direct, "{host}");
    }
    for host in ["github.com", "www.google.com", "8.8.8.8", "2001:4860:4860::8888"] {
        assert_eq!(action(&policy, host), Action::Proxy, "{host}");
    }
    for host in ["not-classified.invalid", "192.0.2.1", "2001:db8::1"] {
        assert_eq!(action(&policy, host), Action::Auto, "{host}");
    }
}

#[test]
fn names_outrank_addresses_and_shared_addresses_do_not_carry_a_decision() {
    let policy = policy(json!({}));
    let decide = |host, ip| policy.decide(&Request { host: Some(host), ip: Some(ip), ..Request::default() }).unwrap();
    for ip in ["203.0.113.22", "2001:db8:1::22"] {
        assert_eq!(decide("shop.overseas.test", ip), Decision::new(Action::Proxy, "GeoSite · 境外"));
        assert_eq!(decide("shop.domestic.test", ip).action, Action::Direct);
        assert_eq!(decide("unk.test", ip), Decision::new(Action::Direct, "GeoIP · 中国大陆"));
        assert_eq!(action(&policy, ip), Action::Direct);
    }
    assert_eq!(decide("domestic.test", "192.0.2.80").action, Action::Direct);
    assert_eq!(decide("overseas.test", "172.22.1.2"), Decision::new(Action::Direct, "局域网或私有地址"));
    assert_eq!(action(&policy, "notdomestic.test"), Action::Auto);
    assert_eq!(action(&policy, "mirror.test"), Action::Direct);
    assert_eq!(action(&policy, "image.mirror.test"), Action::Auto);
    assert_eq!(action(&policy, "xn--fsqu00a.xn--0zwm56d"), Action::Proxy);
    // 目标本身是 IP 时，附带的地址不参与判定，也不校验。
    assert_eq!(decide("192.0.2.9", "10.0.0.1").reason, "GeoIP · 境外");
    assert_eq!(decide("192.0.2.9", "not-ip").reason, "GeoIP · 境外");
}

#[test]
fn modes_and_defaults_stay_separate_and_system_traffic_is_always_direct() {
    use Action::{Auto, Direct, Proxy};
    for (mode, domestic, abroad, unknown) in [
        ("smart", Direct, Proxy, Auto),
        ("proxy", Proxy, Proxy, Proxy),
        ("auto", Auto, Auto, Auto),
        ("custom", Proxy, Proxy, Proxy),
        ("direct", Direct, Direct, Direct),
    ] {
        let policy = policy(json!({ "mode": mode }));
        assert_eq!(action(&policy, "domestic.test"), domestic, "{mode}");
        assert_eq!(action(&policy, "overseas.test"), abroad, "{mode}");
        assert_eq!(action(&policy, "other.test"), unknown, "{mode}");
        let component = Request { component: true, ..host("component.test") };
        assert_eq!(policy.decide(&component).unwrap(), Decision::new(Direct, "Wataru 组件自身通信"));
        assert_eq!(policy.decide(&host(".")).unwrap(), Decision::new(Direct, "根域查询"));
        for (host, reason) in [
            ("127.1", "本机回环或系统保留地址"),
            ("0x7f000001", "本机回环或系统保留地址"),
            ("127.3.2.1", "本机回环或系统保留地址"),
            ("::1", "本机回环或系统保留地址"),
            ("[::1]", "本机回环或系统保留地址"),
            ("::ffff:7f00:1", "本机回环或系统保留地址"),
            ("0.0.0.0", "本机回环或系统保留地址"),
            ("::", "本机回环或系统保留地址"),
            ("255.255.255.255", "本机回环或系统保留地址"),
            ("ff02::fb", "本机回环或系统保留地址"),
            ("224.0.0.251", "本机回环或系统保留地址"),
            ("localhost.", "本机名称"),
            ("sub.localhost", "本机名称"),
        ] {
            assert_eq!(
                policy.decide(&Request { host: Some(host), ..Request::default() }).unwrap(),
                Decision::new(Direct, reason),
                "{mode} {host}"
            );
        }
    }
    let custom = policy(json!({ "mode": "custom", "defaultAction": "direct", "unknownAction": "proxy" }));
    assert_eq!(custom.decide(&host("other.test")).unwrap(), Decision::new(Direct, "自定义默认动作"));
    let smart = policy(json!({ "unknownAction": "proxy", "defaultAction": "direct" }));
    assert_eq!(smart.decide(&host("other.test")).unwrap(), Decision::new(Proxy, "未分类目标"));
    for host in [
        "nas",
        "server.lan",
        "printer.local.",
        "srv.internal",
        "a.home.arpa",
        "_ssh._tcp.home.arpa",
        "fe80::a%en0",
        "fc00::",
        "fd00::1",
        "192.168.3.1",
        "10.0.0.1",
        "172.31.0.0",
        "100.64.0.7",
        "169.254.1.1",
    ] {
        assert_eq!(action(&smart, host), Direct, "{host}");
    }
    assert_eq!(action(&smart, "172.32.0.0"), Proxy);
    // 全局代理不为内网留例外，需要时由用户规则写明。
    assert_eq!(action(&policy(json!({ "mode": "proxy" })), "192.168.3.1"), Proxy);
}

#[test]
fn a_matching_rule_is_traceable_and_outranks_defaults_and_private_networks() {
    let over =
        with(rule("app", "app", "org.example.Product", "proxy"), json!({ "endpointID": "exit", "routeID": "uu" }));
    let local = rule("local", "suffix", ".LAN", "direct");
    let engine = policy(json!({ "mode": "direct", "rules": [over, local] }));
    let target = Request { app: Some("org.example.Product"), ..host("service.lan") };
    let expected = Decision {
        action: Action::Proxy,
        reason: "用户规则 1 · app org.example.Product".to_owned(),
        rule_id: Some("app".to_owned()),
        endpoint_id: Some("exit".to_owned()),
        route_id: Some("uu".to_owned()),
    };
    assert_eq!(engine.decide(&target).unwrap(), expected);
    assert_eq!(
        serde_json::to_value(&expected).unwrap(),
        json!({ "action": "proxy", "reason": expected.reason, "ruleID": "app", "endpointID": "exit", "routeID": "uu" })
    );
    assert_eq!(serde_json::to_string(&Decision::new(Action::Auto, "x")).unwrap(), r#"{"action":"auto","reason":"x"}"#);
    assert_eq!(hit(&engine, "service.lan"), "local");
    let other = Request { app: Some("org.example.product"), ..target };
    assert_eq!(engine.decide(&other).unwrap().rule_id.as_deref(), Some("local"));
    assert_eq!(engine.decide(&Request { component: true, ..target }).unwrap().action, Action::Direct);
    assert_eq!(engine.decide(&Request { ip: Some("127.0.1.1"), ..target }).unwrap().action, Action::Direct);
    assert_eq!(engine.decide(&Request { host: Some("192.168.0.8"), ..target }).unwrap().action, Action::Proxy);

    let reordered = policy(json!({ "rules": [local, over] }));
    assert_eq!(reordered.decide(&target).unwrap().action, Action::Direct);
    let disabled = with(over, json!({ "enabled": false }));
    let without = policy(json!({ "rules": [disabled, local] }));
    assert_eq!(without.decide(&target).unwrap().reason, "用户规则 2 · suffix .LAN");
}

#[test]
fn rules_match_whole_labels_and_equivalent_address_spellings() {
    let policy = policy(json!({ "mode": "auto", "rules": [
        rule("exact", "domain", "例子.测试", "direct"),
        rule("suffix", "suffix", "例子.测试.", "proxy"),
        rule("site", "geosite", "foreign", "direct"),
        rule("v6", "ip", "2001:db8:2::8", "direct"),
        rule("subnet", "cidr", "2001:db8:2::f/124", "proxy"),
        rule("address", "ip", "192.0.2.7", "direct"),
        rule("mapped", "cidr", "::ffff:c000:200/125", "proxy"),
        rule("geo", "geoip", "FOREIGN", "direct"),
    ] }));
    for (target, id) in [
        ("XN--FSQU00A.xn--0zwm56d", "exact"),
        ("a.例子.测试", "suffix"),
        ("a.overseas.test", "site"),
        ("2001:0db8:2:0:0:0:0:8", "v6"),
        ("2001:db8:2::a", "subnet"),
        ("::ffff:192.0.2.7", "address"),
        ("::ffff:c000:206", "mapped"),
        ("192.0.2.8", "geo"),
        ("notoverseas.test", ""),
    ] {
        assert_eq!(hit(&policy, target), id, "{target}");
    }
    let bare = Request { ip: Some("2001:db8:2::10"), ..Request::default() };
    assert_eq!(policy.decide(&bare).unwrap().rule_id.as_deref(), Some("geo"));
    assert_eq!(
        policy.conflicts(),
        [
            "规则 1 与 2 动作冲突；重叠部分采用规则 1。",
            "规则 1 与 3 匹配重叠；重叠部分采用规则 1。",
            "规则 2 与 3 动作冲突；重叠部分采用规则 2。",
            "规则 4 与 5 动作冲突；重叠部分采用规则 4。",
            "规则 6 与 7 动作冲突；重叠部分采用规则 6。",
            "规则 4 与 8 匹配重叠；重叠部分采用规则 4。",
            "规则 5 与 8 动作冲突；重叠部分采用规则 5。",
            "规则 6 与 8 匹配重叠；重叠部分采用规则 6。",
            "规则 7 与 8 动作冲突；重叠部分采用规则 7。",
        ]
    );
}

#[test]
fn invalid_profiles_are_rejected_instead_of_falling_back_to_defaults() {
    let ip = |id: &str, value: &str| rule(id, "ip", value, "proxy");
    let first = |rule: Value| json!({ "rules": [rule] });
    let unusable = "分流模式、默认动作或规则集合无效";
    for (profile, message) in [
        (json!({ "mode": "invalid" }), unusable),
        (json!({ "mode": null }), unusable),
        (json!({ "unknownAction": "try" }), unusable),
        (json!({ "defaultAction": "drop" }), unusable),
        (json!({ "rules": null }), unusable),
        (json!({ "rules": {} }), unusable),
        (json!([]), unusable),
        (json!("smart"), unusable),
        (Value::Null, unusable),
        (json!({ "rules": [ip("a", "1.1.1.1"), ip("a", "2.2.2.2")] }), "规则 2：规则 ID 缺失或重复"),
        (json!({ "rules": [ip("a", "1.1.1.1"), null] }), "规则 2：规则 ID 缺失或重复"),
        (first(ip(" ", "1.1.1.1")), "规则 1：规则 ID 缺失或重复"),
        (first(ip("\u{feff}", "1.1.1.1")), "规则 1：规则 ID 缺失或重复"),
        (first(with(ip("a", "1.1.1.1"), json!({ "enabled": null }))), "规则 1：启用状态无效"),
        (first(rule("a", "ip", "1.1.1.1", "auto")), "规则 1：需要指定直连、代理或拒绝"),
        (
            first(with(rule("a", "domain", "example.com", "direct"), json!({ "routeID": "cf" }))),
            "规则 1：直连规则不能指定出口或线路",
        ),
        (
            first(with(rule("a", "domain", "example.com", "reject"), json!({ "endpointID": "exit" }))),
            "规则 1：拒绝规则不能指定出口或线路",
        ),
        (first(with(ip("a", "1.1.1.1"), json!({ "endpointID": "" }))), "规则 1：出口或线路标识无效"),
        (first(rule("r", "app", "", "proxy")), "规则 1：缺少匹配值"),
        (first(rule("r", "suffix", "*.example.com", "proxy")), "规则 1：需要不含通配符的域名"),
        (first(rule("r", "domain", "127.1", "proxy")), "规则 1：需要不含通配符的域名"),
        (first(rule("r", "domain", "https://example.com/", "proxy")), "规则 1：需要域名或 IP，不是 URL"),
        (first(rule("r", "ip", "192.0.2.1/32", "proxy")), "规则 1：请区分单个 IP 和 CIDR 网段"),
        (first(rule("r", "cidr", "::1", "proxy")), "规则 1：请区分单个 IP 和 CIDR 网段"),
        (first(rule("r", "cidr", "192.0.2.7/33", "proxy")), "规则 1：网段前缀长度无效"),
        (first(rule("r", "cidr", "2001:db8::/129", "proxy")), "规则 1：网段前缀长度无效"),
        (first(rule("r", "geoip", "other", "proxy")), "规则 1：未知的 geoip 分类：other"),
        (first(rule("r", "geoip", "cn ", "proxy")), "规则 1：未知的 geoip 分类：cn "),
        (first(rule("r", "geosite", "undefined", "proxy")), "规则 1：未知的 geosite 分类：undefined"),
        (first(rule("r", "port", "443", "proxy")), "规则 1：未知的规则类型"),
        // 停用的规则同样要写对，重新启用时不能才发现无效。
        (
            first(with(rule("r", "cidr", "::1", "proxy"), json!({ "enabled": false }))),
            "规则 1：请区分单个 IP 和 CIDR 网段",
        ),
    ] {
        let fault = Policy::new(&profile.clone().into(), &sample()).unwrap_err();
        assert_eq!(fault.to_string(), message, "{profile}");
        assert_eq!((fault.code(), fault.field.as_deref()), ("ERR_POLICY", Some("policy")), "{profile}");
    }
    // 没写的字段取默认值，可选标识写成 null 等于没写，多余的字段不影响使用。
    let loose = with(ip("a", "192.0.2.1"), json!({ "endpointID": null, "routeID": null, "note": 1 }));
    assert_eq!(hit(&policy(json!({ "rules": [loose], "extra": true })), "192.0.2.1"), "a");

    let policy = policy(json!({}));
    for (target, message) in [
        (Request::default(), "缺少目标域名或 IP"),
        (host(""), "域名格式错误"),
        (host("a..b"), "域名格式错误"),
        (host("user:pw@example.com"), "需要域名或 IP，不是 URL"),
        (Request { ip: Some("not-ip"), ..host("a") }, "目标 IP 格式错误"),
    ] {
        let fault = policy.decide(&target).unwrap_err();
        assert_eq!((fault.code(), &*fault.to_string()), ("ERR_POLICY_TARGET", message), "{target:?}");
    }
}

/// 默认出口换成本机只改变没有写明去向的目标。用户写明的代理、拒绝和直连都不能因此失效。
#[test]
fn a_local_default_keeps_every_explicit_rule() {
    let explicit = json!([
        rule("forced", "domain", "forced.test", "proxy"),
        with(rule("named", "domain", "named.test", "proxy"), json!({ "endpointID": "exit" })),
        rule("blocked", "suffix", "blocked.test", "reject"),
        rule("near", "domain", "near.test", "direct"),
    ]);
    for mode in ["smart", "proxy", "auto", "custom", "direct"] {
        let profile = json!({
            "mode": mode, "rules": explicit, "unknownAction": "proxy", "defaultAction": "reject",
        });
        let local = Policy::local(&profile.into(), &sample()).unwrap();
        let decide = |name: &str| local.decide(&host(name)).unwrap();
        for (name, action, endpoint) in [
            ("forced.test", Action::Proxy, None),
            ("named.test", Action::Proxy, Some("exit")),
            ("a.blocked.test", Action::Reject, None),
            ("near.test", Action::Direct, None),
        ] {
            let decision = decide(name);
            assert_eq!((decision.action, decision.endpoint_id.as_deref()), (action, endpoint), "{mode} {name}");
        }
        for name in ["foreign.test", "unclassified.example", "198.51.100.7"] {
            let decision = decide(name);
            assert_eq!((decision.action, &*decision.reason), (Action::Direct, "默认出口 · 本机直连"), "{mode} {name}");
        }
        assert!(local.may_proxy());
    }
    assert!(!Policy::local(&json!({ "mode": "smart" }).into(), &sample()).unwrap().may_proxy());
    // 切到本机直连不能掩盖一份无效的策略。
    assert_eq!(Policy::local(&json!({ "mode": "other" }).into(), &sample()).unwrap_err().code(), "ERR_POLICY");
}

/// 系统路由只能表达经过隧道或留在外面，拒绝必须在接管之前指出，不能悄悄变成其中一种。
#[test]
fn routes_cannot_express_a_rejection() {
    let blocked = policy(json!({ "mode": "proxy", "rules": [rule("blocked", "cidr", "192.0.2.0/24", "reject")] }));
    assert_eq!(blocked.routes(&[], &[]).unwrap().unsupported, ["blocked"]);
    let everything = policy(json!({ "mode": "custom", "defaultAction": "reject" }));
    let fault = everything.routes(&[], &[]).unwrap_err();
    assert_eq!((fault.code(), fault.field.as_deref()), ("ERR_POLICY", Some("policy")));
    assert_eq!(everything.decide(&host("unclassified.example")).unwrap().action, Action::Reject);
}

#[test]
fn a_saved_profile_survives_a_round_trip_even_when_invalid() {
    let text = r#"{"mode":"smart","rules":[{"id":"a","enabled":null,"note":[1]}],"unknownAction":"direct"}"#;
    let profile: PolicyProfile = serde_json::from_str(text).unwrap();
    assert_eq!(serde_json::to_string(&profile).unwrap(), text);
    assert_eq!(serde_json::to_string(&PolicyProfile::default()).unwrap(), "{}");
}

#[test]
fn overlapping_site_groups_are_reported_and_the_domestic_group_wins_by_default() {
    let shared = database(json!({
        "version": "test",
        "geosite": { "cn": ["full:cdn.overseas.test"], "foreign": ["overseas.test"] },
        "geoip": { "cn": ["203.0.113.0/24"], "foreign": ["192.0.2.0/24"] },
    }));
    let target = "cdn.overseas.test";
    assert_eq!(action(&Policy::new(&PolicyProfile::default(), &shared).unwrap(), target), Action::Direct);
    let profile = json!({ "rules": [
        rule("abroad", "geosite", "foreign", "proxy"),
        rule("local", "geosite", "cn", "direct"),
        rule("protected", "suffix", "dev.localhost", "proxy"),
        rule("loopback", "cidr", "127.0.0.0/30", "proxy"),
        rule("harmless", "cidr", "127.0.0.4/30", "direct"),
    ] });
    let custom = Policy::new(&profile.into(), &shared).unwrap();
    assert_eq!(
        custom.conflicts(),
        [
            "规则 1 与 2 动作冲突；重叠部分采用规则 1。",
            "规则 3 涉及系统保留地址；这些地址始终直连。",
            "规则 4 涉及系统保留地址；这些地址始终直连。",
        ]
    );
    assert_eq!(hit(&custom, target), "abroad");
    let reversed =
        json!({ "rules": [rule("local", "geosite", "cn", "direct"), rule("abroad", "geosite", "foreign", "proxy")] });
    let reversed = Policy::new(&reversed.into(), &shared).unwrap();
    assert_eq!(reversed.conflicts(), ["规则 1 与 2 动作冲突；重叠部分采用规则 1。"]);
}

/// 两条规则能否同时命中与先后次序无关；应用、名称和地址之间不比较。
#[test]
fn overlaps_are_reported_whichever_rule_comes_first() {
    for (a, b, expected) in [
        (("domain", "x.a.test"), ("suffix", "a.test"), true),
        (("domain", "xa.test"), ("suffix", "a.test"), false),
        (("domain", "a.overseas.test"), ("geosite", "foreign"), true),
        (("domain", "a.mirror.test"), ("geosite", "cn"), false),
        (("suffix", "a.test"), ("suffix", "test"), true),
        (("suffix", "ba.test"), ("suffix", "a.test"), false),
        // 后缀落在分组的条目之下，或分组的条目落在后缀之下。
        (("suffix", "a.overseas.test"), ("geosite", "foreign"), true),
        (("suffix", "test"), ("geosite", "foreign"), true),
        (("suffix", "a.mirror.test"), ("geosite", "cn"), false),
        (("suffix", "notoverseas.test"), ("geosite", "foreign"), false),
        (("geosite", "cn"), ("geosite", "foreign"), false),
        (("app", "org.example.App"), ("app", "org.example.App"), true),
        (("app", "org.example.App"), ("app", "org.example.app"), false),
        (("ip", "192.0.2.255"), ("cidr", "192.0.2.0/24"), true),
        (("ip", "192.0.3.0"), ("cidr", "192.0.2.0/24"), false),
        (("cidr", "::ffff:192.0.2.0/120"), ("geoip", "foreign"), true),
        (("app", "a.test"), ("domain", "a.test"), false),
        (("suffix", "a.test"), ("ip", "192.0.2.1"), false),
    ] {
        for (first, second) in [(a, b), (b, a)] {
            let rules = [rule("1", first.0, first.1, "proxy"), rule("2", second.0, second.1, "proxy")];
            let policy = policy(json!({ "rules": rules }));
            let reported: &[&str] =
                if expected { &["规则 1 与 2 匹配重叠；重叠部分采用规则 1。"] } else { &[] };
            assert_eq!(policy.conflicts(), reported, "{first:?} {second:?}");
        }
    }
}

#[test]
fn only_policies_that_can_proxy_need_routes() {
    for (profile, expected) in [
        (json!({}), true),
        (json!({ "mode": "auto" }), true),
        (json!({ "mode": "direct" }), false),
        (json!({ "mode": "direct", "rules": [rule("a", "app", "x", "direct")] }), false),
        (
            json!({ "mode": "direct", "rules": [with(rule("a", "app", "x", "proxy"), json!({ "enabled": false }))] }),
            false,
        ),
        (json!({ "mode": "direct", "rules": [rule("a", "app", "x", "proxy")] }), true),
    ] {
        assert_eq!(policy(profile.clone()).may_proxy(), expected, "{profile}");
    }
}

/// 用标准库的地址类型解释最终下发的前缀，不复用策略引擎的区间运算。
fn routed(prefixes: &[String], ip: &str) -> bool {
    prefixes.iter().any(|prefix| {
        let (base, length) = prefix.split_once('/').unwrap();
        let length: u32 = length.parse().unwrap();
        match (base.parse::<Ipv4Addr>(), ip.parse::<Ipv4Addr>()) {
            (Ok(base), Ok(ip)) => (u32::from(base) ^ u32::from(ip)).checked_shr(32 - length).unwrap_or(0) == 0,
            (Err(_), Err(_)) => {
                let [base, ip] = [base, ip].map(|text| u128::from(text.parse::<Ipv6Addr>().unwrap()));
                (base ^ ip).checked_shr(128 - length).unwrap_or(0) == 0
            }
            _ => false,
        }
    })
}

fn captured(plan: &Projection, ip: &str) -> bool {
    routed(&plan.included, ip) && !routed(&plan.excluded, ip)
}

#[test]
fn projection_agrees_with_every_decision_in_both_families() {
    let rules = json!([
        rule("outer4", "ip", "203.0.113.14", "direct"),
        rule("outer6", "cidr", "2001:db8:1::30/125", "direct"),
        rule("special", "ip", "203.0.113.17", "direct"),
        rule("v4", "cidr", "203.0.113.0/25", "proxy"),
        rule("v6", "cidr", "2001:db8:1::/121", "proxy"),
        rule("override", "ip", "fd00::11", "proxy"),
        rule("abroad", "geoip", "foreign", "direct"),
    ]);
    let bypass = texts(&["203.0.113.14", "2001:db8:1::30/125"]);
    let outer = texts(&["203.0.113.14/32", "2001:db8:1::30/125"]);
    let fixed = ["127.0.0.1", "::1", "192.0.2.2", "2001:db8:2::ab", "fd00::11", "fd00::12", "198.51.100.1"];
    let mut ips = texts(&fixed);
    ips.extend((0..256).flat_map(|i| [format!("203.0.113.{i}"), format!("2001:db8:1::{i:x}")]));
    for extra in [
        json!({}),
        json!({ "mode": "proxy" }),
        json!({ "mode": "auto" }),
        json!({ "mode": "direct" }),
        json!({ "mode": "custom" }),
        json!({ "unknownAction": "direct" }),
    ] {
        let policy = policy(with(extra.clone(), json!({ "rules": rules })));
        let plan = policy.routes(&bypass, &[]).unwrap();
        assert_eq!(plan.unsupported, [""; 0]);
        for ip in &ips {
            let expected = !routed(&outer, ip) && action(&policy, ip) != Action::Direct;
            assert_eq!(captured(&plan, ip), expected, "{extra} {ip}");
        }
    }
}

#[test]
fn a_forced_proxy_rule_must_not_cover_a_loop_exclusion() {
    for (kind, value, address) in [
        ("ip", "192.0.2.7", "::ffff:192.0.2.7"),
        ("ip", "2001:db8:2::7", "2001:db8:2::/64"),
        ("cidr", "203.0.113.0/25", "203.0.113.14"),
        ("cidr", "2001:db8:1::/121", "2001:db8:1::30/125"),
        ("geoip", "foreign", "192.0.2.200"),
        ("geoip", "cn", "2001:db8:1::7"),
    ] {
        let force = rule("force", kind, value, "proxy");
        let allowed = rule("exception", if address.contains('/') { "cidr" } else { "ip" }, address, "direct");
        let bypass = texts(&[address]);
        let fault = policy(json!({ "rules": [force, allowed] })).routes(&bypass, &[]).unwrap_err();
        assert_eq!((fault.code(), fault.field.as_deref()), ("ERR_POLICY_BYPASS_ROUTE", Some("policy")), "{address}");
        let message = format!("用户规则 1 · {kind} {value}：强制代理范围与 TUN 防循环排除项冲突。");
        assert_eq!(fault.to_string(), message);
        assert!(policy(json!({ "rules": [allowed, force] })).routes(&bypass, &[]).is_ok(), "{address}");
        let disabled = with(force, json!({ "enabled": false }));
        assert!(policy(json!({ "rules": [disabled] })).routes(&bypass, &[]).is_ok(), "{address}");
    }
    let partial = policy(json!({ "rules": [
        rule("allowed", "ip", "192.0.2.7", "direct"),
        rule("rest", "cidr", "192.0.2.0/24", "proxy"),
    ] }));
    let fault = partial.routes(&texts(&["192.0.2.0/28"]), &[]).unwrap_err();
    assert_eq!(fault.code(), "ERR_POLICY_BYPASS_ROUTE");
    assert!(fault.to_string().starts_with("用户规则 2 "));
    let plan = partial.routes(&texts(&["127.0.0.1", "192.0.2.7"]), &[]).unwrap();
    assert!(captured(&plan, "192.0.2.8") && !captured(&plan, "192.0.2.7"));
    assert_eq!(partial.routes(&texts(&["fe80::1%en0"]), &[]).unwrap_err().code(), "");
}

#[test]
fn tunnel_dns_must_not_fall_inside_a_forced_direct_range() {
    for (kind, value, address) in [
        ("ip", "10.0.0.53", "10.0.0.53"),
        ("ip", "fd00::53", "fd00::53"),
        ("cidr", "10.0.0.0/8", "10.0.0.53"),
        ("cidr", "fd00::/8", "fd00::53"),
        ("geoip", "cn", "203.0.113.5"),
        ("geoip", "foreign", "2001:db8:2::53"),
    ] {
        let direct = rule("local", kind, value, "direct");
        let allow = rule("dns", "ip", address, "proxy");
        let dns = texts(&[address]);
        let fault = policy(json!({ "rules": [direct, allow] })).routes(&[], &dns).unwrap_err();
        assert_eq!((fault.code(), fault.field.as_deref()), ("ERR_POLICY_DNS_ROUTE", Some("dnsServers")), "{address}");
        let message = format!("用户规则 1 · {kind} {value}：强制直连范围与隧道 DNS 地址冲突。");
        assert_eq!(fault.to_string(), message);
        for rules in [json!([allow, direct]), json!([])] {
            assert!(captured(&policy(json!({ "rules": rules })).routes(&[], &dns).unwrap(), address), "{address}");
        }
    }
}

#[test]
fn tunnel_dns_outranks_private_and_domestic_defaults_but_not_reserved_or_excluded_addresses() {
    let dns = ["10.0.0.53", "fd00::53", "203.0.113.53", "2001:db8:1::53"];
    for mode in ["smart", "direct"] {
        let policy = policy(json!({ "mode": mode }));
        let plan = policy.routes(&[], &texts(&dns)).unwrap();
        for ip in dns {
            assert!(captured(&plan, ip), "{mode} {ip}");
            assert!(!captured(&plan, &ip.replace("53", "54")), "{mode} {ip}");
        }
        let bypass = texts(&["fd00::/8", "10.0.0.53"]);
        for ip in [
            "127.0.8.1",
            "::ffff:7f00:1",
            "ff02::fb",
            "::1",
            "0.0.0.0",
            "fd00::53",
            "10.0.0.53",
            "dns.local",
            "fe80::53%en0",
        ] {
            let fault = policy.routes(&bypass, &texts(&[ip])).unwrap_err();
            assert_eq!((fault.code(), fault.field.as_deref()), ("ERR_POLICY_DNS_ROUTE", Some("dnsServers")), "{ip}");
            let message = format!("隧道 DNS 需要有效的独立 IP，不能使用系统保留地址或排除地址：{ip}");
            assert_eq!(fault.to_string(), message);
        }
    }
}

#[test]
fn rules_that_routes_cannot_express_are_named_and_disabled_ones_are_ignored() {
    let policy_with_rules = policy(json!({ "mode": "direct", "rules": [
        rule("app", "app", "org.example.app", "direct"),
        rule("domain", "domain", "example.test", "proxy"),
        rule("site", "geosite", "foreign", "direct"),
        with(rule("line", "ip", "192.0.2.1", "proxy"), json!({ "routeID": "uu" })),
        with(rule("endpoint", "cidr", "2001:db8::/48", "proxy"), json!({ "endpointID": "exit" })),
        with(rule("disabled", "suffix", "local", "proxy"), json!({ "enabled": false })),
        rule("plain", "ip", "192.0.2.2", "proxy"),
    ] }));
    let plan = policy_with_rules.routes(&[], &[]).unwrap();
    assert_eq!(plan.unsupported, ["app", "domain", "site", "line", "endpoint"]);
    assert_eq!(policy(json!({ "mode": "direct" })).routes(&[], &[]).unwrap(), Projection::default());
}

#[test]
fn a_family_sent_direct_leaves_no_contradictory_default_routes() {
    let whole = [rule("v4", "cidr", "0.0.0.0/0", "direct"), rule("v6", "cidr", "::/0", "direct")];
    let both = policy(json!({ "mode": "proxy", "rules": whole }));
    assert_eq!(both.routes(&[], &[]).unwrap(), Projection::default());
    let v4 = policy(json!({ "mode": "proxy", "rules": [whole[0]] })).routes(&[], &[]).unwrap();
    assert_eq!(v4.included, ["::/0"]);
    assert_eq!(v4.excluded, ["::/127", "ff00::/8"]);
    let force = rule("force", "ip", "8.8.8.8", "proxy");
    let plan = policy(json!({ "mode": "proxy", "rules": [force, whole[0], whole[1]] })).routes(&[], &[]).unwrap();
    assert!(captured(&plan, "8.8.8.8"));
    for ip in ["8.8.8.7", "8.8.8.9", "2001:4860:4860::8888"] {
        assert!(!captured(&plan, ip), "{ip}");
    }
}
