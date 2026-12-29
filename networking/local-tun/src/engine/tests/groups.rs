//! 候选次序、健康状态与主动探测。

use super::{
    super::{
        Clock, decider,
        groups::{Groups, Query, Report},
    },
    *,
};
use std::{cell::Cell, collections::HashSet};

const GROUP: &str = "group:pair";

/// 三个入口 `a`、`b`、`c` 和给定的策略组。
fn config(groups: Value) -> Value {
    let entries = json!([{ "id": "a", "port": 32001 }, { "id": "b", "port": 32002 }, { "id": "c", "port": 32003 }]);
    json!({ "entries": entries, "groups": groups })
}

fn group(id: &str, mode: &str, members: Value) -> Value {
    json!({ "id": id, "mode": mode, "members": members })
}

fn pair(mode: &str) -> Value {
    group("pair", mode, json!(["a", "b"]))
}

fn set(entries: &[&str]) -> HashSet<String> {
    entries.iter().map(|&entry| entry.to_owned()).collect()
}

/// 由用例推进的时间，毫秒。
type Time = Rc<Cell<i64>>;

fn clock(time: &Time) -> Clock {
    let [now, wall] = [time.clone(), time.clone()];
    Clock { now: Rc::new(move || now.get() as f64), wall: Rc::new(move || 1_800_000_000_000 + wall.get()) }
}

/// 一次接管的全部策略组。
struct Chooser {
    groups: Groups,
    time: Time,
}

impl Chooser {
    fn try_new(config: &Value, time: &Time) -> Option<Self> {
        let groups = Groups::new(&serde_json::from_value(config.clone()).unwrap(), clock(time)).ok()?;
        Some(Self { groups, time: time.clone() })
    }

    fn new(config: Value) -> Self {
        Self::try_new(&config, &Rc::default()).unwrap()
    }

    fn advance(&self, ms: i64) {
        self.time.set(self.time.get() + ms);
    }

    fn choose(&self, target: &str, id: Option<u64>, preview: bool, active: &[&str]) -> Vec<String> {
        self.groups.candidates(target, &Query { id, preview, active: &set(active) })
    }

    /// 一条新连接的候选，全部入口都在运行。
    fn candidates(&self, target: &str) -> Vec<String> {
        self.choose(target, None, false, &["a", "b", "c"])
    }

    fn next(&self) -> Vec<String> {
        self.candidates(GROUP)
    }

    fn preview(&self) -> Vec<String> {
        self.choose(GROUP, None, true, &["a", "b", "c"])
    }

    fn pass(&self, entry: &str, latency_ms: f64, id: impl Into<Option<u64>>) {
        self.groups.report(entry, &Report { id: id.into(), ok: true, latency_ms, target: "" });
    }

    fn fail(&self, entry: &str, id: impl Into<Option<u64>>) {
        self.groups.report(entry, &Report { id: id.into(), ok: false, latency_ms: 0.0, target: "" });
    }
}

#[test]
fn groups_cannot_nest_repeat_members_or_reach_beyond_the_registered_entries() {
    let is_accepted = |groups| Chooser::try_new(&config(groups), &Rc::default()).is_some();
    for members in
        [json!([]), json!(["a", "a"]), json!(["a", "direct"]), json!(["a", "reject"]), json!(["group:pair", "b"])]
    {
        assert!(!is_accepted(json!([group("pair", "fallback", members.clone())])), "{members}");
    }
    assert!(!is_accepted(json!([pair("fallback"), pair("fallback")])));
    assert!(!is_accepted(json!([pair("unknown")])));
    for id in ["", " ", "direct", "reject", "group:a"] {
        assert!(!is_accepted(json!([group(id, "fallback", json!(["a"]))])), "{id}");
    }

    let mut disabled = group("off", "fallback", json!(["missing"]));
    disabled["enabled"] = false.into();
    let used = group("pair", "fallback", json!(["missing", "b"]));
    let chooser = Chooser::new(config(json!([used, disabled, group("unused", "fallback", json!(["unselected"]))])));
    for target in [GROUP, "a", "direct", "reject"] {
        assert!(chooser.groups.is_valid(target), "{target}");
    }
    assert_eq!(chooser.next(), ["b"]);
    assert_eq!(chooser.candidates("direct"), ["direct"]);
    for target in ["group:off", "missing", "group:unknown", "group:unused"] {
        assert!(!chooser.groups.is_valid(target), "{target}");
        assert!(chooser.candidates(target).is_empty(), "{target}");
    }
}

#[test]
fn entries_need_distinct_identifiers_that_cannot_be_taken_for_actions() {
    for ids in [["a", "a"], ["a", " "], ["a", "direct"], ["a", "reject"], ["a", "group:a"]] {
        let entries = ids.map(|id| json!({ "id": id, "port": 32001 }));
        assert!(Chooser::try_new(&json!({ "entries": entries }), &Rc::default()).is_none(), "{ids:?}");
    }
}

#[test]
fn failures_back_off_and_late_results_do_not_overwrite_newer_ones() {
    let chooser = Chooser::new(config(json!([pair("fallback")])));
    let first = chooser.next();
    chooser.fail("a", 1);
    chooser.fail("a", 2);
    assert_eq!(first, ["a", "b"], "已发出的选择不被后续反馈重写");
    assert_eq!(chooser.next(), ["b"]);
    chooser.advance(1000);
    assert_eq!(chooser.next(), ["a", "b"]);
    chooser.fail("a", 4);
    chooser.pass("a", 30.0, 3);
    chooser.advance(1500);
    assert_eq!(chooser.next(), ["b"]);
    chooser.advance(500);
    assert_eq!(chooser.next(), ["a", "b"]);
    chooser.pass("a", 150.0, 6);
    chooser.pass("b", 1.0, 7);
    chooser.fail("a", 5);
    assert_eq!(chooser.next(), ["a", "b"]);
}

/// 冷却逐次加倍，封顶 30 秒；成功一次就从头计算。
#[test]
fn repeated_failures_wait_longer_up_to_a_limit() {
    let chooser = Chooser::new(config(json!([pair("fallback")])));
    let wait = |ms: i64| {
        chooser.fail("a", None);
        chooser.advance(ms - 1);
        assert_eq!(chooser.next(), ["b"], "{ms}");
        chooser.advance(1);
        assert_eq!(chooser.next(), ["a", "b"], "{ms}");
    };
    [1000, 2000, 4000, 8000, 16_000, 30_000, 30_000].into_iter().for_each(wait);
    chooser.pass("a", 10.0, None);
    [1000, 2000].into_iter().for_each(wait);
}

#[test]
fn balancing_rotates_new_connections_only_and_skips_failed_entries() {
    let chooser = Chooser::new(config(json!([group("pair", "balance", json!(["b", "c", "a"]))])));
    assert_eq!(chooser.preview(), ["b", "c", "a"], "预览不占用轮转的位置");
    assert_eq!(chooser.next(), ["b", "c", "a"]);
    chooser.fail("c", None);
    assert_eq!(chooser.next(), ["a", "b"]);
    assert_eq!(chooser.next(), ["b", "a"]);
    chooser.advance(1000);
    assert_eq!(chooser.next(), ["c", "a", "b"]);
    let batch: Vec<_> = (0..60).map(|_| chooser.next().remove(0)).collect();
    for id in ["a", "b", "c"] {
        assert_eq!(batch.iter().filter(|first| *first == id).count(), 20, "{id}");
    }
}

#[test]
fn revoked_entries_leave_before_ordering_and_a_fixed_target_is_never_replaced() {
    let chooser = Chooser::new(config(json!([group("pair", "balance", json!(["a", "b", "c"]))])));
    let choose = |target, active: &[&str]| chooser.choose(target, None, false, active);
    let active = ["b", "c"];
    assert!(choose("a", &active).is_empty());
    assert_eq!(choose(GROUP, &active), ["b", "c"]);
    assert_eq!(choose(GROUP, &active), ["c", "b"]);
    assert_eq!(choose(GROUP, &active), ["b", "c"]);
    assert!(choose(GROUP, &[]).is_empty());
    assert_eq!(choose("direct", &active), ["direct"]);
    assert_eq!(choose("direct", &[]), ["direct"]);
}

#[test]
fn automatic_choice_spreads_first_samples_and_resists_jitter_and_outliers() {
    let chooser = Chooser::new(config(json!([pair("auto")])));
    let first = || chooser.next().remove(0);
    assert_eq!(chooser.preview(), ["a", "b"]);
    assert_eq!(chooser.next(), ["a", "b"]);
    assert_eq!(chooser.next(), ["b", "a"]);
    chooser.pass("a", 120.0, None);
    chooser.pass("b", 40.0, None);
    assert_eq!(first(), "b");
    chooser.pass("b", 41.0, None);
    chooser.pass("b", 1400.0, None);
    assert_eq!(first(), "b");
    chooser.pass("a", 39.0, None);
    chooser.pass("a", 39.0, None);
    assert_eq!(first(), "b");
    chooser.advance(25_000);
    chooser.pass("b", 42.0, None);
    chooser.advance(5001);
    // `a` 的采样已经过期，借下一条连接复验；预览看到同样的结论，但不占用这次复验。
    assert_eq!(chooser.preview()[0], "a");
    assert_eq!(first(), "a");
    assert_eq!(first(), "b");
    chooser.pass("a", 12.0, None);
    chooser.pass("a", 14.0, None);
    chooser.pass("a", 13.0, None);
    assert_eq!(first(), "a");
    chooser.fail("a", None);
    assert_eq!(chooser.next(), ["b"]);
}

#[test]
fn exhausted_groups_offer_nothing_and_rotate_independently() {
    let ids = ["pair", "other", "speed", "ordered"];
    let groups = ids.iter().zip(["balance", "balance", "auto", "fallback"]);
    let groups: Vec<_> = groups.map(|(id, mode)| group(id, mode, json!(["a", "b"]))).collect();
    let chooser = Chooser::new(config(json!(groups)));
    chooser.advance(10);
    assert_eq!(chooser.next()[0], "a");
    assert_eq!(chooser.candidates("group:other")[0], "a");
    chooser.fail("a", None);
    assert_eq!(chooser.candidates("a"), ["a"], "指定的入口不被改写");
    for id in ids {
        assert_eq!(chooser.candidates(&format!("group:{id}")), ["b"], "{id}");
    }
    chooser.fail("b", None);
    for id in ids {
        assert!(chooser.candidates(&format!("group:{id}")).is_empty(), "{id}");
    }
    assert_eq!(chooser.candidates("c"), ["c"]);
}

/// 启用了主动探测的一次接管，探测结果由用例写出。
struct Measured {
    chooser: Chooser,
    config: Value,
    folder: Folder,
}

impl Measured {
    fn new(groups: Value, options: Value) -> Self {
        let folder = Folder::new();
        let mut config = config(groups);
        config["healthPath"] = folder.file("health.json").to_str().unwrap().into();
        config["health"] = json!({ "intervalSeconds": 30, "timeoutSeconds": 5, "toleranceMs": 20, "holdSeconds": 10 });
        config["health"].as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        Self { chooser: Chooser::new(config.clone()), config, folder }
    }

    /// 用同样的时钟和探测文件开始另一次接管。
    fn restart(&self, options: Value) -> Chooser {
        let mut config = self.config.clone();
        config["health"].as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        Chooser::try_new(&config, &self.chooser.time).unwrap()
    }

    /// 发布第 `sequence` 轮结果：入口、延迟（失败时为空）和连续多轮判定的可用性。
    fn publish(&self, sequence: i64, samples: &[(&str, Option<i64>, bool)]) {
        let checked_at = 1_800_000_000_000 + self.chooser.time.get();
        let samples = samples.iter().map(|(id, latency, available)| {
            json!({ "id": id, "seq": sequence, "checkedAtMs": checked_at, "ok": latency.is_some(),
                "latencyMs": latency, "available": available })
        });
        self.folder.publish("health.json", Value::from_iter(samples).to_string());
    }

    fn write(&self, samples: Value) {
        self.folder.publish("health.json", samples.to_string());
    }
}

#[test]
fn measured_groups_follow_probes_not_business_within_tolerance_and_hold() {
    let x = Measured::new(json!([pair("auto")]), json!({}));
    let first = || x.chooser.next().remove(0);
    assert!(x.chooser.next().is_empty(), "启用探测但还没有结果");
    x.publish(1, &[("a", Some(130), true), ("b", Some(60), true)]);
    assert_eq!(x.chooser.next(), ["b", "a"]);
    x.chooser.pass("a", 1.0, 1);
    x.chooser.pass("b", 999.0, 2);
    x.chooser.advance(4000);
    x.publish(2, &[("a", Some(10), true), ("b", Some(90), true)]);
    assert_eq!(first(), "b", "保持期未满");
    x.chooser.advance(6000);
    x.publish(3, &[("a", Some(70), true), ("b", Some(90), true)]);
    assert_eq!(first(), "b", "差距在容差之内");
    x.publish(4, &[("a", Some(69), true), ("b", Some(90), true)]);
    assert_eq!(first(), "a");
    x.chooser.advance(1000);
    x.publish(5, &[("a", None, true), ("b", Some(90), true)]);
    for _ in 0..10 {
        assert_eq!(first(), "a", "尚未达到连续失败阈值");
    }
    x.publish(6, &[("a", None, false), ("b", Some(90), true)]);
    assert_eq!(x.chooser.next(), ["b"], "不可用时不等待保持期结束");
    x.publish(7, &[("a", Some(30), false), ("b", Some(90), true)]);
    assert_eq!(x.chooser.next(), ["b"], "恢复中，还未达到连续成功阈值");
    x.publish(8, &[("a", Some(30), true), ("b", Some(90), true)]);
    assert_eq!(x.chooser.next(), ["b", "a"]);
    x.chooser.advance(10_000);
    assert_eq!(x.chooser.next(), ["a", "b"]);
}

#[test]
fn a_recovered_primary_returns_only_where_configured() {
    let groups = json!([
        pair("fallback"),
        group("session", "stable", json!(["a", "b"])),
        group("rotate", "balance", json!(["a", "b"]))
    ]);
    let x = Measured::new(groups, json!({ "preferPrimary": true }));
    let keep = x.restart(json!({ "preferPrimary": false }));
    let targets = [GROUP, "group:session", "group:rotate"];
    let first = |target| x.chooser.candidates(target).remove(0);
    x.publish(1, &[("a", Some(20), true), ("b", Some(200), true)]);
    assert_eq!(keep.next()[0], "a");
    for target in targets {
        assert_eq!(first(target), "a", "{target}");
    }
    x.publish(2, &[("a", Some(2000), true), ("b", Some(5), true)]);
    assert_eq!(first("group:session"), "a");
    x.publish(3, &[("a", None, false), ("b", Some(5), true)]);
    assert_eq!(keep.next(), ["b"]);
    for target in targets {
        assert_eq!(x.chooser.candidates(target), ["b"], "{target}");
    }
    x.publish(4, &[("a", Some(15), true), ("b", Some(2000), true)]);
    assert_eq!(keep.next()[0], "b");
    assert_eq!(first(GROUP), "a");
    assert_eq!(first("group:session"), "b");
    assert_eq!(first("group:rotate"), "a");
    x.publish(5, &[("a", None, false), ("b", None, false)]);
    for target in targets {
        assert!(x.chooser.candidates(target).is_empty(), "{target}");
    }
    assert_eq!(x.chooser.candidates("a"), ["a"]);
    assert!(x.chooser.candidates("reject").is_empty());
}

#[test]
fn stale_missing_or_older_probes_never_restore_trust_in_a_port() {
    let x = Measured::new(json!([pair("fallback")]), json!({}));
    x.publish(4, &[("a", Some(50), true), ("b", Some(70), false)]);
    assert_eq!(x.chooser.next(), ["a"]);
    x.publish(3, &[("a", Some(20), true), ("b", Some(10), true)]);
    assert!(x.chooser.next().is_empty());
    x.publish(5, &[("b", Some(10), true)]);
    assert_eq!(x.chooser.next(), ["b"]);
    // 相邻两轮中较慢成员都用满 5 秒，不能误删先完成的结果。
    x.chooser.advance(40_000);
    assert_eq!(x.chooser.next(), ["b"]);
    x.chooser.advance(3001);
    assert!(x.chooser.next().is_empty());
    x.publish(5, &[("b", Some(10), true)]);
    assert!(x.chooser.next().is_empty(), "不能重复使用同序号快照延长有效期");
    x.publish(6, &[("a", Some(20), true)]);
    assert_eq!(x.chooser.next(), ["a"]);
    x.folder.publish("health.json", "invalid");
    assert!(x.chooser.next().is_empty());
}

#[test]
fn malformed_samples_are_skipped_without_hiding_the_others() {
    let x = Measured::new(json!([pair("fallback")]), json!({}));
    let now = 1_800_000_000_000_i64;
    let valid = json!({ "id": "a", "seq": 1, "checkedAtMs": now, "available": true, "ok": true, "latencyMs": 5 });
    let other = json!({ "id": "b", "seq": 1, "checkedAtMs": now, "available": true, "ok": false });
    for (field, value) in [
        ("id", json!("unknown")),
        ("seq", json!(0)),
        ("seq", json!(1.5)),
        ("seq", json!("1")),
        ("seq", json!(9_007_199_254_740_992_i64)),
        ("checkedAtMs", json!(now + 1)),
        ("checkedAtMs", json!(now - 43_001)),
        ("checkedAtMs", json!(null)),
        ("available", json!(1)),
        ("ok", json!("true")),
        ("latencyMs", json!(-1)),
        ("latencyMs", json!(null)),
    ] {
        let mut sample = valid.clone();
        sample[field] = value.clone();
        x.write(json!([null, 5, sample, other]));
        assert_eq!(x.restart(json!({})).next(), ["b"], "{field}: {value}");
    }
    x.write(json!([valid, other]));
    assert_eq!(x.restart(json!({})).next(), ["a", "b"]);
    // 不是样本列表时与没有结果相同。
    x.write(json!({ "a": valid }));
    assert!(x.restart(json!({})).next().is_empty());
}

#[test]
fn probes_neither_replace_admission_nor_undo_a_newer_refusal() {
    let x = Measured::new(json!([pair("fallback")]), json!({}));
    let choose = |active: &[&str]| x.chooser.choose(GROUP, None, false, active);
    x.publish(1, &[("a", Some(50), true), ("b", Some(60), true)]);
    assert_eq!(choose(&["b"]), ["b"]);
    assert_eq!(choose(&["a", "b"]), ["a", "b"]);
    x.chooser.advance(10);
    x.chooser.fail("a", 1);
    assert_eq!(choose(&["a", "b"]), ["b"]);
    x.chooser.advance(10);
    x.publish(2, &[("a", Some(50), true), ("b", Some(60), true)]);
    assert_eq!(choose(&["a", "b"]), ["a", "b"]);
}

/// 实际交接的可能是备用入口。冷却结束、首选恢复之后，稳定组仍留在那里；新的接管从头开始。
#[tokio::test(flavor = "local")]
async fn a_stable_group_remembers_the_backup_that_carried_traffic() {
    let x = Measured::new(json!([pair("stable")]), json!({}));
    let mut config = x.config.clone();
    config["defaultEntry"] = GROUP.into();
    config["networks"] = json!(["203.0.113.8/32"]);
    let start = || Lab::with(config.clone(), |host| host.clock = clock(&x.chooser.time));
    let report = |port, success: bool| {
        let unavailable = !success;
        decider::Report { id: 1, port, success, latency_ms: 120, unavailable }
    };
    x.publish(1, &[("a", Some(5), true), ("b", Some(120), true)]);
    let current = start();
    assert_eq!(port(&current.open(1, "203.0.113.8").await), Some(32001));
    current.decider.report(&report(32001, false));
    current.decider.report(&report(32002, true));
    x.chooser.advance(10_000);
    x.publish(2, &[("a", Some(1), true), ("b", Some(2000), true)]);
    assert_eq!(port(&current.open(2, "203.0.113.8").await), Some(32002));
    assert_eq!(port(&start().open(1, "203.0.113.8").await), Some(32001));
}

/// 没有尝试过的备用入口、已经完成的请求和上一次接管的回执都不能当作延迟采样。
#[tokio::test(flavor = "local")]
async fn only_the_receipt_of_the_current_attempt_is_a_sample() {
    let config = |a: u16, b: u16| {
        let mut config = config(json!([pair("auto")]));
        config["entries"] = json!([{ "id": "a", "port": a }, { "id": "b", "port": b }]);
        config["defaultEntry"] = GROUP.into();
        config["networks"] = json!(["203.0.113.8/32"]);
        config
    };
    let start = |config| Lab::with(config, |host| host.clock = clock(&Rc::default()));
    let result = |lab: &Lab, id, port, latency_ms| {
        lab.decider.report(&decider::Report { id, port, success: true, latency_ms, unavailable: false });
    };
    let offered =
        |port, alternative| Action::Proxy { port, target: "203.0.113.8".to_owned(), alternatives: vec![alternative] };
    let (a, b) = (32001, 32002);
    assert_eq!(Lab::try_new(config(a, a), |_| {}).err(), Some(Refusal("invalid")));
    let old = start(config(a, b));
    assert_eq!(old.open(1, "203.0.113.8").await, offered(a, b));
    result(&old, 1, b, 1000);
    result(&old, 1, a, 120);
    result(&old, 1, a, 1);
    assert_eq!(old.open(2, "203.0.113.8").await, offered(b, a));
    result(&old, 2, b, 72);
    assert_eq!(port(&old.open(3, "203.0.113.8").await), Some(b));

    // 入口以标识为准，端口可以在下一次接管时换给另一个入口。
    let current = start(config(b, a));
    result(&current, 3, b, 2000);
    assert_eq!(port(&current.open(1, "203.0.113.8").await), Some(b));
}
