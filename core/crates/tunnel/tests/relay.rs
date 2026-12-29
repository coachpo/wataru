//! 双向转发：背压、半关闭、截断与无进展期限。

mod support;

use bytes::{Bytes, BytesMut};
use socket2::SockRef;
use std::time::Duration;
use support::*;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpSocket, TcpStream},
    task::JoinSet,
};
use wataru_base::{Abort, Result, clock::Tick, sock};
use wataru_tunnel::{
    Channel, Protocol, Tcp, Tunnel,
    frame::END_FRAME,
    proto::Exact,
    relay::{Stall, relay},
};

const PATIENT: Stall = Stall { limit: PATIENCE, tunnels: false };

/// 没有外部取消的转发。
async fn forward(far: Channel, near: Channel, stall: Stall) -> Result<()> {
    relay(far, near, stall, &Abort::new()).await
}

/// 应用 ⇄ [TCP ⇄ 隧道] ⇄ 对端隧道。返回（应用侧套接字，对端隧道，转发结果）。
async fn bridge(protocol: Protocol, stall: Stall) -> (TcpStream, Tunnel, tokio::task::JoinHandle<Result<()>>) {
    let (near, far) = tunnels(protocol, SECOND, SECOND).await;
    let (app, local) = sockets().await;
    near.monitor();
    far.monitor();
    let task = tokio::spawn(forward(Channel::Tunnel(near), Channel::Tcp(Tcp::new(local)), stall));
    (app, far, task)
}

#[tokio::test]
async fn carries_both_directions_to_a_clean_end() {
    let (app, far, task) = bridge(Protocol::Tcp, PATIENT).await;
    let (up, down) = (pattern(6_000_000, 11), pattern(5_000_000, 12));
    let (mut input, mut output) = app.into_split();
    let (answer, request) = soon(async {
        tokio::join!(
            async {
                let mut answer = Vec::new();
                input.read_to_end(&mut answer).await.unwrap();
                answer
            },
            async {
                let send = async {
                    output.write_all(&up).await.unwrap();
                    drop(output);
                };
                let answer = async {
                    for part in down.chunks(50_000) {
                        far.write(Bytes::copy_from_slice(part)).await.unwrap();
                    }
                    far.finish();
                };
                let ((), (), request) = tokio::join!(send, answer, collect(&far));
                request.unwrap()
            }
        )
    })
    .await;
    assert!(answer == down && request == up);
    assert_eq!(soon(task).await.unwrap(), Ok(()));
    assert_eq!(soon(far.closed()).await, Ok(()));
}

/// TLS 可以先于应用读完而关闭，已收到的内容仍要完整交付。
#[tokio::test]
async fn a_slow_application_still_gets_everything() {
    // 发送方等待 TLS 关闭的期限就是存活期限，应用要在这之内把积压读到低水位。
    let (near, far) = tunnels(Protocol::Tcp, PATIENCE, PATIENCE).await;
    let (mut app, local) = sockets().await;
    let task = tokio::spawn(forward(Channel::Tunnel(near), Channel::Tcp(Tcp::new(local)), PATIENT));
    app.shutdown().await.unwrap();
    assert_eq!(soon(collect(&far)).await.unwrap(), b"");
    let body = pattern(1_500_000, 13);
    let sender = async {
        far.write(Bytes::from(body.clone())).await.unwrap();
        far.finish();
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    soon(sender).await;
    let mut received: Vec<u8> = Vec::new();
    let mut part = [0; 30_000];
    loop {
        match soon(app.read(&mut part)).await.unwrap() {
            0 => break,
            count => received.extend(&part[..count]),
        }
        if received.len() < 300_000 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    assert!(received == body);
    assert_eq!(soon(task).await.unwrap(), Ok(()));
}

/// 服务器不读完请求就应答，或只写不读的客户端直接关闭，都会在数据之后紧跟复位。
/// 接收方必须先看到完整的内容，然后才是真正的结局：对端先正常结束的仍是正常结束。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reset_right_after_the_data_loses_nothing() {
    for round in 0..96 {
        let [upward, tunneled, finished, large] = [1, 2, 4, 8].map(|bit| round & bit != 0);
        let case = format!("第 {round} 轮：上行={upward} 经隧道={tunneled} 先结束={finished} 大块={large}");
        let ((app, local), (upstream, site)) = (sockets().await, sockets().await);
        let [local, upstream] = [local, upstream].map(|stream| Channel::Tcp(Tcp::new(stream)));
        let mut relays = JoinSet::new();
        if tunneled {
            let (near, far) = tunnels(Protocol::Tcp, SECOND, SECOND).await;
            relays.spawn(forward(Channel::Tunnel(near), local, PATIENT));
            relays.spawn(forward(Channel::Tunnel(far), upstream, PATIENT));
        } else {
            relays.spawn(forward(upstream, local, PATIENT));
        }
        let (mut sender, mut receiver) = if upward { (app, site) } else { (site, app) };
        // 大块超过发送队列和系统缓冲的余量，复位到达时一部分还停在途中。
        let body = pattern(if large { 300_000 } else { 100 }, 18);
        sender.write_all(&body).await.unwrap();
        sock::drained(&sender, PATIENCE).await;
        if finished {
            sender.shutdown().await.unwrap();
        }
        sock::reset(sender, false);
        if large {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let mut received = Vec::new();
        let ended = soon(receiver.read_to_end(&mut received)).await;
        assert!(received == body, "{case}：只收到 {} 字节", received.len());
        // 先结束再复位时，macOS 不再报告结束，只报告复位。内容完整，但只能按中断处理；没有结束的绝不能算完整。
        let judged = |complete: bool| complete == finished || !complete && cfg!(target_os = "macos");
        assert!(judged(ended.is_ok()), "{case}：{ended:?}");
        drop(receiver);
        while let Some(result) = soon(relays.join_next()).await {
            let result = result.unwrap();
            assert!(judged(result.is_ok()), "{case}：{result:?}");
        }
    }
}

/// 应用正常结束请求之后离开。没有内容要写给它时不算失败，有内容写不出去才算。
#[tokio::test]
async fn leaving_after_a_clean_end_fails_only_when_something_is_left_to_deliver() {
    let (mut app, far, task) = bridge(Protocol::Tcp, PATIENT).await;
    app.write_all(b"request").await.unwrap();
    app.shutdown().await.unwrap();
    assert_eq!(soon(collect(&far)).await.unwrap(), b"request");
    sock::reset(app, false);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!task.is_finished() && far.failure().is_none());
    far.write(&b"answer"[..]).await.unwrap();
    assert!(soon(task).await.unwrap().is_err());
    soon(far.failed()).await;
}

/// 双向都结束、TLS 已经关闭之后，应用可能还没有收完最后一段。它要么完整交付，要么在期限内以复位结束。
#[tokio::test]
async fn the_tail_outlives_tls_but_not_the_stall_limit() {
    let limit = Duration::from_millis(1500);
    // macOS 不采用这么小的接收缓冲，本机连接总能多收下约 330 KB。
    let body = pattern(if cfg!(target_os = "macos") { 530_000 } else { 200_000 }, 17);
    for resumes in [true, false] {
        let (near, far) = tunnels(Protocol::Tcp, SECOND, SECOND).await;
        // 系统缓冲远小于正文，尾部只能停在进程里。接收缓冲必须在建立连接之前缩小，
        // 否则已经通告的窗口会让系统丢弃收到的数据，恢复读取时只能等待重传。
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let app = TcpSocket::new_v4().unwrap();
        app.set_recv_buffer_size(4096).unwrap();
        let (app, local) = tokio::join!(app.connect(listener.local_addr().unwrap()), listener.accept());
        let (mut app, local) = (app.unwrap(), local.unwrap().0);
        SockRef::from(&local).set_send_buffer_size(4096).unwrap();
        let stall = Stall { limit, tunnels: false };
        let task = tokio::spawn(forward(Channel::Tunnel(near), Channel::Tcp(Tcp::new(local)), stall));
        app.shutdown().await.unwrap();
        assert_eq!(soon(collect(&far)).await.unwrap(), b"");
        far.write(body.clone()).await.unwrap();
        far.finish();
        assert_eq!(soon(far.closed()).await, Ok(()));
        assert!(!task.is_finished(), "尾部交付之前不能返回");
        let mut received = Vec::new();
        if resumes {
            soon(app.read_to_end(&mut received)).await.unwrap();
            assert!(received == body);
            assert_eq!(soon(task).await.unwrap(), Ok(()));
        } else {
            let fault = soon(task).await.unwrap().unwrap_err();
            assert_eq!((fault.code(), fault.to_string()), ("ETIMEDOUT", "TCP 写入背压未解除（1500ms）".into()));
            let ended = soon(app.read_to_end(&mut received)).await;
            assert_eq!(ended.unwrap_err().kind(), std::io::ErrorKind::ConnectionReset);
            assert!(received.len() < body.len());
        }
    }
}

#[tokio::test]
async fn truncated_tunnels_reset_the_application() {
    let (tunnel, mut peer) = against_raw(Protocol::Tcp, SECOND).await;
    let (mut app, local) = sockets().await;
    let task = tokio::spawn(forward(Channel::Tunnel(tunnel), Channel::Tcp(Tcp::new(local)), PATIENT));
    peer.write_all(&[0, 0, 4, b'p', b'a', b'r', b't']).await.unwrap();
    peer.flush().await.unwrap();
    app.read_exact(&mut [0; 4]).await.unwrap();
    peer.shutdown().await.unwrap();
    assert_eq!(soon(app.read(&mut [0; 1])).await.unwrap_err().kind(), std::io::ErrorKind::ConnectionReset);
    assert!(soon(task).await.unwrap().unwrap_err().to_string().starts_with("隧道被截断"));
}

#[tokio::test]
async fn an_application_reset_cancels_the_tunnel() {
    for protocol in [Protocol::Tcp, Protocol::Packet] {
        let (app, far, task) = bridge(protocol, PATIENT).await;
        sock::reset(app, false);
        soon(far.failed()).await;
        assert_eq!(soon(task).await.unwrap().unwrap_err().code(), "ECONNRESET");
    }
}

/// 上行被隧道反压而停读时，仍要及时发现应用已复位。
#[tokio::test]
async fn a_reset_is_noticed_while_reading_is_blocked() {
    let (app, far, task) = bridge(Protocol::Tcp, PATIENT).await;
    let body = pattern(1 << 20, 14);
    // 对端不读取，直到一路写满。复位之前送达的数据已经没有机会交付，等待不超过收尾期限。
    while tokio::time::timeout(Duration::from_millis(100), app.writable()).await.is_ok() {
        let _ = app.try_write(&body);
    }
    let started = Tick::now();
    sock::reset(app, false);
    assert_eq!(soon(task).await.unwrap().unwrap_err().code(), "ECONNRESET");
    assert!(started.elapsed() < 2 * SECOND);
    soon(far.failed()).await;
}

/// 应用不再读取，写给它的数据堆满之后离开。没有可以等待的数据，应马上结束。
#[tokio::test]
async fn a_reader_that_leaves_is_not_waited_for() {
    let (app, far, task) = bridge(Protocol::Tcp, PATIENT).await;
    let body = Bytes::from(pattern(1 << 20, 19));
    while tokio::time::timeout(Duration::from_millis(100), far.write(body.clone())).await.is_ok() {}
    let left = Tick::now();
    sock::reset(app, false);
    assert!(soon(task).await.unwrap().is_err());
    assert!(left.elapsed() < Duration::from_millis(800), "{:?}", left.elapsed());
}

#[tokio::test]
async fn a_blocked_application_is_dropped_after_the_stall_limit() {
    let limit = Duration::from_millis(150);
    let (mut app, far, task) = bridge(Protocol::Tcp, Stall { limit, tunnels: false }).await;
    let body = Bytes::from(pattern(1 << 20, 15));
    let writer = async { while far.write(body.clone()).await.is_ok() {} };
    soon(writer).await;
    let fault = soon(task).await.unwrap().unwrap_err();
    assert_eq!((fault.code(), fault.to_string()), ("ETIMEDOUT", "TCP 写入背压未解除（150ms）".into()));
    // 应用读完已到达的前缀后看到复位，而不是正常结束。
    let mut sink = Vec::new();
    assert!(soon(app.read_to_end(&mut sink)).await.is_err());
}

#[tokio::test]
async fn half_closed_applications_must_keep_making_progress() {
    let limit = Duration::from_secs(2);
    let (near, far) = tunnels(Protocol::Tcp, PATIENCE, PATIENCE).await;
    let (mut app, local) = sockets().await;
    let stall = Stall { limit, tunnels: false };
    let task = tokio::spawn(forward(Channel::Tunnel(near), Channel::Tcp(Tcp::new(local)), stall));
    let started = Tick::now();
    far.finish();
    assert_eq!(soon(app.read(&mut [0; 1])).await.unwrap(), 0);
    // 有数据就重新计时，总时长可以超过期限。
    for _ in 0..10 {
        tokio::time::sleep(limit / 8).await;
        app.write_all(b"x").await.unwrap();
    }
    let fault = soon(task).await.unwrap().unwrap_err();
    assert_eq!((fault.code(), fault.to_string()), ("ETIMEDOUT", "半关闭后无数据进展（2000ms）".into()));
    assert!(started.elapsed() >= limit * 9 / 4);
}

/// 应用先结束写侧后可以长时间等待响应，由隧道心跳判断对端存活。
#[tokio::test]
async fn waiting_for_an_answer_is_not_a_stall() {
    let limit = Duration::from_millis(80);
    let (mut app, far, task) = bridge(Protocol::Tcp, Stall { limit, tunnels: false }).await;
    app.write_all(b"question").await.unwrap();
    app.shutdown().await.unwrap();
    assert_eq!(soon(collect(&far)).await.unwrap(), b"question");
    tokio::time::sleep(limit * 3).await;
    far.write(&b"answer"[..]).await.unwrap();
    far.finish();
    let mut answer = Vec::new();
    soon(app.read_to_end(&mut answer)).await.unwrap();
    assert_eq!(answer, b"answer");
    assert_eq!(soon(task).await.unwrap(), Ok(()));
}

#[tokio::test]
async fn a_dead_tunnel_is_noticed_after_the_application_finished_reading() {
    let (tunnel, mut peer) = against_raw(Protocol::Tcp, SECOND).await;
    let (mut app, local) = sockets().await;
    let task = tokio::spawn(forward(Channel::Tunnel(tunnel), Channel::Tcp(Tcp::new(local)), PATIENT));
    peer.write_all(&END_FRAME).await.unwrap();
    peer.flush().await.unwrap();
    assert_eq!(soon(app.read(&mut [0; 1])).await.unwrap(), 0);
    peer.shutdown().await.unwrap();
    assert!(soon(task).await.unwrap().is_err());
    // FIN 已经发出，不能再混用 RST；应用写入时会发现连接已关闭。
    soon(async {
        while app.write_all(b"x").await.is_ok() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
}

#[tokio::test]
async fn negotiation_leftovers_come_first() {
    let (mut app, local) = sockets().await;
    app.write_all(b"456789").await.unwrap();
    app.shutdown().await.unwrap();
    let tcp = Tcp::with_early(local, BytesMut::from(&b"0123"[..]));
    assert_eq!(soon(tcp.read_exact(2)).await.unwrap(), "01");
    assert_eq!(soon(tcp.read_exact(4)).await.unwrap(), "2345");
    let mut rest = Vec::new();
    while let Some(chunk) = soon(tcp.read()).await.unwrap() {
        rest.extend_from_slice(&chunk);
    }
    assert_eq!(rest, b"6789");
}

/// 应用每次读完停一会儿再读。系统为它放大接收窗口之后，停顿期间才能多攒一些数据。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reader_that_pauses_soon_gets_a_larger_window() {
    let (mut app, local) = sockets().await;
    let writing = tokio::spawn(async move { Tcp::new(local).write(Bytes::from(vec![0; 32 << 20]), None).await });
    let mut buffer = vec![0; 1 << 20];
    let mut largest = 0;
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        largest = largest.max(app.read(&mut buffer).await.unwrap());
    }
    writing.abort();
    assert!(largest > 256 * 1024, "接收窗口没有放大: {largest}");
}

/// 直连不经过隧道，两端都是 TCP，正常结束与截断的区分相同。
#[tokio::test]
async fn direct_connections_use_the_same_rules() {
    let ((mut app, local), (upstream, mut site)) = (sockets().await, sockets().await);
    let (near, far) = (Tcp::new(local), Tcp::new(upstream));
    let meter = far.meter().clone();
    meter.start();
    let task = tokio::spawn(forward(Channel::Tcp(far), Channel::Tcp(near), PATIENT));
    app.write_all(b"ping").await.unwrap();
    app.shutdown().await.unwrap();
    let mut request = Vec::new();
    soon(site.read_to_end(&mut request)).await.unwrap();
    assert_eq!(request, b"ping");
    site.write_all(b"answer").await.unwrap();
    drop(site);
    let mut answer = Vec::new();
    soon(app.read_to_end(&mut answer)).await.unwrap();
    assert_eq!(answer, b"answer");
    assert_eq!(soon(task).await.unwrap(), Ok(()));
    assert_eq!((meter.up(), meter.down()), (4, 6));

    let ((mut app, local), (upstream, site)) = (sockets().await, sockets().await);
    let task = tokio::spawn(forward(Channel::Tcp(Tcp::new(upstream)), Channel::Tcp(Tcp::new(local)), PATIENT));
    sock::reset(site, false);
    assert!(soon(app.read(&mut [0; 1])).await.is_err());
    assert_eq!(soon(task).await.unwrap().unwrap_err().code(), "ECONNRESET");
}

/// 两端不再提交数据，也不会有人再调用一次 write 来发现背压。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn bridge_bounds_the_last_batch_even_if_no_more_writes_follow() {
    let (tls, mut peer) = narrow(Protocol::Bridge).await;
    let lifetime = wataru_tunnel::link::Lifetime { own: PATIENCE, peer: PATIENCE };
    let sink = Tunnel::start(tls, &[], wataru_tunnel::link::Framing::Frames, lifetime).unwrap();
    sink.write(vec![42; 192 * 1024]).await.unwrap();
    peer.write_all(&wataru_tunnel::frame::END_FRAME).await.unwrap();
    peer.flush().await.unwrap();
    soon(sink.ended()).await;
    let (mut upstream, local) = sockets().await;
    upstream.shutdown().await.unwrap();
    let stall = Stall { limit: Duration::from_millis(150), tunnels: true };
    let result = forward(Channel::Tcp(Tcp::new(local)), Channel::Tunnel(sink), stall);
    let error = tokio::time::timeout(5 * SECOND, result).await.unwrap().unwrap_err();
    assert_eq!(error.code(), "ETIMEDOUT");
}

/// 应用还没有半关闭，发出一批数据后等回复。即使没有下一次写入，扩展停读也要超时。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn bridge_bounds_a_finite_burst_without_a_fin() {
    let (tls, mut peer) = narrow(Protocol::Bridge).await;
    let lifetime = wataru_tunnel::link::Lifetime { own: PATIENCE, peer: PATIENCE };
    let sink = Tunnel::start(tls, &[], wataru_tunnel::link::Framing::Frames, lifetime).unwrap();
    let (mut upstream, local) = sockets().await;
    let stall = Stall { limit: Duration::from_millis(250), tunnels: true };
    let task = tokio::spawn(forward(Channel::Tcp(Tcp::new(local)), Channel::Tunnel(sink), stall));
    upstream.write_all(&[5; 60_000]).await.unwrap();
    soon(peer.read_exact(&mut [0])).await.unwrap();
    let error = tokio::time::timeout(3 * SECOND, task).await.unwrap().unwrap().unwrap_err();
    assert_eq!(error.code(), "ETIMEDOUT");
}

/// 逐条消费 TLS 记录，单批数据的发送总耗时超过静默期限。每次实际写入都应延长等待。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_slow_bridge_renews_its_write_limit_on_partial_flushes() {
    use wataru_tunnel::frame::{SEND_PAYLOAD, data_header};

    let (tls, mut peer) = narrow(Protocol::Bridge).await;
    let lifetime = wataru_tunnel::link::Lifetime { own: PATIENCE, peer: PATIENCE };
    let sink = Tunnel::start(tls, &[], wataru_tunnel::link::Framing::Frames, lifetime).unwrap();
    let body = pattern(14 * SEND_PAYLOAD, 42);
    sink.write(body.clone()).await.unwrap();
    let (mut upstream, local) = sockets().await;
    upstream.shutdown().await.unwrap();
    let stall = Stall { limit: Duration::from_millis(600), tunnels: true };
    let task = tokio::spawn(forward(Channel::Tcp(Tcp::new(local)), Channel::Tunnel(sink), stall));
    for data in body.chunks(SEND_PAYLOAD) {
        let mut record = vec![0; data.len() + 3];
        soon(peer.read_exact(&mut record)).await.unwrap();
        assert_eq!(record[..3], data_header(data.len()));
        assert_eq!(&record[3..], data);
        tokio::time::sleep(stall.limit / 5).await;
    }
    let mut end = [0; 3];
    soon(peer.read_exact(&mut end)).await.unwrap();
    assert_eq!(end, END_FRAME);
    peer.write_all(&END_FRAME).await.unwrap();
    peer.shutdown().await.unwrap();
    assert_eq!(soon(read_all(&mut peer)).await, (vec![], true));
    assert_eq!(soon(task).await.unwrap(), Ok(()));
}

/// 转发一侧的 END 失败时，另一侧已经到达的 DATA 仍然有效。
#[tokio::test]
async fn a_failed_end_flush_keeps_the_reverse_prefix() {
    let (far, mut reader) = against_raw(Protocol::Tcp, PATIENCE).await;
    let (near, mut writer) = against_raw(Protocol::Bridge, PATIENCE).await;
    reader.write_all(&END_FRAME).await.unwrap();
    reader.flush().await.unwrap();
    soon(far.ended()).await;
    let frame = [0, 0, 2, 4, 5];
    writer.write_all(&frame).await.unwrap();
    writer.shutdown().await.unwrap();
    soon(near.failed()).await;
    let stall = Stall { limit: SECOND, tunnels: true };
    assert!(soon(forward(Channel::Tunnel(far), Channel::Tunnel(near), stall)).await.is_err());
    assert_eq!(soon(read_all(&mut reader)).await.0, frame);
}

/// 先把已收到的数据写给应用，再等待 TCP 确认。两个阶段共用一次尾部预算。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_reset_does_not_restart_the_tail_budget_while_draining() {
    let (tunnel, mut peer) = against_raw(Protocol::Tcp, PATIENCE).await;
    let frame = [&[0, 0x30, 0][..], &[5; 12_288]].concat();
    peer.write_all(&frame.repeat(8)).await.unwrap();
    peer.shutdown().await.unwrap();
    soon(tunnel.failed()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app = TcpSocket::new_v4().unwrap();
    app.set_recv_buffer_size(4096).unwrap();
    let (app, local) = tokio::join!(app.connect(listener.local_addr().unwrap()), listener.accept());
    let (_app, local) = (app.unwrap(), local.unwrap().0);
    SockRef::from(&local).set_send_buffer_size(4096).unwrap();
    tokio::time::pause();
    let started = Tick::now();
    let outcome = forward(Channel::Tunnel(tunnel), Channel::Tcp(Tcp::new(local)), PATIENT).await;
    assert!(outcome.is_err());
    assert!(started.elapsed() < Duration::from_millis(1500), "{:?}", started.elapsed());
}

/// TCP 复位时已经有 DATA 写进 TLS，但窄窗口使最后一批还没有刷完。
#[cfg(target_os = "linux")]
async fn reset_during_tunnel_write(reverse: bool, length: usize, resumes: bool) {
    use wataru_tunnel::{
        frame::Decoder,
        link::{Framing, Lifetime},
    };

    let (tls, mut peer) = narrow(Protocol::Tcp).await;
    let lifetime = Lifetime { own: PATIENCE, peer: PATIENCE };
    let sink = Tunnel::start(tls, &[], Framing::Frames, lifetime).unwrap();
    let observer = sink.observer();
    let (mut app, local) = sockets().await;
    let (source, sink) = (Channel::Tcp(Tcp::new(local)), Channel::Tunnel(sink));
    let (far, near) = if reverse { (source, sink) } else { (sink, source) };
    let task = tokio::spawn(forward(far, near, PATIENT));
    let body = pattern(length, 44);
    app.write_all(&body).await.unwrap();
    sock::drained(&app, PATIENCE).await;
    let mut wire = vec![0; 4];
    soon(peer.read_exact(&mut wire)).await.unwrap();

    tokio::time::pause();
    let started = Tick::now();
    sock::reset(app, false);
    if resumes {
        tokio::time::sleep(SECOND / 2).await;
        tokio::time::resume();
        assert!(!observer.is_closed(), "尚有时间交付剩余数据：{length}");
        soon(peer.read_to_end(&mut wire)).await.unwrap();
    }
    assert_eq!(soon(task).await.unwrap().unwrap_err().code(), "ECONNRESET");
    assert!(observer.is_closed(), "返回前必须释放 TLS");
    if !resumes {
        let elapsed = started.elapsed();
        tokio::time::resume();
        assert!((SECOND..SECOND + Duration::from_millis(100)).contains(&elapsed), "{elapsed:?}");
        assert!(soon(peer.read_to_end(&mut wire)).await.is_err());
    }
    let mut decoder = Decoder::new(false);
    let mut received = Vec::new();
    decoder.feed(&wire, |part| received.extend_from_slice(part)).unwrap();
    assert!(!decoder.ended() && !received.is_empty() && body.starts_with(&received));
    assert_eq!(received.len() == body.len(), resumes);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_reset_limits_the_tunnel_tail_to_one_second() {
    for reverse in [false, true] {
        // 小块已进 TLS；大块在等发送队列腾出余量时就耗尽尾部期限。
        for length in [60_000, 220_000] {
            reset_during_tunnel_write(reverse, length, false).await;
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_reader_resuming_within_the_tail_receives_all_queued_data() {
    for reverse in [false, true] {
        for length in [60_000, 90_000] {
            reset_during_tunnel_write(reverse, length, true).await;
        }
    }
}

/// 来源发来 DATA 和 END 后，没有等反向 END 就断开。前缀仍需交付给暂时停读的另一端，
/// 但不能替这次中断补发一个正常结束。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_half_close_before_failure_does_not_discard_the_blocked_tail() {
    use wataru_tunnel::{
        frame::{Decoder, SEND_PAYLOAD, data_header},
        link::{Framing, Lifetime},
    };

    let (near, mut extension) = against_raw(Protocol::Bridge, PATIENCE).await;
    let (tls, mut reader) = narrow(Protocol::Tcp).await;
    let far = Tunnel::start(tls, &[], Framing::Frames, Lifetime { own: PATIENCE, peer: PATIENCE }).unwrap();
    let body = pattern(60_000, 76);
    for data in body.chunks(SEND_PAYLOAD) {
        extension.write_all(&data_header(data.len())).await.unwrap();
        extension.write_all(data).await.unwrap();
    }
    extension.write_all(&END_FRAME).await.unwrap();
    extension.flush().await.unwrap();
    soon(near.ended()).await;
    let left = near.observer();
    let stall = Stall { limit: PATIENCE, tunnels: true };
    let mut forwarding = std::pin::pin!(forward(Channel::Tunnel(far), Channel::Tunnel(near), stall));
    let mut wire = vec![0; 3];
    let disconnect = async {
        reader.read_exact(&mut wire).await.unwrap();
        extension.shutdown().await.unwrap();
        left.closed().await;
    };
    // 先让转发任务观察到来源失效，才恢复对末批 DATA 的读取。
    tokio::select! {
        biased;
        result = &mut forwarding => panic!("对端还没读完末批数据：{result:?}"),
        () = soon(disconnect) => {}
    }
    let (result, read) = soon(async { tokio::join!(&mut forwarding, reader.read_to_end(&mut wire)) }).await;
    assert!(result.is_err());
    read.unwrap();
    let mut decoder = Decoder::new(false);
    let mut received = Vec::new();
    decoder.feed(&wire, |part| received.extend_from_slice(part)).unwrap();
    assert_eq!(received.len(), body.len());
    assert!(received == body && decoder.is_complete() && !decoder.ended());
}

/// 独立撤销仍按本端存活期限和通知上限的较小值等待，不使用 TCP 转发的尾部期限。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn standalone_cancellation_keeps_its_notice_budget() {
    use wataru_tunnel::link::{Framing, Lifetime};

    for (protocol, own) in [(Protocol::Tcp, PATIENCE), (Protocol::Packet, PATIENCE), (Protocol::Packet, SECOND / 2)] {
        let (tls, _peer) = narrow(protocol).await;
        let tunnel = Tunnel::start(tls, &[], Framing::Frames, Lifetime { own, peer: PATIENCE }).unwrap();
        tunnel.push(vec![7; 60_000]).unwrap();
        let observer = tunnel.observer();
        tokio::time::pause();
        let started = Tick::now();
        Channel::Tunnel(tunnel).abort(wataru_base::Fault::aborted("主动取消")).await;
        let elapsed = started.elapsed();
        tokio::time::resume();
        assert!(observer.is_closed());
        let limit = own.min(sock::LINGER);
        assert!((limit..limit + Duration::from_millis(100)).contains(&elapsed), "{protocol:?}: {elapsed:?}");
    }
}

/// 双向数据已经交付，一侧的 TLS 收尾失败仍要终止另一侧，不能把驱动留到存活期限。
#[tokio::test]
async fn bridge_reclaims_both_drivers_if_a_peer_breaks_during_tls_shutdown() {
    for break_far in [true, false] {
        let (far, mut exit) = against_raw(Protocol::Tcp, PATIENCE).await;
        let (near, mut extension) = against_raw(Protocol::Bridge, PATIENCE).await;
        let observed = [far.observer(), near.observer()];
        let stall = Stall { limit: PATIENCE, tunnels: true };
        let task = tokio::spawn(forward(Channel::Tunnel(far), Channel::Tunnel(near), stall));
        for peer in [&mut exit, &mut extension] {
            peer.write_all(&END_FRAME).await.unwrap();
            peer.flush().await.unwrap();
        }
        for peer in [&mut exit, &mut extension] {
            assert_eq!(soon(read_all(peer)).await, (END_FRAME.to_vec(), true));
        }
        // 两边都收到了 close_notify，一个对端发送非法尾帧，另一个对端保持静默。
        let broken = if break_far { &mut exit } else { &mut extension };
        broken.write_all(&END_FRAME).await.unwrap();
        broken.flush().await.unwrap();
        let fault = tokio::time::timeout(SECOND, task).await.unwrap().unwrap().unwrap_err();
        assert_eq!(fault.to_string(), "应用 END 之后仍有数据");
        assert!(observed.iter().all(|side| side.is_closed()), "还有一端没有释放 TLS");
    }
}

/// 本机桥两端都是隧道，任一侧写不动都要有期限。
#[tokio::test]
async fn bridged_tunnels_are_bounded_in_both_directions() {
    let limit = Duration::from_millis(150);
    for reverse in [false, true] {
        let (near, extension) = tunnels(Protocol::Tcp, SECOND, SECOND).await;
        let (exit, remote) = tunnels(Protocol::Tcp, SECOND, SECOND).await;
        let task = tokio::spawn(forward(Channel::Tunnel(exit), Channel::Tunnel(near), Stall { limit, tunnels: true }));
        let source = if reverse { &extension } else { &remote };
        let body = Bytes::from(pattern(1 << 20, 16));
        soon(async { while source.write(body.clone()).await.is_ok() {} }).await;
        let fault = soon(task).await.unwrap().unwrap_err();
        assert_eq!((fault.code(), fault.to_string()), ("ETIMEDOUT", "隧道排空超时".into()));
    }
}
