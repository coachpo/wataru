//! 两个地址族的 UDP 会话长时间保持，同时反复探测能力。每个数据报恰好到达一次。

use crate::weak::{released, site};
use serde_json::json;
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    time::Duration,
};
use tokio::time::{Instant, sleep_until};
use twinferry_lab::{
    HOST,
    datagram::{Session, exit, probe},
    role::Core,
    stats::{Resources, latency},
    target::Udp,
    until,
};

const MINUTE: Duration = Duration::from_secs(60);

pub async fn run(seconds: u64) {
    let role = Core::from_env().exit(HOST, 0, &["--udp", "1"].map(str::to_owned)).await;
    let exit = exit(HOST, role.port);
    let targets = [Udp::echo(IpAddr::V4(Ipv4Addr::LOCALHOST)).await, Udp::echo(IpAddr::V6(Ipv6Addr::LOCALHOST)).await];
    let baseline = role.resources();
    let mut sessions = Vec::new();
    for target in &targets {
        sessions.push(Session::udp(&exit, site(target)).await.expect("建立会话"));
    }
    let start = Instant::now();
    let own = || Resources::of(std::process::id());
    let active = (own().descriptors, role.resources().descriptors);
    let (mut rounds, mut probes, mut next) = (0u32, 0u32, start + MINUTE);
    let mut times = Vec::new();
    let sample = |phase: &str, rounds: u32, probes: u32, times: &mut Vec<Duration>| {
        let echo = (!times.is_empty()).then(|| latency(times));
        times.clear();
        println!(
            "{}",
            json!({"phase": phase, "seconds": start.elapsed().as_secs(), "rounds": rounds, "probes": probes,
                   "echoUs": echo, "client": own().json(), "exit": role.resources().json()})
        );
    };
    while start.elapsed() < Duration::from_secs(seconds) {
        let tick = Instant::now();
        for (index, session) in sessions.iter().enumerate() {
            let number = rounds * 2 + index as u32;
            let sent = Instant::now();
            let frame = session.send(number, 1200).await;
            session.receive(&frame).await;
            times.push(sent.elapsed());
            assert_eq!(targets[index].take().into_iter().collect::<Vec<_>>(), [(number, 1)]);
        }
        if rounds.is_multiple_of(10) {
            assert!(probe(&exit).await.expect("能力探测").udp);
            probes += 1;
        }
        rounds += 1;
        if Instant::now() >= next {
            until("临时探测释放", Duration::from_secs(5), || role.resources().descriptors == active.1).await;
            assert_eq!(own().descriptors, active.0);
            sample("active", rounds, probes, &mut times);
            next += MINUTE;
        }
        sleep_until(tick + Duration::from_millis(500)).await;
    }
    for session in sessions {
        session.finish().await;
    }
    released(&role, &baseline).await;
    sample("final", rounds, probes, &mut times);
    assert_eq!(own().descriptors, active.0 - 2);
}
