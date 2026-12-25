//! 推荐方案的次序、绑定与热更新。

use super::{
    super::{
        Clock,
        groups::Groups,
        preview::evaluate,
        recommended::{Match, Recommended},
    },
    *,
};
use twinferry_rule_sources::recommended::{ADS, AI, APPLE_CN, DEVELOPMENT, MEDIA};

/// 由此前的版本写出的快照，`newer` 比随包规则库新，`older` 比它旧，内容相同。
///
/// 大陆列表含 `new.fixture.test`、`full:exact.fixture.test`、`github.com`、`google.com` 和 `192.0.2.0/24`，
/// 境外列表含 `else.fixture.test`、`apple.com.cn` 和 `203.0.113.0/24`。
fn snapshot(name: &str) -> String {
    let snapshots: Value = serde_json::from_str(include_str!("recommended.json")).unwrap();
    snapshots[name].to_string()
}

/// 两个入口和一个按次序选择的策略组。推荐方案的代理绑定到策略组，稳定出口绑定到 `one`。
fn config(folder: &Folder) -> Value {
    let others = ["fixture.test", "baidu.com", "taobao.com", "bilibili.com"];
    let domains = [&AI[..], &ADS, &DEVELOPMENT, &MEDIA, &APPLE_CN, &others].concat();
    json!({
        "entries": [{ "id": "one", "port": 11001 }, { "id": "two", "port": 11002 }],
        "groups": [{ "id": "byOrder", "mode": "fallback", "members": ["two", "one"] }],
        "defaultEntry": "direct",
        "recommended": { "enabled": true, "proxy": "group:byOrder", "stable": "one",
            "path": folder.file("recommended.json") },
        "fakeIP": true, "domains": domains,
        "networks": ["8.8.8.8", "114.114.114.114", "192.168.11.8", "2001:4860:4860::8888"],
    })
}

fn open(config: &Value) -> Decide<Option<Recommended>> {
    let config: Config = serde_json::from_value(config.clone()).unwrap();
    Recommended::open(&config, &Groups::new(&config, Clock::system())?)
}

fn opened(config: &Value) -> Recommended {
    open(config).unwrap().expect("已启用")
}

fn hit(category: &str, target: &str) -> Match {
    Match { rule_id: format!("recommended:{category}"), target: target.to_owned() }
}

/// 从预览入口判定到 443 端口的一个目标。配置无效时没有结果。
fn preview(config: &Value, host: &str) -> Option<Value> {
    evaluate(&json!({ "config": config, "host": host, "port": 443 }).to_string(), false).ok()
}

#[test]
fn presets_come_first_in_a_fixed_order_even_against_newer_regional_lists() {
    let folder = Folder::new();
    let mut config = config(&folder);
    config["recommended"]["blockAds"] = true.into();
    let bundled = opened(&config);
    folder.publish("recommended.json", snapshot("newer"));
    let updated = opened(&config);
    for (category, target, entry, hosts) in [
        ("ads", "reject", None, &["adservice.google.com", "ads.doubleclick.net"][..]),
        (
            "stable",
            "one",
            Some("one"),
            &["gemini.google.com", "generativelanguage.googleapis.com", "api.openai.com", "chatgpt.com"],
        ),
        (
            "development",
            "group:byOrder",
            Some("two"),
            &["github.com", "ghcr.io", "hub.docker.com", "registry-1.docker.io", "raw.githubusercontent.com"],
        ),
        ("media", "group:byOrder", Some("two"), &["www.google.com", "www.youtube.com", "a.googlevideo.com"]),
        ("apple-cn", "direct", Some("direct"), &["apple.cn", "www.apple.com.cn", "www.icloud.com.cn"]),
    ] {
        let action = match target {
            "direct" | "reject" => target,
            _ => "proxy",
        };
        let rule = format!("recommended:{category}");
        for host in hosts {
            assert_eq!(bundled.choose(host), hit(category, target), "{host}");
            assert_eq!(updated.choose(host), hit(category, target), "{host}");
            let mut plan =
                json!({ "action": action, "sourceID": "recommended", "reason": "recommended", "ruleID": rule });
            if let Some(entry) = entry {
                plan["entryID"] = entry.into();
            }
            assert_eq!(preview(&config, host), Some(plan), "{host}");
        }
    }
    for host in ["www.apple.com", "notapple.cn"] {
        assert_eq!(preview(&config, host), Some(json!({ "action": "reject", "reason": "outside" })), "{host}");
    }
    config["recommended"]["blockAds"] = false.into();
    let allowing = opened(&config);
    assert_eq!(allowing.choose("adservice.google.com"), hit("media", "group:byOrder"));
    assert_eq!(allowing.choose("ads.doubleclick.net"), hit("proxy", "group:byOrder"));
}

#[tokio::test(flavor = "local")]
async fn private_targets_are_direct_but_their_names_cannot_be_captured() {
    let folder = Folder::new();
    let mut config = config(&folder);
    let recommended = opened(&config);
    for host in ["office.test.lan", "printer.local", "192.168.11.8", "fd00::1"] {
        assert_eq!(recommended.choose(host), hit("direct", "direct"), "{host}");
    }
    let lab = Lab::new(config.clone());
    assert_eq!(lab.resolve("office.test.lan", A).await, None);
    config["domains"] = json!(["test.lan"]);
    assert_eq!(Lab::try_new(config, |_| {}).err(), Some(Refusal("invalid")));
}

#[test]
fn mainland_targets_are_direct_and_the_rest_is_proxied_unless_overridden() {
    let mut config = config(&Folder::new());
    let plan = |config: &Value, host| preview(config, host).unwrap();
    for host in ["www.baidu.com", "www.taobao.com", "www.bilibili.com", "114.114.114.114", "192.168.11.8"] {
        let plan = plan(&config, host);
        assert_eq!((&plan["action"], &plan["ruleID"]), (&json!("direct"), &json!("recommended:direct")), "{host}");
    }
    for host in ["www.google.com", "8.8.8.8", "2001:4860:4860::8888", "new.fixture.test"] {
        let plan = plan(&config, host);
        assert_eq!((&plan["entryID"], &plan["sourceID"]), (&json!("two"), &json!("recommended")), "{host}");
    }
    for host in ["API.OpenAI.com.", "chatgpt.com"] {
        assert_eq!(plan(&config, host)["entryID"], "one", "{host}");
    }
    assert_eq!(plan(&config, "doubleclick.net")["entryID"], "two");

    config["recommended"]["blockAds"] = true.into();
    let allow = json!({ "id": "local", "type": "domain", "value": "allow.doubleclick.net", "action": "direct" });
    config["profile"] = json!({ "rules": [allow] });
    assert_eq!(plan(&config, "ads.doubleclick.net")["action"], "reject");
    assert_eq!(plan(&config, "allow.doubleclick.net")["ruleID"], "local");
    assert_eq!(plan(&config, "localhost")["action"], "reject");
}

/// 没有启用时使用默认目标；启用之后，绑定失效或者没有入口可用都不能退回到它，因为它可能是直连。
#[test]
fn a_missing_binding_is_an_error_not_a_direct_connection() {
    let folder = Folder::new();
    let mut disabled = config(&folder);
    disabled["recommended"]["enabled"] = false.into();
    assert!(open(&disabled).unwrap().is_none());
    assert!(open(&json!({})).unwrap().is_none());
    let default = json!({ "action": "direct", "reason": "default", "entryID": "direct" });
    assert_eq!(preview(&disabled, "new.fixture.test"), Some(default));

    let mut single = config(&folder);
    single["entries"].as_array_mut().unwrap().pop();
    assert_eq!(preview(&single, "new.fixture.test").unwrap()["entryID"], "one");
    for field in ["proxy", "stable"] {
        for target in ["", "direct", "reject", "not-an-entry", "group:other"] {
            let mut config = config(&folder);
            config["recommended"][field] = target.into();
            assert_eq!(open(&config).err(), Some(Refusal("invalid")), "{field}: {target}");
            assert_eq!(preview(&config, "new.fixture.test"), None, "{field}: {target}");
        }
    }
    let mut empty = config(&folder);
    empty["entries"] = json!([]);
    assert_eq!(open(&empty).err(), Some(Refusal("invalid")));
    let mut elsewhere = config(&folder);
    elsewhere["recommended"]["path"] = folder.file("other.json").to_str().unwrap().into();
    assert_eq!(open(&elsewhere).err(), Some(Refusal("invalid")));

    folder.publish("active.json", "[]");
    single["activePath"] = folder.file("active.json").to_str().unwrap().into();
    let plan = preview(&single, "new.fixture.test").unwrap();
    assert_eq!((&plan["action"], &plan["reason"]), (&json!("reject"), &json!("no_entry")));
}

#[test]
fn damaged_updates_keep_the_last_complete_index() {
    let folder = Folder::new();
    let config = config(&folder);
    let recommended = opened(&config);
    let target = |host| recommended.choose(host).target;
    assert_eq!(target("new.fixture.test"), "group:byOrder");
    folder.publish("recommended.json", snapshot("newer"));
    for (host, expected) in [
        ("new.fixture.test", "direct"),
        ("sub.new.fixture.test", "direct"),
        ("exact.fixture.test", "direct"),
        ("sub.exact.fixture.test", "group:byOrder"),
        ("else.fixture.test", "group:byOrder"),
        ("192.0.2.1", "direct"),
        ("203.0.113.1", "group:byOrder"),
    ] {
        assert_eq!(target(host), expected, "{host}");
    }

    // 摘要不符或者截断的内容，重新开始接管时会报错，已经在用的索引不受影响。
    for content in [&snapshot("newer").replace("209901010000", "209912312359"), "{", ""] {
        folder.publish("recommended.json", content);
        assert_eq!(target("new.fixture.test"), "direct", "{content:.20}");
        assert_eq!(open(&config).err(), Some(Refusal("invalid")), "{content:.20}");
    }
    let file = folder.file("recommended.json");
    fs::remove_file(&file).unwrap();
    assert_eq!(target("new.fixture.test"), "direct");
    fs::create_dir(&file).unwrap();
    assert_eq!(target("new.fixture.test"), "direct");
    fs::remove_dir(&file).unwrap();

    // 比随包规则库旧的快照等于恢复默认。
    folder.publish("recommended.json", snapshot("older"));
    assert_eq!(target("new.fixture.test"), "group:byOrder");
}

#[tokio::test(flavor = "local")]
async fn an_update_moves_only_later_connections() {
    let folder = Folder::new();
    let mut config = config(&folder);
    config["physical4"] = 6.into();
    config["physicalDNS"] = json!(["192.0.2.53"]);
    let lab = Lab::with(config, |host| {
        resolved(host, &["192.0.2.22"]);
    });
    let address = lab.resolve("new.fixture.test", A).await.unwrap();
    let proxied = Action::Proxy { port: 11002, target: "new.fixture.test".to_owned(), alternatives: vec![11001] };
    let direct = Action::Direct { target: "192.0.2.22".parse().unwrap() };
    assert_eq!(lab.open(1, &address).await, proxied);
    folder.publish("recommended.json", snapshot("newer"));
    assert_eq!(lab.open(2, &address).await, direct);
    folder.publish("recommended.json", snapshot("older"));
    assert_eq!(lab.open(3, &address).await, proxied);
}
