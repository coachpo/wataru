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
    tcp_sockets(pid, |row| row[3] != "0A")
}

/// 从 Linux 的 TCP 表和进程描述符交叉确认由该进程连到目标端口的已建连接数。
pub fn established_to(pid: u32, port: u16) -> usize {
    let suffix = format!(":{port:04X}");
    tcp_sockets(pid, |row| row[3] == "01" && row[2].ends_with(&suffix))
}

fn socket_inodes(pid: u32) -> std::collections::HashSet<String> {
    let links = fs::read_dir(format!("/proc/{pid}/fd")).expect("进程仍在运行");
    links
        .filter_map(|entry| fs::read_link(entry.ok()?.path()).ok())
        .filter_map(|link| Some(link.to_str()?.strip_prefix("socket:[")?.strip_suffix(']')?.to_owned()))
        .collect()
}

/// 只剩监听与运行时的 Unix 套接字。连接可能已经离开 TCP 表，进程却还没关闭最后一个描述符。
pub fn sockets_drained(pid: u32) -> bool {
    let mut sockets = socket_inodes(pid);
    for (table, column) in [("unix", 6), ("tcp", 9), ("tcp6", 9)] {
        let rows = fs::read_to_string(format!("/proc/{pid}/net/{table}")).expect("进程仍在运行");
        for line in rows.lines().skip(1) {
            let fields: Vec<_> = line.split_whitespace().collect();
            if table == "unix" || fields[3] == "0A" {
                sockets.remove(fields[column]);
            }
        }
    }
    sockets.is_empty()
}

fn tcp_sockets(pid: u32, include: impl Fn(&[&str]) -> bool) -> usize {
    let owned = socket_inodes(pid);
    let live = |table: &str| {
        let table = fs::read_to_string(format!("/proc/{pid}/net/{table}")).expect("进程仍在运行");
        let rows = table.lines().skip(1).map(|line| line.split_whitespace().collect::<Vec<_>>());
        rows.filter(|row| owned.contains(row[9]) && include(row)).count()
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

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::{
        io::Read,
        net::{Shutdown, TcpListener, TcpStream},
    };

    #[test]
    fn receiving_both_fins_does_not_release_the_descriptor() {
        let pid = std::process::id();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let mut peer = listener.accept().unwrap().0;
        client.shutdown(Shutdown::Write).unwrap();
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        peer.shutdown(Shutdown::Write).unwrap();
        assert_eq!(client.read(&mut [0]).unwrap(), 0);
        drop(peer);
        assert!(!sockets_drained(pid));
        drop(client);
        assert!(sockets_drained(pid));
    }
}
