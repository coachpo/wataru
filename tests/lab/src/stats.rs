//! 进程资源与延迟分布。资源取自 Linux 的 /proc，其他系统上只提供连接数。

use serde_json::{Value, json};
use std::{fs, time::Duration};

#[derive(Clone, Copy, Debug)]
pub struct Resources {
    pub cpu: Duration,
    pub descriptors: usize,
    /// 已建立或正在关闭的 TCP 连接，不含监听。
    pub connections: usize,
    pub resident_kib: u64,
    pub peak_kib: u64,
}

impl Resources {
    pub fn of(pid: u32) -> Self {
        let read = |name: &str| fs::read_to_string(format!("/proc/{pid}/{name}")).expect("进程仍在运行");
        let stat = read("stat");
        // 程序名可能含空格，从右括号之后开始数。
        let fields: Vec<&str> = stat.rsplit_once(')').expect("stat 格式").1.split_whitespace().collect();
        let ticks: u64 = fields[11..13].iter().map(|field| field.parse::<u64>().expect("stat 格式")).sum();
        // SAFETY: 只查询常量，没有指针参数。
        let rate = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.cast_unsigned();
        let status = read("status");
        let memory = |name: &str| {
            let line = status.lines().find(|line| line.starts_with(name)).expect("status 格式");
            line.split_whitespace().nth(1).expect("status 格式").parse().expect("status 格式")
        };
        Self {
            cpu: Duration::from_millis(ticks * 1000 / rate),
            descriptors: fs::read_dir(format!("/proc/{pid}/fd")).expect("进程仍在运行").count(),
            connections: connections(pid),
            resident_kib: memory("VmRSS:"),
            peak_kib: memory("VmHWM:"),
        }
    }

    /// 从 `earlier` 到此刻，处理器时间取差值，其余是当前值。
    pub fn since(self, earlier: &Self) -> Self {
        Self { cpu: self.cpu - earlier.cpu, ..self }
    }

    pub fn json(&self) -> Value {
        json!({
            "cpuMs": self.cpu.as_millis() as u64, "fd": self.descriptors, "tcp": self.connections,
            "rssKiB": self.resident_kib, "peakKiB": self.peak_kib,
        })
    }
}

/// 进程已建立或正在关闭的 TCP 连接数，不含监听。
#[cfg(target_os = "linux")]
pub fn connections(pid: u32) -> usize {
    let links = fs::read_dir(format!("/proc/{pid}/fd")).expect("进程仍在运行");
    let sockets: Vec<_> = links.filter_map(|entry| fs::read_link(entry.ok()?.path()).ok()).collect();
    let owned: std::collections::HashSet<&str> =
        sockets.iter().filter_map(|link| link.to_str()?.strip_prefix("socket:[")?.strip_suffix(']')).collect();
    let live = |table: &str| {
        let table = fs::read_to_string(format!("/proc/{pid}/net/{table}")).expect("进程仍在运行");
        let rows = table.lines().skip(1).map(|line| line.split_whitespace().collect::<Vec<_>>());
        rows.filter(|row| row[3] != "0A" && owned.contains(row[9])).count()
    };
    live("tcp") + live("tcp6")
}

/// 进程已建立或正在关闭的 TCP 连接数，不含监听。
#[cfg(not(target_os = "linux"))]
pub fn connections(pid: u32) -> usize {
    let query = ["-nP", "-a", "-p", &pid.to_string(), "-iTCP", "-sTCP:^LISTEN", "-Ff"];
    let output = std::process::Command::new("/usr/sbin/lsof").args(query).output().expect("系统自带 lsof");
    output.stdout.split(|byte| *byte == b'\n').filter(|line| line.first() == Some(&b'f')).count()
}

/// 第 50 与第 95 百分位，单位微秒。
pub fn latency(times: &mut [Duration]) -> [u64; 2] {
    times.sort_unstable();
    [50, 95].map(|percent| times[(times.len() * percent).div_ceil(100) - 1].as_micros() as u64)
}
