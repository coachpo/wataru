//! 同一组长连接与上传经过延迟、丢包、限速和短暂中断。损伤只作用于中间一段 TCP。

use serde_json::json;
use std::time::Duration;
use tokio::{io::AsyncWriteExt, time::timeout};
use twinferry_lab::{
    HOST,
    app::{App, Proxy, Site, post},
    netem::{Band, Netem, TRANSIT, counter},
    pattern,
    role::Core,
    route::{Hop, Model, address},
    target::Tcp,
};

const OUTAGE: Duration = Duration::from_millis(1200);

pub async fn run(model: Model) {
    let netem = Netem::install(Band::Transit);
    let (echo, origin) = (Tcp::echo().await, Tcp::http_echo().await);
    let (mut exit, hops) = match model {
        Model::Double => {
            let exit = Core::from_env().exit(HOST, 0, &[]).await;
            let remote = Hop::between(address(TRANSIT, 0), address(HOST, exit.port)).await;
            let local = Hop::between(address(HOST, 0), address(TRANSIT, remote.port)).await;
            (exit, vec![local, remote])
        }
        Model::Mapped => {
            let exit = Core::from_env().exit(TRANSIT, 0, &[]).await;
            let local = Hop::between(address(HOST, 0), address(TRANSIT, exit.port)).await;
            (exit, vec![local])
        }
    };
    let mut client = Core::from_env().entry(hops[0].port, 0, &[]).await;
    let shape = |rate: u8| netem.change(Band::Transit, &format!("delay 120ms 25ms loss 2% rate {rate}mbit"));
    let measure = |phase: &str| {
        let queue = netem.queue(Band::Transit);
        let retransmits = counter("snmp", "Tcp", "RetransSegs");
        println!(
            "{}",
            json!({"phase": phase, "packets": queue.packets, "drops": queue.drops, "retransmits": retransmits})
        );
        (queue.drops, retransmits)
    };

    let initial = measure("start");
    shape(8);
    let mut apps = Vec::new();
    for proxy in [Proxy::Socks5, Proxy::Connect] {
        apps.push(App::open(client.port, proxy, echo.site()).await.expect("建立隧道"));
    }
    for (rate, seed) in [(8, 1), (2, 10)] {
        shape(rate);
        transfer(&mut apps, client.port, origin.site(), seed).await;
        measure(&format!("{rate} Mbit/s"));
    }

    // 中断期间不得提前交付任何字节，也不得断开；恢复后原连接继续。
    netem.change(Band::Transit, "loss 100%");
    let (before, _) = measure("outage");
    let held = pattern(4096, 20);
    for app in &mut apps {
        app.stream.write_all(&held).await.expect("写入本地入口");
    }
    for app in &mut apps {
        assert!(timeout(OUTAGE, app.stream.peek(&mut [0])).await.is_err(), "中断期间收到数据或连接已断");
    }
    assert!(measure("outage over").0 > before, "没有数据包被丢弃");
    shape(8);
    for app in &mut apps {
        let mut back = vec![0; held.len()];
        tokio::io::AsyncReadExt::read_exact(&mut app.stream, &mut back).await.expect("恢复后继续");
        assert!(back == held);
    }
    transfer(&mut apps, client.port, origin.site(), 20).await;
    for (seed, mut app) in apps.into_iter().enumerate() {
        app.exchange(&pattern(8192, 30 + seed as u64)).await.expect("往返");
        app.finish().await;
    }
    let last = pattern(64 * 1024, 40);
    assert!(post(client.port, origin.site(), &last).await.expect("上传") == (200, last));
    assert_eq!(origin.accepted(), 4, "目标收到的请求次数应与应用发出的一致");
    assert!(measure("end").1 > initial.1, "损伤没有造成重传");
    assert!(client.stop().await.success() && exit.stop().await.success());
    println!("模型 {} 通过", model.name());
}

/// 两条长连接与一次上传同时进行。
async fn transfer(apps: &mut [App], entry: u16, origin: Site<'_>, seed: u64) {
    let [first, second] = apps else { unreachable!("固定两条连接") };
    let upload = pattern(64 * 1024, seed + 2);
    let (left, right) = (pattern(256 * 1024, seed), pattern(256 * 1024, seed + 1));
    let (a, b, reply) = tokio::join!(first.exchange(&left), second.exchange(&right), post(entry, origin, &upload));
    a.and(b).expect("往返");
    assert!(reply.expect("上传") == (200, upload), "HTTP 正文错误");
}
