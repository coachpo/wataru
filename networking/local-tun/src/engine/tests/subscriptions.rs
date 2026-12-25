//! 订阅快照的校验、热更新与匹配。

use super::{
    super::{
        Decide, Evidence, Family, Owner, Refusal, Subject,
        config::Config,
        subscriptions::{Match, Subscriptions, respond},
    },
    Folder,
};
use futures::{FutureExt, future::LocalBoxFuture, poll};
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    fs::{self, File},
    io,
    net::IpAddr,
    os::unix::fs::symlink,
    pin::pin,
    process::Command,
    rc::Rc,
};
use tokio::sync::oneshot;
use twinferry_policy::{
    address::{format_ip, parse_ip},
    domains::domain,
};

const TARGETS: [&str; 3] = ["primary", "b", "group:pool"];
const INVALID: Refusal = Refusal("subscription_invalid");

/// 每次都不同的 UUID。
fn uuid() -> String {
    thread_local!(static NEXT: Cell<u64> = const { Cell::new(0) });
    let number = NEXT.replace(NEXT.get() + 1);
    format!("0a1b2c3d-4e5f-6071-8293-{number:012x}")
}

fn condition(kind: &str, value: &str) -> Value {
    json!({ "type": kind, "value": value, "noResolve": false, "line": 1 })
}

/// 来源自身的一条规则。
struct Line(&'static str, String, &'static str, bool);

fn rule(kind: &'static str, value: impl Into<String>, policy: &'static str) -> Line {
    Line(kind, value.into(), policy, false)
}

/// 标有 `no-resolve` 的规则。
fn known(kind: &'static str, value: impl Into<String>, policy: &'static str) -> Line {
    Line(kind, value.into(), policy, true)
}

fn source_with(rules: impl IntoIterator<Item = Line>, providers: Value, allow_resolve: bool) -> Value {
    let mut mapping = json!({});
    let mut list = Vec::new();
    for (index, Line(kind, value, policy, no_resolve)) in rules.into_iter().enumerate() {
        mapping[policy] = match policy {
            "A" => "primary",
            "B" => "b",
            "Pool" => "group:pool",
            "DIRECT" => "direct",
            "REJECT" => "reject",
            _ => unreachable!("{policy}"),
        }
        .into();
        list.push(
            json!({ "type": kind, "value": value, "policy": policy, "noResolve": no_resolve, "line": index + 10 }),
        );
    }
    json!({ "id": uuid(), "allowResolve": allow_resolve, "rules": list, "providers": providers, "mapping": mapping })
}

fn source(rules: impl IntoIterator<Item = Line>) -> Value {
    source_with(rules, json!([]), false)
}

/// 只有一条规则引用规则集 `set` 的来源。
fn source_of_set(behavior: &str, rules: Vec<Value>) -> Value {
    source_with([rule("RULE-SET", "set", "A")], json!([{ "name": "set", "behavior": behavior, "rules": rules }]), false)
}

/// 在 JSON 对象上替换或补充字段。
fn with(mut object: Value, fields: Value) -> Value {
    object.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
    object
}

fn snapshot(sources: &[&Value]) -> Value {
    json!({ "version": 1, "revision": uuid(), "sources": sources })
}

/// 发布快照的目录，以及从它打开的订阅。
struct Storage(Folder);

impl Storage {
    fn new(sources: &[&Value]) -> Self {
        let storage = Self(Folder::new());
        storage.publish(&snapshot(sources));
        storage
    }

    fn publish(&self, snapshot: &Value) {
        self.0.publish("rules.json", snapshot.to_string());
    }

    fn open_with(&self, required: bool) -> Result<Subscriptions, Refusal> {
        let config = json!({ "subscriptionsPath": self.0.file("rules.json"), "requireSubscriptions": required });
        let config: Config = serde_json::from_value(config).unwrap();
        let is_valid = |target: &str| TARGETS.contains(&target) || matches!(target, "direct" | "reject");
        Subscriptions::open(&config, is_valid).map(|subscriptions| subscriptions.expect("已配置路径"))
    }

    fn try_open(&self) -> Result<Subscriptions, Refusal> {
        self.open_with(false)
    }

    fn open(&self) -> Subscriptions {
        self.try_open().unwrap()
    }
}

/// 最近一次更新失败的说明。
fn failure(subscriptions: &Subscriptions) -> Option<&'static str> {
    subscriptions.state.borrow().failure.as_ref().map(|failure| failure.message)
}

/// 记录查询的来源进程和物理解析。
#[derive(Default)]
struct Lookups {
    process: Option<&'static str>,
    address: Option<&'static str>,
    owners: Cell<usize>,
    resolved: RefCell<Vec<(String, Family)>>,
}

impl Lookups {
    fn process(process: &'static str) -> Self {
        Self { process: Some(process), ..Self::default() }
    }

    fn address(address: &'static str) -> Self {
        Self { address: Some(address), ..Self::default() }
    }
}

impl Evidence for Lookups {
    fn owner(&self) -> LocalBoxFuture<'_, Rc<Owner>> {
        self.owners.update(|count| count + 1);
        let owner = Owner { process: self.process.map(str::to_owned), ..Owner::default() };
        async { Rc::new(owner) }.boxed_local()
    }

    fn resolve<'a>(&'a self, host: &'a str, family: Family) -> LocalBoxFuture<'a, Decide<IpAddr>> {
        self.resolved.borrow_mut().push((host.to_owned(), family));
        let address = self.address.map(|address| address.parse().unwrap()).ok_or(Refusal("dns_failed"));
        async move { address }.boxed_local()
    }
}

/// 一条到 443 端口的 IPv4 连接，`adjust` 修改其余条件。
async fn choose_with(
    subscriptions: &Subscriptions,
    host: &str,
    evidence: &dyn Evidence,
    adjust: impl FnOnce(&mut Subject<'_>),
) -> Decide<Option<Match>> {
    let address = parse_ip(host);
    let host = address.map_or_else(|| domain(host).unwrap().into_owned(), format_ip);
    let mut subject = Subject::new(&host, address, Some(Family::V4), 443, evidence);
    adjust(&mut subject);
    subscriptions.choose(&subject).await
}

async fn choose(subscriptions: &Subscriptions, host: &str) -> Option<Match> {
    choose_with(subscriptions, host, &Lookups::default(), |_| {}).await.unwrap()
}

/// 命中的目标，没有命中时为空串。
async fn target(subscriptions: &Subscriptions, host: &str) -> String {
    choose(subscriptions, host).await.map(|found| found.target).unwrap_or_default()
}

#[tokio::test]
async fn sources_keep_first_match_priority_and_report_only_local_identifiers() {
    let first = source([
        rule("DOMAIN", "API.测试", "Pool"),
        rule("DOMAIN-WILDCARD", "api.*.e?ample", "B"),
        rule("DOMAIN-KEYWORD", "cdn", "DIRECT"),
        rule("DOMAIN-SUFFIX", "example", "REJECT"),
    ]);
    let second = source([rule("DOMAIN", "app.example", "A"), rule("DST-PORT", "3000/8000-8100", "A")]);
    let storage = Storage::new(&[&first, &second]);
    let engine = storage.open();
    let id = first["id"].as_str().unwrap().to_owned();
    let hit = Match { source_id: id, rule_id: "10".to_owned(), target: "group:pool".to_owned() };
    assert_eq!(choose(&engine, "api.xn--0zwm56d.").await, Some(hit));
    for (host, expected) in
        [("api.a.b.example", "b"), ("cdn.example", "direct"), ("app.example", "reject"), ("notexample", "")]
    {
        assert_eq!(target(&engine, host).await, expected, "{host}");
    }
    let hit = choose_with(&engine, "192.0.2.1", &Lookups::default(), |subject| subject.port = 8100).await;
    assert_eq!(hit.unwrap().unwrap().target, "primary");

    storage.publish(&snapshot(&[&second, &first]));
    assert_eq!(choose(&engine, "app.example").await.unwrap().source_id, second["id"].as_str().unwrap());
    storage.publish(&snapshot(&[]));
    assert_eq!(choose(&engine, "app.example").await, None);
}

#[tokio::test]
async fn wildcard_rules_match_characters_across_labels() {
    let is_match = async |pattern: &str, host: &str| {
        let engine = Storage::new(&[&source([rule("DOMAIN-WILDCARD", pattern, "A")])]).open();
        choose(&engine, host).await.is_some()
    };
    for (pattern, host, expected) in [
        ("*.Example.test", "a.example.test", true),
        ("*.example.test", "a.b.example.test", true),
        ("*.example.test", "example.test", false),
        ("*example.test", "notexample.test", true),
        ("a?c.test", "abc.test", true),
        ("a?c.test", "ac.test", false),
        ("a?c.test", "abbc.test", false),
        ("a*b*c.test", "a.b.b.c.test", true),
        ("a*b*c.test", "a.c.b.test", false),
        ("*.*", "test", false),
        ("a.**", "a.test", true),
        ("a.test", "a.test", true),
        ("a.test", "a.test.example", false),
        // 地址没有域名，不能按文字匹配。
        ("192.*", "192.0.2.1", false),
        ("*", "192.0.2.1", false),
    ] {
        assert_eq!(is_match(pattern, host).await, expected, "{pattern} {host}");
    }
}

#[tokio::test]
async fn domain_sets_match_whole_labels() {
    let values = ["one.test", "+.any.test", ".sub.test", "*.single.test", "a.*.label.test", "+.*.many.test"];
    let entries = values.iter().map(|value| condition("DOMAIN-SET", value)).collect();
    let engine = Storage::new(&[&source_of_set("domain", entries)]).open();
    for host in [
        "one.test",
        "any.test",
        "x.y.any.test",
        "a.b.sub.test",
        "x.single.test",
        "a.b.label.test",
        "x.many.test",
        "y.x.many.test",
    ] {
        assert_eq!(target(&engine, host).await, "primary", "{host}");
    }
    for host in [
        "x.one.test",
        "sub.test",
        "single.test",
        "a.x.single.test",
        "a.b.c.label.test",
        "many.test",
        "notany.test",
        "192.0.2.1",
    ] {
        assert_eq!(target(&engine, host).await, "", "{host}");
    }
}

#[tokio::test]
async fn indexes_prefer_the_first_rule_over_the_narrowest_one() {
    let mut rules = source([
        rule("DOMAIN-SUFFIX", "one.test", "A"),
        rule("DOMAIN", "x.one.test", "B"),
        rule("DOMAIN-SUFFIX", "x.one.test", "B"),
        rule("DOMAIN", "other.test", "Pool"),
        rule("DOMAIN", "other.test", "A"),
        rule("DOMAIN-SUFFIX", "other.test", "B"),
        known("IP-CIDR", "192.0.2.0/24", "A"),
        known("IP-CIDR6", "192.0.2.1/32", "B"),
        known("IP-CIDR6", "2001:db8:1::/48", "Pool"),
        known("IP-CIDR", "::/0", "B"),
        known("IP-CIDR", "0.0.0.0/0", "REJECT"),
    ]);
    // 行号只用来定位，不是次序。
    rules["rules"][0]["line"] = 99.into();
    let engine = Storage::new(&[&rules]).open();
    assert_eq!(choose(&engine, "x.one.test").await.unwrap().rule_id, "99");
    for (host, expected) in [
        ("y.x.one.test", "primary"),
        ("other.test", "group:pool"),
        ("x.other.test", "b"),
        ("192.0.2.1", "primary"),
        ("::ffff:192.0.2.1", "primary"),
        ("2001:db8:1::1", "group:pool"),
        ("2001:db8::1", "b"),
        ("203.0.113.1", "reject"),
    ] {
        assert_eq!(target(&engine, host).await, expected, "{host}");
    }
}

#[tokio::test]
async fn an_address_resolved_later_does_not_satisfy_an_earlier_rule() {
    let rules = [known("IP-CIDR", "192.0.2.0/24", "REJECT"), rule("IP-CIDR", "192.0.2.0/24", "B")];
    let engine = Storage::new(&[&source_with(rules, json!([]), true)]).open();
    let lookups = Lookups::address("192.0.2.1");
    let hit = choose_with(&engine, "y.test", &lookups, |_| {}).await.unwrap().unwrap();
    assert_eq!(hit.target, "b");
    let hit = choose_with(&engine, "192.0.2.2", &lookups, |_| {}).await.unwrap().unwrap();
    assert_eq!(hit.target, "reject");
    assert_eq!(lookups.resolved.borrow().len(), 1);
}

/// 轮到需要地址的规则才解析，此前的规则优先；解析之后，后面的规则都能使用这个地址。
#[tokio::test]
async fn resolution_waits_for_earlier_rules_and_serves_later_ones() {
    let rules = [
        rule("DOMAIN", "a.test", "A"),
        rule("IP-CIDR", "192.0.2.0/24", "B"),
        rule("DOMAIN", "b.test", "Pool"),
        known("IP-CIDR", "198.51.100.0/24", "REJECT"),
        rule("MATCH", "", "DIRECT"),
    ];
    let engine = Storage::new(&[&source_with(rules, json!([]), true)]).open();
    for (host, address, expected, resolved) in [
        ("a.test", "192.0.2.1", "primary", 0),
        ("b.test", "192.0.2.1", "b", 1),
        ("b.test", "198.51.100.1", "group:pool", 1),
        ("c.test", "198.51.100.1", "reject", 1),
        ("c.test", "203.0.113.1", "direct", 1),
    ] {
        let lookups = Lookups::address(address);
        let hit = choose_with(&engine, host, &lookups, |_| {}).await.unwrap().unwrap();
        assert_eq!((&*hit.target, lookups.resolved.borrow().len()), (expected, resolved), "{host} {address}");
    }
}

#[tokio::test]
async fn address_sets_join_both_families_and_no_resolve_never_queries() {
    let networks = ["192.0.2.128/25", "192.0.2.0/25", "2001:db8:0:1::/64"];
    let networks = networks.map(|network| condition("IP-CIDR", network));
    let set = json!([{ "name": "set", "behavior": "ipcidr", "rules": networks }]);
    let engine = Storage::new(&[&source_with([known("RULE-SET", "set", "A")], set, false)]).open();
    let lookups = Lookups::address("192.0.2.1");
    for (host, expected) in [
        ("192.0.2.0", true),
        ("192.0.2.255", true),
        ("::ffff:192.0.2.128", true),
        ("2001:db8:0:1::1", true),
        ("fake.example", false),
        ("192.0.3.0", false),
        ("2001:db8:0:2::1", false),
    ] {
        let hit = choose_with(&engine, host, &lookups, |_| {}).await.unwrap();
        assert_eq!(hit.is_some(), expected, "{host}");
    }
    assert!(lookups.resolved.borrow().is_empty());
}

/// 同一规则集前后两次引用的结论可以不同：中间的规则解析出了地址。
#[tokio::test]
async fn a_set_reuses_an_address_once_another_rule_has_resolved_it() {
    let set = json!([{ "name": "mix", "behavior": "classical", "rules":
        [condition("DOMAIN", "blocked.test"), condition("IP-CIDR6", "2001:db8::/32")] }]);
    let rules =
        [known("RULE-SET", "mix", "REJECT"), rule("IP-CIDR", "192.0.2.0/24", "A"), known("RULE-SET", "mix", "B")];
    let engine = Storage::new(&[&source_with(rules, set, true)]).open();
    let lookups = Lookups::address("2001:db8::1");
    let hit = choose_with(&engine, "blocked.test", &lookups, |_| {}).await.unwrap().unwrap();
    assert_eq!(hit.target, "reject");
    assert!(lookups.resolved.borrow().is_empty());
    let hit = choose_with(&engine, "ok.test", &lookups, |subject| subject.family = Some(Family::V6)).await;
    assert_eq!(hit.unwrap().unwrap().target, "b");
    assert_eq!(*lookups.resolved.borrow(), [("ok.test".to_owned(), Family::V6)]);
    let preview = choose_with(&engine, "ok.test", &lookups, |subject| subject.preview = true).await;
    assert_eq!(preview, Err(Refusal("resolution_required")));
    assert_eq!(lookups.resolved.borrow().len(), 1);
}

#[tokio::test]
async fn a_failed_resolution_refuses_instead_of_falling_through() {
    let rules = [rule("IP-CIDR", "192.0.2.0/24", "REJECT"), rule("MATCH", "", "DIRECT")];
    let engine = Storage::new(&[&source_with(rules, json!([]), true)]).open();
    // 没有结果，或者得到另一个地址族的地址。
    for lookups in [Lookups::default(), Lookups::address("2001:db8::1")] {
        let result = choose_with(&engine, "a.test", &lookups, |_| {}).await;
        assert_eq!(result, Err(Refusal("dns_failed")));
    }
}

#[tokio::test]
async fn categories_come_from_the_bundled_database_and_never_guess_names() {
    let engine = Storage::new(&[&source([
        rule("GEOSITE", "CN", "A"),
        known("GEOIP", "CN", "B"),
        rule("GEOSITE", "foreign", "Pool"),
        rule("MATCH", "", "REJECT"),
    ])])
    .open();
    for (host, expected) in [
        ("music.qq.com", "primary"),
        ("114.114.114.114", "b"),
        ("2400:3200::1", "b"),
        ("github.com", "group:pool"),
        ("192.0.2.2", "reject"),
    ] {
        assert_eq!(target(&engine, host).await, expected, "{host}");
    }
}

#[tokio::test]
async fn processes_and_ports_are_queried_when_needed_and_unknown_origins_are_refused() {
    let engine = Storage::new(&[&source([
        rule("NETWORK", "udp", "A"),
        rule("DST-PORT", "53", "REJECT"),
        rule("PROCESS-NAME", "Demo", "B"),
        rule("PROCESS-NAME-WILDCARD", "demo*Hel?er", "Pool"),
        rule("SRC-PORT", "5000-5010/6000", "A"),
        rule("NETWORK", "tcp", "DIRECT"),
    ])])
    .open();
    let lookups = Lookups::process("demo");
    let hit = choose_with(&engine, "a.test", &lookups, |subject| subject.port = 53).await;
    assert_eq!(hit.unwrap().unwrap().target, "reject");
    assert_eq!(lookups.owners.get(), 0);
    assert_eq!(choose_with(&engine, "a.test", &lookups, |_| {}).await.unwrap().unwrap().target, "b");
    assert_eq!(lookups.owners.get(), 1);
    for (process, port, expected) in [
        (Some("Demo UI Helper"), None, Ok("group:pool")),
        (Some("other"), Some(6000), Ok("primary")),
        (Some("other"), Some(6001), Ok("direct")),
        (Some("other"), None, Err(Refusal("source_unknown"))),
        (Some("other"), Some(0), Err(Refusal("source_unknown"))),
        (None, Some(5001), Err(Refusal("owner_unknown"))),
        (Some(""), Some(5001), Err(Refusal("owner_unknown"))),
    ] {
        let lookups = Lookups { process, ..Lookups::default() };
        let hit = choose_with(&engine, "a.test", &lookups, |subject| subject.source_port = port).await;
        let hit = hit.map(|hit| hit.unwrap().target);
        assert_eq!(hit.as_deref().map_err(|refusal| *refusal), expected, "{process:?} {port:?}");
    }
}

/// 由用例决定何时返回的解析。
struct Pending(RefCell<Option<oneshot::Receiver<IpAddr>>>);

impl Evidence for Pending {
    fn owner(&self) -> LocalBoxFuture<'_, Rc<Owner>> {
        unreachable!("没有来源规则")
    }

    fn resolve<'a>(&'a self, _: &'a str, _: Family) -> LocalBoxFuture<'a, Decide<IpAddr>> {
        let answer = self.0.take().expect("只解析一次");
        async { Ok(answer.await.unwrap()) }.boxed_local()
    }
}

#[tokio::test]
async fn invalid_or_missing_replacements_keep_the_previous_version() {
    let rules = [rule("IP-CIDR", "192.0.2.0/24", "A"), rule("MATCH", "", "REJECT")];
    let old = source_with(rules, json!([]), true);
    let storage = Storage(Folder::new());
    let engine = storage.open();
    assert_eq!(choose(&engine, "x.test").await, None);
    assert_eq!(failure(&engine), None);

    // 正在等待解析的连接继续使用它开始时的版本。
    storage.publish(&snapshot(&[&old]));
    let (answer, receiver) = oneshot::channel();
    let pending = Pending(RefCell::new(Some(receiver)));
    let mut before = pin!(choose_with(&engine, "x.test", &pending, |_| {}));
    assert!(poll!(&mut before).is_pending());
    storage.publish(&snapshot(&[&source([rule("MATCH", "", "B")])]));
    let current = choose(&engine, "x.test").await;
    assert_eq!(current.as_ref().unwrap().target, "b");
    answer.send("192.0.2.2".parse().unwrap()).unwrap();
    assert_eq!(before.await.unwrap().unwrap().source_id, old["id"].as_str().unwrap());

    let unsupported = snapshot(&[&old, &source([rule("DOMAIN-REGEX", ".*", "B")])]);
    for (content, message) in [
        ("{\"truncated\":".to_owned(), "无法读取订阅快照"),
        (unsupported.to_string(), "不支持的订阅规则类型或嵌套集合"),
        (json!({ "version": 2, "revision": uuid(), "sources": [] }).to_string(), "订阅快照格式、版本或来源数量无效"),
    ] {
        storage.0.publish("rules.json", content);
        assert_eq!(choose(&engine, "x.test").await, current, "{message}");
        assert_eq!(failure(&engine), Some(message));
    }
    let file = storage.0.file("rules.json");
    fs::remove_file(&file).unwrap();
    assert_eq!(choose(&engine, "x.test").await, current);
    assert_eq!(failure(&engine), Some("订阅快照缺失"));

    // 链接指向的内容即使有效也不采用；不能停在管道上，也不读取超过上限的文件。
    storage.0.publish("valid.json", snapshot(&[&old]).to_string());
    let link = || symlink(storage.0.file("valid.json"), &file).unwrap();
    let directory = || fs::create_dir(&file).unwrap();
    let pipe = || assert!(Command::new("mkfifo").arg(&file).status().unwrap().success());
    let oversized = || File::create(&file).unwrap().set_len(48 * 1024 * 1024 + 1).unwrap();
    let impostors: [(&dyn Fn(), _); 4] = [
        (&link, "无法读取订阅快照"),
        (&directory, "订阅快照不可用或过大"),
        (&pipe, "订阅快照不可用或过大"),
        (&oversized, "订阅快照不可用或过大"),
    ];
    for (create, message) in impostors {
        create();
        assert_eq!(choose(&engine, "x.test").await, current);
        assert_eq!(failure(&engine), Some(message));
        assert_eq!(storage.try_open().err(), Some(INVALID));
        fs::remove_file(&file).or_else(|_| fs::remove_dir(&file)).unwrap();
    }

    storage.publish(&snapshot(&[&old]));
    assert_eq!(target(&engine, "192.0.2.7").await, "primary");
    assert_eq!(failure(&engine), None);
}

/// 启动时还没有发布过订阅，之后首次发布的内容又无效：在得到有效版本之前必须一直拒绝。
#[tokio::test]
async fn a_broken_first_version_refuses_until_it_is_replaced() {
    let storage = Storage(Folder::new());
    let engine = storage.open();
    storage.0.publish("rules.json", "[]");
    for _ in 0..2 {
        let result = choose_with(&engine, "a.test", &Lookups::default(), |_| {}).await;
        assert_eq!(result, Err(INVALID));
    }
    storage.publish(&snapshot(&[&source([rule("MATCH", "", "B")])]));
    assert_eq!(target(&engine, "a.test").await, "b");
}

#[tokio::test]
async fn required_subscriptions_need_an_enabled_source_to_start() {
    let storage = Storage(Folder::new());
    let open = || storage.open_with(true);
    assert_eq!(open().err(), Some(INVALID));
    storage.publish(&snapshot(&[]));
    assert_eq!(open().err(), Some(INVALID));
    storage.publish(&snapshot(&[&source([rule("MATCH", "", "DIRECT")])]));
    let engine = open().unwrap();
    assert_eq!(target(&engine, "a.test").await, "direct");
    // 已经开始之后，停用全部订阅照常生效。
    storage.publish(&snapshot(&[]));
    assert_eq!(choose(&engine, "a.test").await, None);
}

#[test]
fn only_an_absolute_path_enables_subscriptions() {
    let open = |config: Value| Subscriptions::open(&serde_json::from_value(config).unwrap(), |_| true);
    assert!(open(json!({})).unwrap().is_none());
    assert_eq!(open(json!({ "subscriptionsPath": "rules.json" })).err(), Some(INVALID));
}

#[tokio::test]
async fn oversized_expansions_do_not_replace_good_rules() {
    let storage = Storage::new(&[&source([rule("MATCH", "", "REJECT")])]);
    let engine = storage.open();
    let globs =
        |length: usize, count: usize| source((0..count).map(|_| rule("DOMAIN-WILDCARD", "*".repeat(length), "DIRECT")));
    storage.publish(&snapshot(&[&globs(510, 270)]));
    assert_eq!(target(&engine, "public.test").await, "reject");
    assert_eq!(failure(&engine), Some("通配符或端口区间总量超限"));
    assert_eq!(storage.try_open().err(), Some(INVALID));
    storage.publish(&snapshot(&[&globs(512, 256)]));
    assert_eq!(target(&engine, "public.test").await, "direct");
}

/// 上限按整份快照合计，恰好用完仍然有效：报错的是越过上限的那一条。
#[test]
fn expansion_limits_are_exact_and_shared_by_all_sources() {
    let repeated = |count, kind, value: &str| source((0..count).map(|_| rule(kind, value, "A")));
    let (globs, ports) = ("*".repeat(512), ["1"; 256].join("/"));
    let half = repeated(128, "DOMAIN-WILDCARD", &globs);
    let label = format!("*{}", ".a".repeat(124));
    let sites = (1..=4001).map(|line| with(condition("DOMAIN-SET", &label), json!({ "line": line }))).collect();
    for (sources, line) in [
        (vec![&half, &repeated(129, "PROCESS-NAME-WILDCARD", &globs)], 138),
        (vec![&half, &repeated(1954, "DST-PORT", &ports)], 1963),
        (vec![&source_of_set("domain", sites)], 4001),
    ] {
        let id = &sources.last().unwrap()["id"];
        let report = json!({ "valid": false, "error": "通配符或端口区间总量超限", "sourceID": id, "line": line });
        assert_eq!(check(&snapshot(&sources)), (1, report));
    }
}

/// 提交给校验命令的候选，返回退出码和输出。
fn check(snapshot: &Value) -> (i32, Value) {
    let (report, code) = respond(json!({ "snapshot": snapshot, "targets": TARGETS }).to_string().as_bytes());
    (code, serde_json::from_str(&report).unwrap())
}

#[test]
fn unsupported_or_inconsistent_sources_are_rejected_with_their_position() {
    let storage = Storage(Folder::new());
    let valid = source([rule("MATCH", "", "A")]);
    let in_set = |behavior, entry| source_of_set(behavior, vec![entry]);
    let unsupported = "不支持的订阅规则类型或嵌套集合";
    let may_resolve = "此地址规则可能触发物理 DNS 查询。请确认允许解析或改用 no-resolve。";
    let bad_entry = "域名集合条目无效";
    let bad_policy = "缺少策略映射或内置动作被替换";
    let bad_source = "订阅快照中的来源字段无效";
    let bad_rule = "规则字段无效";
    for (candidate, message, line) in [
        (source([rule("DOMAIN-REGEX", ".*", "A")]), unsupported, Some(10)),
        (source([rule("IP-CIDR", "192.0.2.0/24", "A")]), may_resolve, Some(10)),
        (source([rule("GEOIP", "cn", "A")]), may_resolve, Some(10)),
        (source([known("GEOIP", "unavailable-geo", "B")]), "本机规则库缺少所需的 GeoIP 或 GeoSite 分类", Some(10)),
        (source([rule("RULE-SET", "missing", "A")]), "未找到已确认的规则集", Some(10)),
        (source([known("IP-CIDR6", "2001:db8::/129", "B")]), "地址或前缀无效", Some(10)),
        (source([known("IP-CIDR", "192.0.2.1", "B")]), "网段缺少前缀长度", Some(10)),
        (source([rule("DST-PORT", "1-88888", "B")]), "端口范围无效", Some(10)),
        (source([rule("DST-PORT", "90-80", "B")]), "端口范围无效", Some(10)),
        (source([rule("SRC-PORT", "0", "B")]), "端口范围无效", Some(10)),
        (source([rule("SRC-PORT", "+80", "B")]), "端口范围无效", Some(10)),
        (source([rule("SRC-PORT", "000080", "B")]), "端口范围无效", Some(10)),
        (source([rule("SRC-PORT", "80/", "B")]), "端口范围无效", Some(10)),
        (source([rule("DOMAIN", "a b.test", "B")]), "规则域名无效", Some(10)),
        (source([rule("DOMAIN-SUFFIX", ".test", "B")]), "规则域名无效", Some(10)),
        (source([rule("NETWORK", "icmp", "B")]), "网络协议无效", Some(10)),
        (source([rule("MATCH", "all", "B")]), "MATCH 不接受条件", Some(10)),
        (source([known("DOMAIN", "a.test", "B")]), "该条件不能使用 no-resolve", Some(10)),
        (in_set("classical", condition("GEOIP", "cn")), may_resolve, Some(10)),
        (in_set("ipcidr", condition("IP-CIDR", "192.0.2.0/24")), may_resolve, Some(10)),
        (in_set("domain", condition("DOMAIN-SET", "x*.test")), "集合的星号须占据完整的一级域名", Some(1)),
        (in_set("domain", condition("DOMAIN-SET", "a.test.")), bad_entry, Some(1)),
        (in_set("domain", condition("DOMAIN-SET", "+.")), bad_entry, Some(1)),
        (in_set("domain", condition("IP-CIDR", "192.0.2.1")), bad_entry, Some(1)),
        (in_set("ipcidr", condition("DOMAIN", "a.test")), "地址集合包含非 IP 规则", Some(1)),
        (in_set("classical", condition("RULE-SET", "set")), unsupported, Some(1)),
        (in_set("classical", condition("MATCH", "")), bad_rule, Some(1)),
        (in_set("regex", condition("DOMAIN", "a.test")), "规则集行为无效", None),
        (
            in_set("ipcidr", with(condition("IP-CIDR", "192.0.2.0/24"), json!({ "noResolve": true }))),
            "集合内的解析选项无效",
            None,
        ),
        (in_set("classical", with(condition("DOMAIN", "a.test"), json!({ "policy": "A" }))), bad_rule, Some(1)),
        (with(valid.clone(), json!({ "mapping": { "A": "unknown" } })), "请重新关联本机入口或启用的策略组", Some(10)),
        (with(valid.clone(), json!({ "mapping": {} })), bad_policy, Some(10)),
        (with(valid.clone(), json!({ "mapping": { "A": 5 } })), bad_policy, Some(10)),
        (with(valid.clone(), json!({ "mapping": { "A": "b", "extra": "direct" } })), "策略映射含多余的目标", None),
        (with(source([rule("MATCH", "", "DIRECT")]), json!({ "mapping": { "DIRECT": "b" } })), bad_policy, Some(10)),
        (
            with(source([rule("MATCH", "", "REJECT")]), json!({ "mapping": { "REJECT": "direct" } })),
            bad_policy,
            Some(10),
        ),
        (with(valid.clone(), json!({ "path": "../request" })), bad_source, None),
        (with(valid.clone(), json!({ "allowResolve": null })), bad_source, None),
        (with(valid.clone(), json!({ "providers": vec![json!({}); 33] })), bad_source, None),
        (
            with(valid.clone(), json!({ "providers": [{ "name": "", "behavior": "domain", "rules": [] }] })),
            "规则集字段无效或名称重复",
            None,
        ),
        (with(valid.clone(), json!({ "rules": [] })), "规则数量超出支持范围", None),
        (with(valid.clone(), json!({ "rules": {} })), "规则数量超出支持范围", None),
        (with(valid.clone(), json!({ "rules": [null] })), "规则行号无效", None),
    ] {
        storage.publish(&snapshot(&[&candidate]));
        assert_eq!(storage.try_open().err(), Some(INVALID), "{message}");
        let mut report = json!({ "valid": false, "error": message, "sourceID": candidate["id"] });
        if let Some(line) = line {
            report["line"] = line.into();
        }
        assert_eq!(check(&snapshot(&[&candidate])), (1, report));
    }
    let repeated = snapshot(&[&valid, &valid]);
    storage.publish(&repeated);
    assert_eq!(storage.try_open().err(), Some(INVALID));
    assert_eq!(check(&repeated), (1, json!({ "valid": false, "error": "订阅标识无效或重复" })));
}

#[test]
fn the_validator_reports_a_position_without_echoing_the_content() {
    assert_eq!(check(&snapshot(&[&source([rule("MATCH", "", "Pool")])])), (0, json!({ "valid": true })));
    let input = source([rule("DOMAIN", "private.test", "Pool"), known("GEOIP", "invalid-name", "A")]);
    let (code, report) = check(&snapshot(&[&input]));
    assert_eq!((code, &report["valid"], &report["line"]), (1, &json!(false), &json!(11)));
    assert_eq!(report["sourceID"], input["id"]);
    let report = report.to_string();
    assert!(!report.contains("private.test") && !report.contains("invalid-name"), "{report}");
}

/// 输出是一行 JSON，没有位置时省略对应的字段。
#[test]
fn the_validator_names_the_first_problem_of_a_request() {
    let id = "0a1b2c3d-4e5f-6071-8293-000000000001";
    let snapshot = with(snapshot(&[]), json!({ "revision": id })).to_string();
    let request = |targets: &str| format!(r#"{{"snapshot":{snapshot},"targets":{targets}}}"#);
    let failed = |message| format!(r#"{{"valid":false,"error":"{message}"}}"#);
    let (invalid, targets) = (failed("候选订阅数据无效"), failed("本机目标列表无效"));
    let structure = failed("订阅快照格式、版本或来源数量无效");
    let valid = r#"{"valid":true}"#.to_owned();
    for (input, expected) in [
        (request("[]"), &valid),
        (format!("\u{feff}{}", request("[]")), &valid),
        (request(r#"["one"]"#), &valid),
        (String::new(), &invalid),
        ("null".to_owned(), &invalid),
        (request("[]") + "x", &invalid),
        ("5".to_owned(), &targets),
        (request("null"), &targets),
        (request(r#"[""]"#), &targets),
        (request(r#"["a\nb"]"#), &targets),
        (request(r#"["a",5]"#), &targets),
        (r#"{"targets":[]}"#.to_owned(), &structure),
        // 控制台写出的 UUID 是大写。
        (request("[]").replace(id, &id.to_uppercase()), &valid),
        (request("[]").replace(id, &id.replace('-', "")), &structure),
        (request("[]").replace(id, &id.replace('a', "g")), &structure),
        (request("[]").replace("\"version\":1", "\"version\":\"1\""), &structure),
        (request("[]").replace("\"version\":1", "\"version\":2,\"version\":1.0"), &valid),
        (request("[]").replace("\"version\":1", "\"version\":1,\"version\":2"), &structure),
    ] {
        let (report, code) = respond(input.as_bytes());
        assert_eq!((&report, code), (expected, i32::from(*expected != valid)), "{input}");
    }
    assert_eq!(respond(&b"{\"targets\":[\"\xff\"]}"[..]).0, invalid);
    let (report, code) = respond(io::repeat(b' '));
    assert_eq!((report, code), (failed("候选订阅快照过大"), 1));
}

/// 重复的字段以最后一个为准，行号按数值输出，策略只认映射里写明的。
#[test]
fn the_last_of_repeated_fields_counts() {
    // 只有一条规则的来源，返回错误说明和行号。
    let outcome = |rule: &str, mapping: &str| {
        let id = uuid();
        let rules = format!(r#""providers":[],"rules":[{rule}],"mapping":{mapping}"#);
        let source = format!(r#"{{"id":"{id}","allowResolve":false,{rules}}}"#);
        let snapshot = format!(r#"{{"version":1,"revision":"{id}","sources":[{source}]}}"#);
        let (report, _) = respond(format!(r#"{{"targets":[],"snapshot":{snapshot}}}"#).as_bytes());
        let report: Value = serde_json::from_str(&report).unwrap();
        (report["error"].as_str().unwrap_or_default().to_owned(), report["line"].clone())
    };
    let rule = r#"{"line":5,"line":1e3,"type":"DOMAIN","\u0074ype":"MATCH","value":"","policy":"P","noResolve":false}"#;
    for (policy, mapping, message, line) in [
        ("DIRECT", r#"{"DIRECT":"reject","DIRECT":"direct"}"#, "", Value::Null),
        ("DIRECT", r#"{"DIRECT":"direct","DIRECT":"reject"}"#, "缺少策略映射或内置动作被替换", json!(1000)),
        ("constructor", "{}", "缺少策略映射或内置动作被替换", json!(1000)),
        ("__proto__", r#"{"__proto__":"direct"}"#, "", Value::Null),
    ] {
        let rule = rule.replace(r#""P""#, &format!("{policy:?}"));
        assert_eq!(outcome(&rule, mapping), (message.to_owned(), line), "{policy} {mapping}");
    }
    for line in ["0", "-1", "1.5", "9007199254740992", "\"1\"", "null", "true"] {
        let rule = rule.replace("1e3", line);
        assert_eq!(outcome(&rule, "{}"), ("规则行号无效".to_owned(), Value::Null), "{line}");
    }
}

#[tokio::test]
async fn large_sets_keep_their_exact_boundaries() {
    let size = 10_000;
    let sites = (0..size).map(|index| condition("DOMAIN-SET", &format!("+.site{index}.test")));
    let networks =
        (0..size).map(|index| condition("IP-CIDR", &format!("198.{}.{}.0/26", 100 + (index >> 8), index % 256)));
    let sets = json!([
        { "name": "sites", "behavior": "domain", "rules": Vec::from_iter(sites) },
        { "name": "ips", "behavior": "ipcidr", "rules": Vec::from_iter(networks) },
    ]);
    let rules = [rule("RULE-SET", "sites", "A"), known("RULE-SET", "ips", "B")];
    let engine = Storage::new(&[&source_with(rules, sets, false)]).open();
    for (host, expected) in
        [("x.site9999.test", "primary"), ("198.139.15.63", "b"), ("198.139.15.64", ""), ("site10000.test", "")]
    {
        assert_eq!(target(&engine, host).await, expected, "{host}");
    }
}
