//! 持续断网超过默认存活期限后，三种会话都要释放；恢复后只使用全新的会话。

use crate::{
    quic::{INTERFACE, exercise},
    weak::{laboratory, released, site},
};
use serde_json::json;
use std::{
    path::Path,
    time::{Duration, Instant},
};
use twinferry_base::{Abort, Target};
use twinferry_lab::{
    HOST,
    datagram::{self, Session, probe, tcp},
    netem::{Band, Netem, TARGET},
    target::{Tcp, Udp},
    until,
};
use twinferry_tunnel::{open::Exit, packet::Request, proto::Exact};

pub async fn run(helper: &str) {
    let (role, exit) = laboratory(Some(helper)).await;
    let (echo, udp) = (Tcp::echo().await, Udp::echo(TARGET.parse().expect("地址")).await);
    let baseline = role.resources();
    let netem = Netem::install(Band::Transit);
    let connection = async || {
        let tunnel = tcp(&exit, Target::new(HOST, echo.port)).await.expect("建立隧道");
        tunnel.write(&b"v6 TCP"[..]).await.expect("可写");
        assert_eq!(tunnel.read_exact(6).await.expect("可读"), "v6 TCP");
        tunnel
    };
    let stream = connection().await;
    let datagrams = Session::udp(&exit, site(&udp)).await.expect("建立会话");
    let frame = datagrams.send(1, 1200).await;
    datagrams.receive(&frame).await;
    let request = Request::Ip { mtu: 1280 };
    let (packets, _) = datagram::open(&exit, &request, &Abort::new()).await.expect("建立 IP 会话");

    netem.change(Band::Transit, "loss 100%");
    let start = Instant::now();
    let lost = async |tunnel: &twinferry_tunnel::Tunnel| {
        assert_eq!(tunnel.failed().await.code(), "ETIMEDOUT");
        start.elapsed().as_millis() as u64
    };
    let limit = Duration::from_secs(120);
    let closed =
        tokio::time::timeout(limit, async { tokio::join!(lost(&stream), lost(&datagrams.tunnel), lost(&packets)) });
    let (a, b, c) = closed.await.expect("断网后会话一直没有结束");
    until("出口释放目标连接", Duration::from_secs(15), || echo.open() == 0).await;
    released(&role, &baseline).await;
    assert!(!Path::new(INTERFACE).exists());
    let brief = Exit { connect: Duration::from_secs(2), ..datagram::exit(&exit.server.host, exit.server.port) };
    assert_eq!(probe(&brief).await.expect_err("断网时不能探测成功").code(), "ETIMEDOUT");
    assert!(netem.queue(Band::Transit).drops > 0);
    println!("{}", json!({"closedMs": [a, b, c], "before": baseline.json(), "after": role.resources().json()}));
    drop((stream, datagrams, packets));

    netem.change(Band::Transit, "loss 0%");
    let fresh = connection().await;
    fresh.finish();
    assert_eq!(fresh.read().await, Ok(None));
    assert_eq!(fresh.closed().await, Ok(()));
    let next = Session::udp(&exit, site(&udp)).await.expect("恢复后重新建立");
    let frame = next.send(2, 1200).await;
    next.receive(&frame).await;
    next.finish().await;
    assert_eq!((udp.count(1), udp.count(2)), (1, 1));
    println!("{}", exercise(&exit, "ip", 6, &json!([])).await);
    released(&role, &baseline).await;
    println!("持续断网后的释放与恢复通过");
}
