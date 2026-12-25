//! 规则库装载、逐目标判定与地址路由投影的开销。只做计算，不拨号。

use serde_json::{Value, json};
use std::time::Instant;
use twinferry_lab::stats::{Resources, latency};
use twinferry_policy::{Database, Policy, Request};

const CASES: [(&str, &str); 7] = [
    ("www.baidu.com", "direct"),
    ("www.google.com", "proxy"),
    ("114.114.114.114", "direct"),
    ("8.8.8.8", "proxy"),
    ("2400:3200::1", "direct"),
    ("2001:4860:4860::8888", "proxy"),
    ("unlisted.test", "auto"),
];

fn action(policy: &Policy, host: &str) -> Value {
    let decision = policy.decide(&Request { host: Some(host), ..Request::default() });
    json!(decision.expect("目标有效").action)
}

pub fn run() {
    let own = || Resources::of(std::process::id());
    let before = own();
    let start = Instant::now();
    let database = Database::bundled();
    let policy = Policy::new(&json!({"mode": "smart"}).into(), &database).expect("默认配置");
    println!(
        "{}",
        json!({"version": policy.version(), "loadUs": start.elapsed().as_micros() as u64,
               "before": before.json(), "loaded": own().json()})
    );
    for (host, expected) in CASES {
        let start = Instant::now();
        assert_eq!(action(&policy, host), expected, "{host}");
        println!("{}", json!({"host": host, "action": expected, "firstUs": start.elapsed().as_micros() as u64}));
    }
    let earlier = own();
    let start = Instant::now();
    let mut times = Vec::new();
    for _ in 0..10_000 {
        for (host, expected) in CASES {
            let start = Instant::now();
            assert_eq!(action(&policy, host), expected, "{host}");
            times.push(start.elapsed());
        }
    }
    let mean = start.elapsed().as_nanos() as f64 / times.len() as f64 / 1000.0;
    println!(
        "{}",
        json!({"calls": times.len(), "meanUs": mean, "p50p95Us": latency(&mut times), "used": own().since(&earlier).json()})
    );

    let resolvers = ["1.1.1.1".to_owned(), "2606:4700:4700::1111".to_owned()];
    let foreign = |action: &str| json!({"id": "foreign", "type": "geoip", "value": "foreign", "action": action});
    // 大范围直连规则不得覆盖明确选择的隧道解析器。
    let mut direct: Vec<Value> =
        resolvers.iter().map(|value| json!({"id": value, "type": "ip", "value": value, "action": "proxy"})).collect();
    direct.push(foreign("direct"));
    for profile in [
        json!({"mode": "smart"}),
        json!({"mode": "smart", "rules": direct}),
        json!({"mode": "custom", "defaultAction": "direct", "rules": [foreign("proxy")]}),
    ] {
        let start = Instant::now();
        let policy = Policy::new(&profile.clone().into(), &database).expect("规则有效");
        let plan = policy.routes(&["127.0.0.1".to_owned()], &resolvers).expect("可以投影");
        println!(
            "{}",
            json!({"mode": profile["mode"], "planUs": start.elapsed().as_micros() as u64,
                   "included": plan.included.len(), "excluded": plan.excluded.len()})
        );
    }
}
