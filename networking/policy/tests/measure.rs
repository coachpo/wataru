//! 智能模式的加载时间、常驻内存与判定耗时。只在需要数字时手动运行：
//! `cargo test --release -p twinferry-policy --test measure -- --ignored --nocapture`

use std::{fs, time::Instant};
use twinferry_policy::{Action, Database, Policy, PolicyProfile, Request};

/// 每个目标迫使一个分组首次解压，次序与决策表一致。
const TARGETS: [(&str, Action); 7] = [
    ("www.baidu.com", Action::Direct),
    ("www.google.com", Action::Proxy),
    ("114.114.114.114", Action::Direct),
    ("8.8.8.8", Action::Proxy),
    ("2400:3200::1", Action::Direct),
    ("2001:4860:4860::8888", Action::Proxy),
    ("only-at-exit.test", Action::Auto),
];

fn memory() -> String {
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    let lines = status.lines().filter(|line| line.starts_with("VmRSS") || line.starts_with("VmHWM"));
    lines.map(|line| line.split_whitespace().collect::<Vec<_>>().join(" ")).collect::<Vec<_>>().join("，")
}

#[test]
#[ignore = "只产出测量数字"]
fn loading_and_deciding() {
    println!("开始：{}", memory());
    let start = Instant::now();
    let policy = Policy::new(&PolicyProfile::default(), &Database::bundled()).unwrap();
    println!("编译策略 {:?}：{}", start.elapsed(), memory());
    let decide = |host| policy.decide(&Request { host: Some(host), ..Request::default() }).unwrap().action;
    for (host, action) in TARGETS {
        let first = Instant::now();
        assert_eq!(decide(host), action, "{host}");
        println!("首次判定 {host} {:?}：{}", first.elapsed(), memory());
    }
    println!("全部分组可用共 {:?}", start.elapsed());
    let start = Instant::now();
    let rounds = 100_000usize.div_ceil(TARGETS.len());
    for _ in 0..rounds {
        for (host, action) in TARGETS {
            assert_eq!(decide(host), action);
        }
    }
    let elapsed = start.elapsed();
    let calls = rounds * TARGETS.len();
    println!("{calls} 次判定 {elapsed:?}，平均 {:?}：{}", elapsed / calls as u32, memory());
}
