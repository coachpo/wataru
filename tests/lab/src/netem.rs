//! 内核网络损伤。只在本次实验专用、没有外网的容器里使用。

use serde_json::Value;
use std::{collections::HashMap, fs, path::Path, process::Command};

/// 经过损伤的地址。只有往返它的 TCP 段受影响。
pub const TRANSIT: &str = "127.0.0.2";
/// 业务目标的地址，可以另行丢弃它的数据报。
pub const TARGET: &str = "127.0.0.3";

pub fn require_isolation() {
    let interfaces = fs::read_dir("/sys/class/net").map(|entries| entries.flatten().map(|entry| entry.file_name()));
    let only_loopback = interfaces.is_ok_and(|names| names.eq(["lo"]));
    assert!(only_loopback && Path::new("/.dockerenv").exists(), "需要独立的 Docker --network none 容器");
}

pub fn tc(args: &str) -> String {
    let output = Command::new("tc").args(args.split(' ')).output().expect("需要 iproute2");
    assert!(output.status.success(), "tc {args}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).expect("tc 输出是文本")
}

/// 队列的计数。
#[derive(Clone, Copy, Debug)]
pub struct Queue {
    pub packets: u64,
    pub drops: u64,
}

/// 回环上的损伤队列，丢弃时拆除。
pub struct Netem;

/// 两条独立队列：`Transit` 只承载外层 TCP，`Side` 由实验自行指定。
#[derive(Clone, Copy)]
pub enum Band {
    Side = 2,
    Transit = 3,
}

impl Netem {
    /// `returning` 是外层回程所用的队列，与去程分开时可以单独扣住 ACK。
    pub fn install(returning: Band) -> Self {
        require_isolation();
        assert!(tc("qdisc show dev lo").starts_with("qdisc noqueue 0: root"), "回环上已有其他队列");
        tc("qdisc add dev lo root handle 1: prio bands 3 priomap 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0");
        let installed = Self;
        for band in [Band::Transit, Band::Side].map(|band| band as u8) {
            tc(&format!("qdisc add dev lo parent 1:{band} handle {band}0: netem"));
        }
        tc(&format!("filter add dev lo parent 1: protocol ip prio 1 u32 match ip dst {TRANSIT}/32 flowid 1:3"));
        let back = returning as u8;
        tc(&format!("filter add dev lo parent 1: protocol ip prio 2 u32 match ip src {TRANSIT}/32 flowid 1:{back}"));
        installed
    }

    /// 例如 `delay 120ms 25ms loss 2% rate 8mbit`。
    pub fn change(&self, band: Band, shape: &str) {
        let band = band as u8;
        tc(&format!("qdisc change dev lo parent 1:{band} handle {band}0: netem {shape}"));
    }

    pub fn queue(&self, band: Band) -> Queue {
        let rows: Value = serde_json::from_str(&tc("-j -s qdisc show dev lo")).expect("tc 输出 JSON");
        let handle = format!("{}0:", band as u8);
        let row = rows.as_array().and_then(|rows| rows.iter().find(|row| row["handle"] == handle.as_str()));
        let row = row.expect("队列已安装");
        let count = |name: &str| row[name].as_u64().expect("队列计数");
        Queue { packets: count("packets"), drops: count("drops") }
    }
}

impl Drop for Netem {
    fn drop(&mut self) {
        tc("qdisc del dev lo root handle 1:");
    }
}

/// 内核协议计数，例如 `counter("snmp", "Tcp", "RetransSegs")`。
pub fn counter(file: &str, group: &str, name: &str) -> u64 {
    let text = fs::read_to_string(format!("/proc/net/{file}")).expect("内核计数");
    let mut rows = text.lines().filter_map(|line| line.strip_prefix(group)?.strip_prefix(": "));
    let (names, values) = rows.next().zip(rows.next()).expect("计数分组");
    let row: HashMap<_, _> = names.split(' ').zip(values.split(' ')).collect();
    row[name].parse().expect("计数是整数")
}
