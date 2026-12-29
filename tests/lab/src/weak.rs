//! 弱网下的数据报：并发与限制、短暂和持续断网、队头阻塞，以及两种隧道上的 QUIC。

use crate::quic::{INTERFACE, exercise};
use serde_json::{Value, json};
use std::{
    net::{IpAddr, Ipv6Addr},
    path::Path,
    time::{Duration, Instant},
};
use tokio::time::sleep;
use wataru_base::Target;
use wataru_lab::{
    datagram::{Session, exit, probe},
    netem::{Band, Netem, TARGET, TRANSIT, counter, tc},
    role::{Core, Role},
    stats::{Resources, latency},
    target::Udp,
    until,
};
use wataru_tunnel::open::Exit;

const PACKET: u16 = 1200;
/// 等待对端发现断线并释放资源。
const RELEASE: Duration = Duration::from_secs(15);

/// 监听在受损地址上的出口。
pub async fn laboratory(helper: Option<&str>) -> (Role, Exit) {
    let mut options = vec!["--udp", "1"];
    if let Some(helper) = helper {
        options.extend(["--tun-helper", helper, "--mtu", "1280"]);
    }
    let role =
        Core::from_env().exit(TRANSIT, 0, &options.iter().map(|&option| option.to_owned()).collect::<Vec<_>>()).await;
    let exit = exit(TRANSIT, role.port);
    (role, exit)
}

pub fn site(udp: &Udp) -> Target {
    Target::new(udp.address.ip().to_string(), udp.address.port())
}

/// 出口关闭管道后，独立的 TUN 组件还要退出，系统才会移除接口。
pub async fn released(role: &Role, baseline: &Resources) {
    let is_idle = || role.resources().descriptors == baseline.descriptors && !Path::new(INTERFACE).exists();
    until("出口释放会话", RELEASE, is_idle).await;
}

pub async fn run(helper: &str) {
    crate::experiment("weak UDP", 120, concurrent_sessions()).await;
    crate::experiment("weak 队头阻塞", 15, head_of_line()).await;
    crate::experiment("weak QUIC", 420, quic(helper)).await;
}

async fn concurrent_sessions() {
    let (role, exit) = laboratory(None).await;
    let targets = [Udp::echo(TARGET.parse().expect("地址")).await, Udp::echo(IpAddr::V6(Ipv6Addr::LOCALHOST)).await];
    let [ipv4, ipv6] = &targets;
    let empty = role.resources();
    let mut sessions = Vec::new();
    for index in 0..4 {
        sessions.push(Session::udp(&exit, site(&targets[index % 2])).await.expect("建立会话"));
    }
    let mut times = Vec::new();
    for number in 0..100 {
        let start = Instant::now();
        let frame = sessions[0].send(number, 64).await;
        sessions[0].receive(&frame).await;
        times.push(start.elapsed());
    }
    let (own, before, start) = (Resources::of(std::process::id()), role.resources(), Instant::now());
    let (rounds, batch) = (256u32, 8u32);
    let mut tasks = Vec::new();
    for (id, session) in sessions.drain(..).enumerate() {
        tasks.push(tokio::spawn(async move {
            for round in 0..rounds {
                let first = 100 + ((id as u32) * rounds + round) * batch;
                let mut frames = Vec::new();
                for number in first..first + batch {
                    frames.push(session.send(number, PACKET).await);
                }
                for frame in frames {
                    session.receive(&frame).await;
                }
            }
            session
        }));
    }
    for task in tasks {
        sessions.push(task.await.expect("并发会话"));
    }
    let elapsed = start.elapsed();
    let bytes = u64::from(PACKET) * 4 * u64::from(rounds * batch);
    println!(
        "{}",
        json!({"echoUs": latency(&mut times), "bytes": bytes, "elapsedMs": elapsed.as_millis() as u64,
               "mbit": (bytes as f64 * 8.0 / elapsed.as_secs_f64() / 1e6).round(),
               "client": Resources::of(std::process::id()).since(&own).json(),
               "exit": role.resources().since(&before).json()})
    );

    // 队列本身也会改变调度顺序，无损基线不经过它。
    let netem = Netem::install(Band::Transit);
    netem.change(Band::Side, "loss 100%");
    let udp_filter = format!(
        "filter add dev lo parent 1: protocol ip prio 3 u32 match ip dst {TARGET}/32 match ip protocol 17 0xff flowid 1:2"
    );
    tc(&udp_filter);
    let drops = netem.queue(Band::Side).drops;
    sessions[0].send(10_000, PACKET).await;
    let other = sessions[1].send(10_001, PACKET).await;
    sessions[1].receive(&other).await;
    until("目标数据报被丢弃", RELEASE, || netem.queue(Band::Side).drops > drops).await;
    tc("filter del dev lo parent 1: protocol ip prio 3");
    let next = sessions[0].send(10_002, PACKET).await;
    sessions[0].receive(&next).await;
    assert_eq!(ipv4.count(10_000), 0, "丢失的数据报被重放");

    netem.change(Band::Transit, "loss 100%");
    let drops = netem.queue(Band::Transit).drops;
    let queued = [sessions[0].send(10_003, PACKET).await, sessions[0].send(10_004, PACKET).await];
    sleep(Duration::from_millis(500)).await;
    assert!(netem.queue(Band::Transit).drops > drops);
    assert_eq!((ipv4.count(10_003), ipv4.count(10_004)), (0, 0));
    netem.change(Band::Transit, "delay 60ms 12ms loss 1% rate 8mbit");
    for frame in &queued {
        sessions[0].receive(frame).await;
    }
    assert_eq!((ipv4.count(10_003), ipv4.count(10_004)), (1, 1));
    netem.change(Band::Transit, "delay 100ms 15ms loss 1% rate 2mbit");
    for (number, session) in (10_010..).zip(&sessions) {
        let frame = session.send(number, PACKET).await;
        session.receive(&frame).await;
    }
    netem.change(Band::Transit, "delay 0ms loss 0%");
    drop(sessions);
    released(&role, &empty).await;

    for number in [20_000, 20_004, 20_008] {
        let brief = Exit { heartbeat: Duration::from_millis(1500), ..self::exit(TRANSIT, role.port) };
        let old = Session::udp(&brief, site(ipv4)).await.expect("建立会话");
        let frame = old.send(number, PACKET).await;
        old.receive(&frame).await;
        netem.change(Band::Transit, "loss 100%");
        old.send(number + 1, PACKET).await;
        assert!(old.tunnel.closed().await.is_err(), "持续断网必须结束旧会话并报告原因");
        let brief = Exit { connect: Duration::from_millis(600), ..self::exit(TRANSIT, role.port) };
        assert_eq!(probe(&brief).await.expect_err("断网时不能探测成功").code(), "ETIMEDOUT");
        netem.change(Band::Transit, "loss 0%");
        let fresh = Session::udp(&exit, site(ipv4)).await.expect("恢复后重新建立");
        let frame = fresh.send(number + 2, PACKET).await;
        fresh.receive(&frame).await;
        drop(fresh);
        released(&role, &empty).await;
        assert_eq!(ipv4.count(number + 2), 1);
    }
    for target in [ipv4, ipv6] {
        assert!(target.take().values().all(|count| *count == 1), "目标收到重复的数据报");
    }
    println!("UDP 双栈并发、目标限制、短暂中断和连续断线恢复通过");
}

/// 外层是一条 TCP：前一个数据报丢失时，后一个即使已经到达也必须等待。
async fn head_of_line() {
    let (_role, exit) = laboratory(None).await;
    let target = Udp::echo(TARGET.parse().expect("地址")).await;
    let session = Session::udp(&exit, site(&target)).await.expect("建立会话");
    let netem = Netem::install(Band::Side);
    // 扣住回程 ACK，以免快速重传在观察之前修复缺口。
    for band in [Band::Side, Band::Transit] {
        netem.change(band, "loss 100%");
    }
    let waiting = || counter("netstat", "TcpExt", "TCPOFOQueue");
    let before = waiting();
    let first = session.send(1, PACKET).await;
    until("首个数据报遇到丢包", RELEASE, || netem.queue(Band::Transit).drops > 0).await;
    netem.change(Band::Transit, "loss 0%");
    let start = Instant::now();
    let second = session.send(2, PACKET).await;
    until("后一个数据报进入乱序队列", RELEASE, || waiting() > before).await;
    assert_eq!((target.count(1), target.count(2)), (0, 0), "缺口修复前交付了后序数据");
    netem.change(Band::Side, "loss 0%");
    session.receive(&first).await;
    session.receive(&second).await;
    assert_eq!((target.count(1), target.count(2)), (1, 1));
    println!("{}", json!({"queued": waiting() - before, "recoveredMs": start.elapsed().as_millis() as u64}));
}

async fn quic(helper: &str) {
    let (role, exit) = laboratory(Some(helper)).await;
    let netem = Netem::install(Band::Transit);
    let dns: Value = serde_json::from_str(include_str!("dns.json")).expect("固定报文");
    for shaped in [false, true] {
        if shaped {
            netem.change(Band::Transit, "delay 60ms 12ms loss 1% rate 8mbit");
        }
        for kind in ["udp", "ip"] {
            for version in [4, 6] {
                let before = role.resources();
                let cases = if kind == "ip" { &dns } else { &Value::Array(Vec::new()) };
                let mut report = exercise(&exit, kind, version, cases).await;
                assert_eq!(kind == "ip", report["dnsWireBytes"].is_object());
                released(&role, &before).await;
                report["shaped"] = json!(shaped);
                report["exit"] = role.resources().since(&before).json();
                println!("{report}");
            }
        }
    }
}
