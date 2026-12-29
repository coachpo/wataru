//! 运行计划：哪些线路和身份会用到，哪些组合必须拒绝，换配置要付出什么代价。

use serde_json::{Value, json};
use wataru_base::Fault;
use wataru_config::{Change, Configuration, Outlet, Plan, RoutePolicy, Wanted};
use wataru_policy::{Action, Database, Request, database::read_database};

/// 三个出口：`mac` 有 LAN 和 UU 两条线路，`linux` 有 LAN 和 Cloudflare 两条，`idle` 没有任何业务使用。
fn configuration(change: Value) -> Value {
    let tcp = |id: &str, endpoint: &str, port: u16| json!({"id": id, "endpointID": endpoint, "kind": "tcp", "dialHost": "192.0.2.1", "dialPort": port});
    let mut configuration = json!({
        "version": 2,
        "endpoints": [
            {"id": "mac", "name": "书房", "serverName": "mac.test", "caFile": "/id/mac.pem", "tokenFile": "/id/mac"},
            {"id": "linux", "serverName": "linux.test", "tokenFile": "/id/linux"},
            {"id": "idle", "serverName": "idle.test", "tokenFile": "/id/idle"},
        ],
        "routes": [
            tcp("mac-lan", "mac", 1),
            {
                "id": "mac-uu", "endpointID": "mac", "kind": "uu",
                "uu": {"deviceID": "device", "exitHost": "127.0.0.1", "exitPort": 57723},
            },
            tcp("linux-lan", "linux", 2),
            {
                "id": "linux-cf", "endpointID": "linux", "kind": "cloudflare",
                "cloudflare": {"hostname": "exit.example.com"},
            },
            tcp("idle-lan", "idle", 3),
        ],
        "selection": {"routeID": "mac-uu", "policy": "automatic"},
    });
    for (name, value) in change.as_object().unwrap() {
        configuration[name] = value.clone();
    }
    configuration
}

fn plan(change: Value) -> Result<Plan, Fault> {
    Plan::new(Configuration::parse(configuration(change))?)
}

fn routes(plan: &Plan) -> Vec<&str> {
    plan.routes().iter().map(|route| route.id.as_str()).collect()
}

fn endpoints(plan: &Plan) -> Vec<&str> {
    plan.endpoints().map(|endpoint| endpoint.id.as_str()).collect()
}

fn rules(rules: Value) -> Value {
    json!({"mode": "smart", "rules": rules})
}

fn proxy(id: &str, field: &str, value: &str) -> Value {
    json!({"id": id, "type": "suffix", "value": format!("{id}.test"), "action": "proxy", field: value})
}

/// 出错的设置项和文字。
fn refusal(change: Value) -> (String, String) {
    let fault = plan(change).unwrap_err();
    assert_eq!(fault.code(), "ERR_CONFIG", "{fault}");
    (fault.field.as_deref().unwrap_or_default().to_owned(), fault.to_string())
}

#[test]
fn only_lines_that_may_carry_traffic_are_planned() {
    let named = |id: &str| rules(json!([proxy("named", "routeID", id)]));
    let owned = |id: &str| rules(json!([proxy("owned", "endpointID", id)]));
    let disabled = {
        let mut policy = named("linux-cf");
        policy["rules"][0]["enabled"] = false.into();
        policy
    };
    let locked = json!({"routeID": "mac-uu", "policy": "locked"});
    let local = json!({"direct": true, "routeID": "mac-uu", "policy": "automatic"});
    for (change, expected_routes, expected_endpoints) in [
        // 所选线路排在最前，其余保持配置的次序。
        (json!({}), vec!["mac-uu", "mac-lan"], vec!["mac"]),
        (json!({"selection": locked}), vec!["mac-uu"], vec!["mac"]),
        (json!({"policy": named("linux-cf")}), vec!["mac-uu", "mac-lan", "linux-cf"], vec!["mac", "linux"]),
        (json!({"policy": owned("linux")}), vec!["mac-uu", "mac-lan", "linux-lan", "linux-cf"], vec!["mac", "linux"]),
        (json!({"policy": disabled}), vec!["mac-uu", "mac-lan"], vec!["mac"]),
        // 锁定只约束默认出口；规则点名的线路照常使用。
        (json!({"selection": locked, "policy": named("mac-lan")}), vec!["mac-uu", "mac-lan"], vec!["mac"]),
        (json!({"selection": locked, "policy": owned("mac")}), vec!["mac-uu"], vec!["mac"]),
        // 本机直连不碰任何出口，除非规则强制代理。
        (json!({"selection": local}), vec![], vec![]),
        (json!({"selection": local, "policy": named("linux-lan")}), vec!["linux-lan"], vec!["linux"]),
        (
            json!({"selection": local, "policy": rules(json!([proxy("any", "routeID", "mac-lan")]))}),
            vec!["mac-lan"],
            vec!["mac"],
        ),
        // 固定映射不做分流，规则不会让它多用线路。
        (
            json!({"inbound": {"fixedTarget": "db.test:5432"}, "selection": locked, "policy": owned("linux")}),
            vec!["mac-uu"],
            vec!["mac"],
        ),
    ] {
        let plan = plan(change.clone()).unwrap();
        assert_eq!((routes(&plan), endpoints(&plan)), (expected_routes, expected_endpoints), "{change}");
    }
}

/// 没有写明出口的强制代理规则跟随默认出口，选了本机直连时使用保留的远端选择。
#[test]
fn rules_without_an_exit_follow_the_default() {
    let forced = rules(json!([{"id": "a", "type": "suffix", "value": "a.test", "action": "proxy"}]));
    let local =
        plan(json!({"selection": {"direct": true, "routeID": "linux-cf", "policy": "locked"}, "policy": forced}));
    let local = local.unwrap();
    assert!(local.is_direct() && local.needs_routes());
    assert_eq!(routes(&local), ["linux-cf"]);
    let remote = plan(json!({"selection": {"endpointID": "linux"}, "policy": forced})).unwrap();
    assert_eq!(routes(&remote), ["linux-lan", "linux-cf"]);

    let bare = json!({"version": 2, "selection": {"direct": true}, "policy": forced});
    let fault = Plan::new(Configuration::parse(bare).unwrap()).unwrap_err();
    assert_eq!(fault.field.as_deref(), Some("policy"));
    assert_eq!(fault.to_string(), "规则 1 要求经过代理，但没有可用的远端出口。请添加出口，或停用这条规则。");
}

#[test]
fn an_exit_is_never_guessed() {
    let selection = |selection: Value| json!({"selection": selection});
    for (change, field, message) in [
        (selection(json!({})), "selection", "请先选择出口，或改用本机直连。"),
        (selection(json!({"routeID": "gone"})), "selection", "所选线路不存在，请重新选择。"),
        (selection(json!({"endpointID": "gone"})), "selection", "所选出口没有可用的线路，请先添加线路。"),
        (
            selection(json!({"endpointID": "linux", "routeID": "mac-uu"})),
            "selection",
            "所选线路不属于所选出口，请重新选择。",
        ),
        (selection(json!({"endpointID": "mac", "policy": "locked"})), "selection", "锁定线路时必须指明是哪一条。"),
        // 保留的远端选择即使暂时不用也不能悬空。
        (selection(json!({"direct": true, "routeID": "gone"})), "selection", "所选线路不存在，请重新选择。"),
        (
            json!({"selection": {"direct": true}, "inbound": {"fixedTarget": "db.test:5432"}}),
            "selection",
            "固定 TCP 映射必须经过远端出口，不能使用本机直连。",
        ),
        (
            json!({"policy": rules(json!([proxy("a", "routeID", "gone")]))}),
            "policy",
            "规则 1 指定的线路不存在，或不属于指定的出口。",
        ),
        (
            json!({"policy": rules(json!([proxy("a", "routeID", "mac-lan"), proxy("b", "endpointID", "gone")]))}),
            "policy",
            "规则 2 指定的出口不存在，或没有线路。",
        ),
    ] {
        assert_eq!(refusal(change.clone()), (field.to_owned(), message.to_owned()), "{change}");
    }
}

#[test]
fn idle_lines_may_be_unfinished_but_used_ones_may_not() {
    let unfinished = |id: &str, transport: Value| {
        let mut route = json!({"id": id, "endpointID": "idle"});
        route.as_object_mut().unwrap().extend(transport.as_object().unwrap().clone());
        let mut routes = configuration(json!({}))["routes"].clone();
        routes.as_array_mut().unwrap().push(route);
        routes
    };
    for (transport, field) in [
        (json!({"kind": "tcp", "dialHost": "", "dialPort": 1}), "dialHost"),
        (json!({"kind": "tcp", "dialHost": "192.0.2.1", "dialPort": 0}), "dialHost"),
        (json!({"kind": "tcp", "dialHost": "127.0.0.1", "dialPort": 57724}), "dialPort"),
        (json!({"kind": "uu", "uu": {"deviceID": " ", "exitHost": "127.0.0.1", "exitPort": 1}}), "device"),
        (json!({"kind": "uu", "uu": {"deviceID": "d", "exitHost": "", "exitPort": 1}}), "exitHost"),
        (json!({"kind": "cloudflare", "cloudflare": {"hostname": "https://exit.example.com"}}), "hostname"),
    ] {
        let routes = unfinished("broken", transport.clone());
        assert!(plan(json!({"routes": routes})).is_ok(), "{transport}");
        let fault = plan(json!({"routes": routes, "selection": {"routeID": "broken"}})).unwrap_err();
        assert_eq!((fault.field.as_deref(), fault.route_id.as_deref()), (Some(field), Some("broken")), "{transport}");
    }
}

#[test]
fn values_are_checked_before_anything_starts() {
    for (change, field) in [
        (json!({"inbound": {"listenHost": ""}}), "listenHost"),
        (json!({"inbound": {"connectTimeoutMs": 0}}), "connectSeconds"),
        (json!({"inbound": {"stallTimeoutMs": 2_147_483_648_u64}}), "stallSeconds"),
        (json!({"inbound": {"fixedTarget": ""}}), "fixedTarget"),
        (json!({"inbound": {"fixedTarget": "db.test"}}), "fixedTarget"),
        (json!({"dnsServers": ["dns.test"]}), "dnsServers"),
        (json!({"capture": {"mode": "tun"}}), "mtu"),
        (json!({"capture": {"mode": "tun", "mtu": 1279}}), "mtu"),
        (json!({"capture": {"mode": "system"}, "inbound": {"fixedTarget": "db.test:1"}}), "capture"),
        (json!({"endpoints": [{"id": "mac"}, {"id": "mac"}]}), "endpoints"),
        (json!({"endpoints": [{"id": "mac"}]}), "routes"),
    ] {
        assert_eq!(refusal(change.clone()).0, field, "{change}");
    }
    for version in [json!({}), json!({"version": 1}), json!({"version": 3}), json!({"version": "2"})] {
        assert_eq!(Configuration::parse(version.clone()).unwrap_err().code(), "ERR_CONFIG_VERSION", "{version}");
    }
}

/// 规则能用哪些线路由锁定、归属和网络类别共同决定，没有交集时报错。
#[test]
fn exclusions_only_matter_to_address_tunnels() {
    let kept = |mode: &str| json!({"bypass": ["not-a-range"], "capture": {"mode": mode, "mtu": 1280}});
    plan(kept("system")).unwrap();
    assert_eq!(refusal(kept("tun")).0, "bypass");
}

#[test]
fn eligible_lines_never_leave_the_wanted_exit() {
    let policy = rules(json!([proxy("a", "endpointID", "linux"), proxy("b", "routeID", "mac-lan")]));
    let locked = json!({"routeID": "mac-uu", "policy": "locked"});
    let plan = plan(json!({"selection": locked, "policy": policy})).unwrap();
    let names = |wanted| {
        let lines = plan.eligible(wanted, "wifi").map_err(|fault| fault.code().to_owned())?;
        Ok::<_, String>(lines.into_iter().map(|line| plan.routes()[line].id.clone()).collect::<Vec<_>>())
    };
    let of_exit = |id| Wanted { endpoint_id: Some(id), route_id: None };
    assert_eq!(names(Wanted::default()).unwrap(), ["mac-uu"]);
    assert_eq!(names(of_exit("linux")).unwrap(), ["linux-lan", "linux-cf"]);
    assert_eq!(names(Wanted { endpoint_id: None, route_id: Some("mac-lan") }).unwrap(), ["mac-lan"]);
    for refused in [
        of_exit("idle"),
        Wanted { endpoint_id: Some("linux"), route_id: Some("mac-lan") },
        Wanted { endpoint_id: None, route_id: Some("idle-lan") },
    ] {
        assert_eq!(names(refused).unwrap_err(), "ERR_ROUTE_RULE");
    }
}

#[test]
fn categories_may_lock_without_dropping_the_other_lines() {
    let plan = plan(json!({"routePolicies": {"metered": "locked", "wired": "preferCloudflare"}})).unwrap();
    assert_eq!(routes(&plan), ["mac-uu", "mac-lan"]);
    assert_eq!(plan.route_policy("metered"), Some(RoutePolicy::Locked));
    assert_eq!(plan.route_policy("wifi"), Some(RoutePolicy::Automatic));
    assert_eq!(plan.eligible(Wanted::default(), "metered").unwrap(), [0]);
    assert_eq!(plan.eligible(Wanted::default(), "wifi").unwrap(), [0, 1]);
    assert!(plan.uses(1, "wifi") && !plan.uses(1, "metered"));
}

fn database() -> Database {
    read_database(None).unwrap()
}

/// 选择本机直连只替换默认去向：用户规则仍按原来的次序生效，拒绝不会变成直连。
#[test]
fn local_keeps_every_user_rule() {
    let policy = rules(json!([
        {"id": "deny", "type": "suffix", "value": "deny.test", "action": "reject"},
        proxy("far", "routeID", "linux-lan"),
    ]));
    let local = plan(json!({"selection": {"direct": true, "routeID": "mac-uu"}, "policy": policy})).unwrap();
    let compiled = local.compile(&database()).unwrap();
    let decide = |host: &str| compiled.decide(&Request { host: Some(host), ..Request::default() }).unwrap();
    assert_eq!(decide("a.deny.test").action, Action::Reject);
    let far = decide("a.far.test");
    assert_eq!((far.action, far.route_id.as_deref()), (Action::Proxy, Some("linux-lan")));
    let rest = decide("www.google.com");
    assert_eq!((rest.action, rest.reason.as_str()), (Action::Direct, "默认出口 · 本机直连"));

    // 保存着的规则有错时，切到本机直连不能掩盖它。
    let broken = rules(json!([{"id": "a", "type": "suffix", "value": "a..test", "action": "direct"}]));
    let broken = plan(json!({"selection": {"direct": true}, "policy": broken})).unwrap();
    assert_eq!(broken.compile(&database()).unwrap_err().code(), "ERR_POLICY");
}

#[test]
fn changes_say_whether_the_listener_must_restart() {
    let base = plan(json!({})).unwrap();
    let renamed = {
        let mut endpoints = configuration(json!({}))["endpoints"].clone();
        endpoints[0]["name"] = "客厅".into();
        // 没有业务使用的出口怎样变化都不影响运行。
        endpoints[2]["tokenFile"] = "/id/other".into();
        endpoints
    };
    let rotated = {
        let mut endpoints = configuration(json!({}))["endpoints"].clone();
        endpoints[0]["tokenFile"] = "/id/new".into();
        endpoints
    };
    for (change, expected, same_exit) in [
        (json!({}), Change::None, true),
        (json!({"endpoints": renamed}), Change::None, true),
        (json!({"endpoints": rotated}), Change::Live, false),
        (json!({"selection": {"routeID": "linux-lan"}}), Change::Live, false),
        (json!({"selection": {"direct": true, "routeID": "mac-uu"}}), Change::Live, false),
        (json!({"policy": {"mode": "proxy"}}), Change::Live, true),
        (json!({"dnsServers": ["9.9.9.9"]}), Change::Live, true),
        (json!({"inbound": {"connectTimeoutMs": 1000}}), Change::Live, true),
        (json!({"inbound": {"listenPort": 1}}), Change::Restart(vec!["listenPort"]), true),
        (
            json!({"inbound": {"listenHost": "::1", "maxConnections": 1}}),
            Change::Restart(vec!["listenHost", "maxConnections"]),
            true,
        ),
        (json!({"capture": {"mode": "system"}}), Change::Live, true),
        (json!({"capture": {"mode": "transparent"}}), Change::Restart(vec!["capture"]), true),
    ] {
        let next = plan(change.clone()).unwrap();
        assert_eq!((base.change(&next), base.same_exit(&next)), (expected, same_exit), "{change}");
    }
    // 系统路由在接管之前就按旧的线路装好，换出口只能重新接管。
    let tun = json!({"mode": "tun", "mtu": 1400, "dnsProxy": true});
    let [near, far] =
        ["mac-uu", "linux-lan"].map(|id| plan(json!({"capture": tun, "selection": {"routeID": id}})).unwrap());
    assert_eq!(near.change(&far), Change::Restart(vec!["capture"]));
    assert_eq!(near.change(&near), Change::None);
}

#[test]
fn address_tunnels_are_checked_against_the_lines_they_run_over() {
    let tun = |change: Value| {
        let mut all =
            json!({"capture": {"mode": "tun", "mtu": 1400}, "selection": {"routeID": "mac-lan", "policy": "locked"}});
        all.as_object_mut().unwrap().extend(change.as_object().unwrap().clone());
        let plan = plan(all).unwrap();
        plan.check_tunnel(&plan.compile(&database()).unwrap())
            .map_err(|fault| fault.field.as_deref().unwrap().to_owned())
    };
    assert_eq!(tun(json!({"policy": {"mode": "proxy"}})), Ok(()));
    // 外层线路需要解析名称，隧道断开后就没有办法再连上。
    assert_eq!(tun(json!({"selection": {"routeID": "mac-uu"}})), Err("capture".into()));
    let app = rules(json!([{"id": "a", "type": "app", "value": "com.example", "action": "direct"}]));
    assert_eq!(tun(json!({"policy": app})), Err("policy".into()));
    assert_eq!(tun(json!({"policy": {"mode": "direct"}})), Err("policy".into()));
}

/// 本机直连的默认配置什么都不需要，未写明的内容不会被当成直连。
#[test]
fn local_needs_no_exit_at_all() {
    let plan = Plan::new(Configuration::local()).unwrap();
    assert_eq!((plan.outlet(), plan.needs_routes()), (&Outlet::Direct(None), false));
    assert_eq!((routes(&plan), endpoints(&plan)), (vec![], vec![]));
    let configuration = plan.configuration();
    assert_eq!((configuration.inbound.listen_host.as_str(), configuration.inbound.listen_port), ("127.0.0.1", 57724));
    let empty = Configuration::parse(json!({"version": 2})).unwrap();
    assert_eq!(Plan::new(empty).unwrap_err().field.as_deref(), Some("selection"));

    let written = serde_json::to_value(configuration).unwrap();
    assert_eq!(&Configuration::parse(written).unwrap(), configuration);
}
