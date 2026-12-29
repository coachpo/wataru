//! 外层线路出现故障时，两个真实进程各自结束受影响的连接、归还名额，不重启就能继续使用。

mod support;

use std::time::{Duration, Instant};
use support::*;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    time::sleep,
};
use wataru_base::{Abort, Target, config::Token, dial::Dial, resolve::Resolver, sock};
use wataru_lab::{
    HOST, PATIENCE,
    app::{App, Proxy, Site, connect},
    fixture, pattern,
    route::{Direction, Hop, Limits, Model, Route},
    soon,
    target::Tcp,
    until,
};
use wataru_tls::{ClientTls, TlsDial, TlsStream, Trust};

const LIMITS: Limits = Limits {
    connect: Duration::from_secs(5),
    heartbeat: Duration::from_millis(1500),
    stall: Duration::from_secs(30),
    connections: 1,
};

/// 在 `limit` 之内建立连接并往返一次。名额可能稍后才归还，期间的拒绝要重试。
async fn usable(route: &Route, target: Site<'_>, limit: Duration) {
    let started = Instant::now();
    loop {
        match App::open(route.proxy(), Proxy::Socks5, target).await {
            Ok(mut app) => {
                app.exchange(b"round trip").await.unwrap();
                return app.finish().await;
            }
            Err(error) => assert!(started.elapsed() < limit, "没有恢复：{error}\n{}", route.client.log()),
        }
        sleep(Duration::from_millis(20)).await;
    }
}

/// 两端都只有一个名额，任何泄漏都会使下一次业务失败。
#[tokio::test]
async fn silent_links_are_noticed_and_release_both_ends() {
    for model in Model::ALL {
        let route = Route::start(core(), model, LIMITS, &[]).await;
        let echo = Tcp::echo().await;
        let target = (HOST, echo.port);
        let processes = (route.client.pid(), route.exit.pid());
        // 只连接、不发送任何内容的应用离开后，名额立即可用。
        drop(connect(route.proxy()).await.unwrap());
        usable(&route, target, PATIENCE).await;
        until("出口归还名额", PATIENCE, || route.exit.connections() == 0).await;
        for lost in [&[Direction::Out, Direction::In][..], &[Direction::Out], &[Direction::In]] {
            let mut app = soon(App::open(route.proxy(), Proxy::Socks5, target)).await.unwrap();
            app.exchange(b"before").await.unwrap();
            for hop in &route.hops {
                hop.swallow(lost);
            }
            // 数据和 FIN 都不再到达，只能由存活期限发现。应用必须看到复位，而不是正常结束。
            let ended = soon(app.stream.read_u8()).await.unwrap_err();
            assert_eq!(ended.kind(), std::io::ErrorKind::ConnectionReset, "{lost:?}");
            let released = || [&route.client, &route.exit].iter().all(|role| role.connections() == 0);
            until("两端释放连接", PATIENCE, || echo.open() == 0 && released()).await;
            for hop in &route.hops {
                hop.swallow(&[]);
                // 两段转发会互相等待对方的 FIN，由实验台自己清理。
                hop.sever();
            }
            usable(&route, target, PATIENCE).await;
        }
        assert_eq!((route.client.pid(), route.exit.pid()), processes);
        soon(route.stop()).await;
    }
}

/// 缓慢但一直有数据到达的线路不算失联，传输总时长可以超过存活期限。
#[tokio::test]
async fn a_slow_link_is_not_a_dead_one() {
    let route = Route::start(core(), Model::Mapped, LIMITS, &[]).await;
    let echo = Tcp::echo().await;
    let mut app = soon(App::open(route.proxy(), Proxy::Socks5, (HOST, echo.port))).await.unwrap();
    route.hops[0].slow(&[Direction::In]);
    let started = Instant::now();
    soon(app.exchange(&pattern(2 << 20, 21))).await.unwrap();
    assert!(started.elapsed() > LIMITS.heartbeat);
    route.hops[0].slow(&[]);
    soon(app.finish()).await;
    soon(route.stop()).await;
}

/// 任一端被强制结束并重新启动之后，另一端不需要任何操作就能继续使用。
#[tokio::test]
async fn either_end_can_be_restarted_alone() {
    let mut route = Route::start(core(), Model::Double, LIMITS, &[]).await;
    let echo = Tcp::echo().await;
    let target = (HOST, echo.port);
    let mut app = soon(App::open(route.proxy(), Proxy::Connect, target)).await.unwrap();
    app.exchange(b"before").await.unwrap();
    route.exit.kill().await;
    assert_eq!(soon(app.stream.read_u8()).await.unwrap_err().kind(), std::io::ErrorKind::ConnectionReset);
    assert!(soon(App::open(route.proxy(), Proxy::Connect, target)).await.is_err());
    route.restart_exit().await;
    usable(&route, target, PATIENCE).await;
    route.client.kill().await;
    route.restart_client().await;
    usable(&route, target, PATIENCE).await;
    soon(route.stop()).await;
}

/// 本地连接正常结束后立即归还名额，不等隧道与出口完成收尾。
#[tokio::test]
async fn a_finished_application_does_not_wait_for_the_tunnel_to_close() {
    let limits = Limits { heartbeat: Duration::from_secs(15), connections: 8, ..LIMITS };
    let route = Route::start(core(), Model::Mapped, limits, &["--max-connections=1".to_owned()]).await;
    let (echo, brief) =
        (Tcp::echo().await, Tcp::start(|mut site| async move { drop(site.write_all(b"bye").await) }).await);
    let mut app = soon(App::open(route.proxy(), Proxy::Socks5, (HOST, brief.port))).await.unwrap();
    // 出口从此收不到入口的结束通知，这条隧道要到存活期限才会关闭。
    route.hops[0].swallow(&[Direction::Out]);
    let mut answer = Vec::new();
    soon(app.stream.read_to_end(&mut answer)).await.unwrap();
    assert_eq!(answer, b"bye");
    drop(app);
    until("结束通知丢失", PATIENCE, || route.hops[0].lost() > 0).await;
    route.hops[0].swallow(&[]);
    assert_eq!(route.connections(), 1, "先前的隧道应当仍在收尾");
    usable(&route, (HOST, echo.port), Duration::from_secs(3)).await;
}

/// 没有 TLS 通知时，另一端即使继续写数据也不能靠映射的 FIN 或复位发现断开。
#[tokio::test]
async fn hiding_a_close_keeps_the_other_leg_open_for_writes() {
    let target = TcpListener::bind((HOST, 0)).await.unwrap();
    for (direction, reset) in
        [(Direction::Out, false), (Direction::In, false), (Direction::Out, true), (Direction::In, true)]
    {
        let hop = Hop::start(target.local_addr().unwrap().port(), 0).await;
        hop.hide_closing(&[direction]);
        let near = connect(hop.port).await.unwrap();
        let far = soon(target.accept()).await.unwrap().0;
        let (mut leaving, mut live) = if direction == Direction::Out { (near, far) } else { (far, near) };
        leaving.write_all(b"last").await.unwrap();
        let mut last = [0; 4];
        soon(live.read_exact(&mut last)).await.unwrap();
        assert_eq!(&last, b"last");
        if reset {
            sock::reset(leaving, false);
        } else {
            leaving.shutdown().await.unwrap();
            assert_eq!(soon(leaving.read(&mut [0])).await.unwrap(), 0);
        }
        until("映射已收到关闭", PATIENCE, || hop.hidden_closes() == 1).await;
        live.write_all(b"late").await.unwrap();
        tokio::select! {
            biased;
            end = live.read_u8() => panic!("映射传播了关闭：{direction:?} {end:?}"),
            () = until("反向数据已被吞掉", PATIENCE, || hop.lost() == 4) => {}
        }
        assert_eq!(hop.connections(), 1);
        live.shutdown().await.unwrap();
        until("两端都已离开", PATIENCE, || hop.connections() == 0).await;
    }
}

/// 有些映射不传播 TCP 的关闭。应用刚写完就离开时，取消要在 TLS 内送达，出口不能等到存活期限才释放。
#[tokio::test]
async fn a_hidden_close_still_releases_the_exit_after_the_last_bytes() {
    let limits = Limits { heartbeat: Duration::from_secs(15), ..LIMITS };
    let route = Route::start(core(), Model::Mapped, limits, &[]).await;
    route.hops[0].hide_closing(&[Direction::Out, Direction::In]);
    let (arrived, mut received) = tokio::sync::mpsc::unbounded_channel();
    let site = Tcp::start(move |mut stream| {
        let arrived = arrived.clone();
        async move {
            let mut bytes = Vec::new();
            let _ = stream.read_to_end(&mut bytes).await;
            arrived.send(bytes).unwrap();
        }
    })
    .await;
    let attempts = 8;
    for _ in 0..attempts {
        let mut app = soon(App::open(route.proxy(), Proxy::Socks5, (HOST, site.port))).await.unwrap();
        app.stream.write_all(&pattern(2000, 22)).await.unwrap();
        let left = Instant::now();
        sock::reset(app.stream, false);
        assert_eq!(soon(received.recv()).await.unwrap(), pattern(2000, 22));
        until("出口释放连接", PATIENCE, || route.exit.connections() == 0).await;
        assert!(left.elapsed() < Duration::from_secs(10), "{:?}", left.elapsed());
    }
    route.drained().await;
    assert_eq!(route.hops[0].hidden_closes(), attempts * 2);
}

/// 协议中途的复位只影响那一条连接。
#[tokio::test]
async fn resets_in_the_middle_of_the_protocol_end_only_that_connection() {
    let route = Route::start(core(), Model::Mapped, LIMITS, &[]).await;
    let echo = Tcp::echo().await;
    let target = (HOST, echo.port);
    // 入口等待出口应答时线路复位。
    route.hops[0].swallow(&[Direction::In]);
    let opening = App::open(route.proxy(), Proxy::Socks5, target);
    let breaking = async {
        until("握手已经开始", PATIENCE, || route.connections() == 1).await;
        sleep(Duration::from_millis(50)).await;
        route.hops[0].sever();
        route.hops[0].swallow(&[]);
    };
    let (opened, ()) = soon(async { tokio::join!(opening, breaking) }).await;
    assert!(opened.is_err());
    usable(&route, target, PATIENCE).await;

    // 出口完成认证、只收到半个请求时对端复位。它只有一个名额，要等前一条连接收尾。
    until("出口归还名额", PATIENCE, || route.exit.connections() == 0).await;
    let pem = std::fs::read(fixture::path("tls-ca.pem")).unwrap();
    let (tls, signal, resolver) = (ClientTls::new(&Trust::from_pem(&pem)), Abort::new(), Resolver::new(Duration::ZERO));
    let exit = Target::new(HOST, route.exit.port);
    let dial = Dial { target: &exit, timeout: PATIENCE, resolver: &resolver, avoid: None, signal: &signal };
    let mut peer = TlsDial { dial, name: fixture::NAME, tls: &tls, packet: false }.connect().await.unwrap();
    let token = Token::parse(fixture::TOKEN).unwrap();
    let hello = [&[1][..], token.expose(), &5000u32.to_be_bytes(), &[0, 0, 2, 1, 127]].concat();
    peer.write_all(&hello).await.unwrap();
    peer.flush().await.unwrap();
    soon(peer.read_exact(&mut [0; 5])).await.unwrap();
    let TlsStream::Client(peer) = peer else { unreachable!("由客户端发起") };
    sock::reset(peer.into_inner().0.into_tcp(), false);
    usable(&route, target, PATIENCE).await;
    // 进程异常退出会在这里表现为非零退出码。
    soon(route.stop()).await;
}
