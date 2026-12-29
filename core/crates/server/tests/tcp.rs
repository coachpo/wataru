//! 出口的 TCP 转发：先认证、再核对目标、最后拨号，以及取消与名额。

mod support;

use std::time::Duration;
use support::*;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use wataru_base::{Fault, Target, config::Token};
use wataru_tunnel::{
    Tunnel,
    handshake::login,
    open::{Exit, open_tcp, stage},
    proto::{Exact, encode_target, status},
};

async fn open(exit: &Exit, host: &str, port: u16) -> Result<Tunnel, Fault> {
    soon(open_tcp(exit, &Target::new(host, port), &signal(), &quiet)).await
}

async fn collect(tunnel: &Tunnel) -> Result<Vec<u8>, Fault> {
    let mut bytes = Vec::new();
    while let Some(chunk) = soon(tunnel.read()).await? {
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[tokio::test]
async fn names_are_resolved_at_the_exit_and_half_close_is_kept() {
    let exit = TestExit::start(|_| {}).await;
    let site = Site::start().await;
    let tunnel = open(&exit.exit(), "only-at-exit.test", site.port).await.unwrap();
    assert_eq!(exit.names.asked(), ["only-at-exit.test"]);
    let mut upstream = site.accept().await;
    tunnel.write(&b"request"[..]).await.unwrap();
    tunnel.finish();
    let mut request = Vec::new();
    soon(upstream.read_to_end(&mut request)).await.unwrap();
    assert_eq!(request, b"request");
    upstream.write_all(b"response").await.unwrap();
    drop(upstream);
    assert_eq!(collect(&tunnel).await.unwrap(), b"response");
    assert_eq!(soon(tunnel.closed()).await, Ok(()));
    exit.drained().await;
}

#[tokio::test]
async fn failures_are_reported_with_their_status() {
    let exit = TestExit::start(|_| {}).await;
    let unused = Site::start().await.port;
    for (host, port, expected) in
        [("127.0.0.1", unused, status::CONNECTION_REFUSED), ("missing.test", 80, status::HOST_UNREACHABLE)]
    {
        let fault = open(&exit.exit(), host, port).await.err().unwrap();
        assert_eq!(
            (fault.code(), fault.status, fault.stage.as_deref()),
            ("ERR_TARGET", Some(expected), Some(stage::OPEN))
        );
    }
    exit.drained().await;
    let impatient = TestExit::start(|config| config.common.connect = Duration::from_millis(60)).await;
    impatient.names.hold();
    let fault = open(&impatient.exit(), "slow.test", 80).await.err().unwrap();
    assert_eq!(fault.status, Some(status::TTL_EXPIRED));
    impatient.drained().await;
}

#[tokio::test]
async fn a_restricted_exit_never_resolves_other_targets() {
    let site = Site::start().await;
    let exit = TestExit::start(|config| config.allow_target = Some(Target::new("Allowed.Test", site.port))).await;
    for (host, port) in [("other.test", site.port), ("allowed.test", site.port ^ 1), ("127.0.0.1", site.port)] {
        let fault = open(&exit.exit(), host, port).await.err().unwrap();
        assert_eq!(fault.status, Some(status::NOT_ALLOWED));
    }
    assert!(exit.names.asked().is_empty());
    let _tunnel = open(&exit.exit(), "aLLowed.test", site.port).await.unwrap();
    // 拨号用配置中的写法，不用对端给出的等价拼写。
    assert_eq!(exit.names.asked(), ["Allowed.Test"]);
    site.accept().await;
}

#[tokio::test]
async fn nothing_is_resolved_or_dialed_before_authentication() {
    let exit = TestExit::start(|_| {}).await;
    let site = Site::start().await;
    let mut wrong = exit.exit();
    wrong.identity.token = Token::new([1; 32]);
    let fault = open(&wrong, "target.test", site.port).await.err().unwrap();
    assert_eq!((fault.code(), fault.stage.as_deref()), ("ERR_TUNNEL_AUTH", Some(stage::AUTH)));
    // 明文客户端得不到任何应答。
    for hello in [&b"\x05\x01\x00"[..], b"GET http://target.test/ HTTP/1.1\r\n\r\n"] {
        let mut plain = TcpStream::connect(exit.address).await.unwrap();
        plain.write_all(hello).await.unwrap();
        let mut reply = Vec::new();
        let _ = soon(plain.read_to_end(&mut reply)).await;
        assert!(reply.is_empty());
    }
    assert!(exit.names.asked().is_empty());
    site.untouched().await;
    exit.drained().await;
}

#[tokio::test]
async fn cancelling_during_resolution_never_reaches_the_target() {
    let exit = TestExit::start(|_| {}).await;
    let site = Site::start().await;
    exit.names.hold();
    let (hop, exit_view) = mapped(exit.address.port()).await;
    let target = Target::new("target.test", site.port);
    let cancel = signal();
    let opening = open_tcp(&exit_view, &target, &cancel, &quiet);
    let leaving = async {
        exit.names.wait_asked().await;
        cancel.abort(Fault::aborted("离开"));
        released_without_fin(&hop, exit.drained()).await;
    };
    let (opened, ()) = soon(async { tokio::join!(opening, leaving) }).await;
    assert_eq!(opened.err().unwrap(), Fault::aborted("离开").at(stage::OPEN));
    exit.names.answer_pending().await;
    site.untouched().await;
}

/// 一次性请求发完就半关闭。目标尚未接通时，半关闭不是放弃，真正离开才取消拨号。
#[tokio::test]
async fn finishing_before_the_target_answers_is_not_leaving() {
    enum Then {
        Wait,
        Leave,
        Fail,
    }
    for then in [Then::Wait, Then::Leave, Then::Fail] {
        let exit = TestExit::start(|_| {}).await;
        let site = Site::start().await;
        exit.names.hold();
        let view = exit.exit();
        let tls = exit.raw(false).await;
        let tunnel = soon(login(tls, &view.identity.token, view.heartbeat)).await.unwrap();
        tunnel.push(encode_target(&Target::new("target.test", site.port)).unwrap()).unwrap();
        tunnel.push(&b"request"[..]).unwrap();
        tunnel.finish();
        exit.names.wait_asked().await;
        match then {
            Then::Wait => {
                exit.names.release();
                assert_eq!(soon(tunnel.read_exact(1)).await.unwrap()[..], [status::OK]);
                let mut upstream = site.accept().await;
                let mut request = Vec::new();
                soon(upstream.read_to_end(&mut request)).await.unwrap();
                assert_eq!(request, b"request");
                upstream.write_all(b"response").await.unwrap();
                drop(upstream);
                assert_eq!(collect(&tunnel).await.unwrap(), b"response");
                assert_eq!(soon(tunnel.closed()).await, Ok(()));
                exit.drained().await;
                continue;
            }
            Then::Leave => drop(tunnel),
            Then::Fail => tunnel.destroy(Fault::plain("应用已失败")),
        }
        exit.drained().await;
        exit.names.release();
        site.untouched().await;
    }
}

#[tokio::test]
async fn a_silent_upstream_is_released_when_the_client_leaves() {
    let exit = TestExit::start(|_| {}).await;
    let site = Site::start().await;
    for finish_first in [false, true] {
        let tunnel = open(&exit.exit(), "127.0.0.1", site.port).await.unwrap();
        let mut upstream = site.accept().await;
        if finish_first {
            tunnel.finish();
            assert_eq!(soon(upstream.read(&mut [0; 1])).await.unwrap(), 0);
        }
        assert_eq!(exit.sessions(), 1);
        drop(tunnel);
        exit.drained().await;
        // 数据不完整时目标看到复位；已经结束写侧的连接只能普通关闭。
        assert_eq!(soon(upstream.read(&mut [0; 1])).await.is_err(), !finish_first);
    }
}

#[tokio::test]
async fn a_finished_upstream_keeps_its_slot_until_the_tail_is_delivered() {
    let exit = TestExit::start(|config| config.common.max_connections = 1).await;
    let site = Site::start().await;
    let tunnel = open(&exit.exit(), "127.0.0.1", site.port).await.unwrap();
    let mut upstream = site.accept().await;
    let body = vec![7; 3_000_000];
    let sent = tokio::spawn(async move {
        upstream.write_all(&body).await.unwrap();
        upstream.shutdown().await.unwrap();
        upstream
    });
    // 名额被占用时新连接会被立即关闭。
    let fault = open(&exit.exit(), "127.0.0.1", site.port).await.err().unwrap();
    assert_eq!((fault.code(), fault.stage.as_deref()), ("ECONNRESET", Some(stage::CONNECT)));
    assert_eq!(collect(&tunnel).await.unwrap().len(), 3_000_000);
    tunnel.finish();
    drop(soon(sent).await.unwrap());
    assert_eq!(soon(tunnel.closed()).await, Ok(()));
    exit.drained().await;
    let _next = open(&exit.exit(), "127.0.0.1", site.port).await.unwrap();
}

/// 双向都结束、TLS 已经关闭之后，目标仍可能没有收完最后一段。它既不能丢失，也不能无限占住名额。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_last_bytes_for_a_slow_target_hold_the_slot_until_taken_or_stalled() {
    // 小报文段和小接收窗口使系统缓冲远小于正文，尾部只能留在出口进程里。
    let listener = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    listener.set_recv_buffer_size(4096).unwrap();
    listener.set_tcp_mss(536).unwrap();
    listener.set_nonblocking(true).unwrap();
    listener.bind(&std::net::SocketAddr::from(([127, 0, 0, 1], 0)).into()).unwrap();
    listener.listen(8).unwrap();
    let port = listener.local_addr().unwrap().as_socket().unwrap().port();
    let listener = tokio::net::TcpListener::from_std(listener.into()).unwrap();
    let exit = TestExit::start(|config| {
        config.common.max_connections = 1;
        config.common.stall = Duration::from_millis(1500);
    })
    .await;
    let body: Vec<u8> = (0..250_000u32).map(|index| ((index * 31) >> 3) as u8).collect();
    for resumes in [true, false] {
        let tunnel = open(&exit.exit(), "127.0.0.1", port).await.unwrap();
        let mut upstream = soon(listener.accept()).await.unwrap().0;
        upstream.shutdown().await.unwrap();
        assert_eq!(soon(tunnel.read()).await, Ok(None));
        soon(tunnel.write(body.clone())).await.unwrap();
        tunnel.finish();
        assert_eq!(soon(tunnel.closed()).await, Ok(()));
        assert_eq!(exit.sessions(), 1, "尾部交付之前不归还名额");
        let mut received = Vec::new();
        if resumes {
            soon(upstream.read_to_end(&mut received)).await.unwrap();
            assert!(received == body, "尾部必须完整");
            exit.drained().await;
        } else {
            exit.drained().await;
            // 无进展到期后以复位结束，目标不会把半截正文当成完整内容。
            let ended = soon(upstream.read_to_end(&mut received)).await;
            assert_eq!(ended.unwrap_err().kind(), std::io::ErrorKind::ConnectionReset);
            assert!(received.len() < body.len());
        }
    }
}

#[tokio::test]
async fn leaving_between_login_and_request_resolves_nothing() {
    let exit = TestExit::start(|_| {}).await;
    let site = Site::start().await;
    let view = exit.exit();
    let cancel = signal();
    let leaving = cancel.clone();
    let watch = move |stage| {
        if stage == stage::OPEN {
            leaving.abort(Fault::aborted("认证后离开"));
        }
    };
    let opened = soon(open_tcp(&view, &Target::new("target.test", site.port), &cancel, &watch)).await;
    assert_eq!(opened.err().unwrap().to_string(), "认证后离开");
    exit.drained().await;
    assert!(exit.names.asked().is_empty());
}

/// 会话的状态会随并发连接成倍占用内存，嵌套的 future 也会占满线程栈。
#[tokio::test]
async fn sessions_stay_small() {
    let exit = TestExit::start(|_| {}).await;
    let (view, target, cancel) = (exit.exit(), Target::new("a.test", 1), signal());
    let opening = size_of_val(&open_tcp(&view, &target, &cancel, &quiet));
    let site = Site::start().await;
    let stream = TcpStream::connect(("127.0.0.1", site.port)).await.unwrap();
    let serving = size_of_val(&exit.server.serve(stream, "peer", &signal()));
    assert!(opening < 8 * 1024 && serving < 16 * 1024, "建链 {opening} 字节，会话 {serving} 字节");
}
