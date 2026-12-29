//! 认证、请求与业务数据同批到达时的次序。
//!
//! 对端逐字节构造全部内容，不等出口应答，因此能看出出口是否在认证之前就处理了请求。

mod support;

use support::*;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UdpSocket,
};
use wataru_base::{Fault, Target, config::Token};
use wataru_tls::{Protocol, ServerTls};
use wataru_tunnel::{
    frame::{CANCEL_FRAME, END_FRAME, data_header},
    handshake::admit,
    open::{open_packet, open_tcp, stage},
    packet::Request,
    proto::encode_target,
};

const LIFETIME: u32 = 60_000;

fn hello(version: u8, token: &str, lifetime: u32) -> Vec<u8> {
    [&[version][..], Token::parse(token).unwrap().expose(), &lifetime.to_be_bytes()].concat()
}

fn data(payload: &[u8]) -> Vec<u8> {
    [&data_header(payload.len())[..], payload].concat()
}

/// 一次写出全部内容，返回出口关闭之前的全部应答。
async fn exchange(exit: &TestExit, packet: bool, bytes: &[u8]) -> Vec<u8> {
    let mut tls = exit.raw(packet).await;
    tls.write_all(bytes).await.unwrap();
    tls.flush().await.unwrap();
    let mut reply = Vec::new();
    // 出口可以直接断开，已经收到的应答仍然有效。
    let _ = soon(tls.read_to_end(&mut reply)).await;
    reply
}

const WRONG: &str = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE";

/// 进入 AUTH 的通知可以同步撤销本次建链。此时 TLS 已完成，不能发出任何凭据或目标。
#[tokio::test]
async fn cancelling_at_auth_entry_notifies_the_exit_before_credentials() {
    cancel_auth(true).await;
}

/// 出口已验证 AUTH，但成功应答尚未到达入口。撤销只能发送 TLS 关闭通知，不能提交 OPEN。
#[tokio::test]
async fn cancelling_auth_without_fin_closes_tls_without_sending_open() {
    cancel_auth(false).await;
}

async fn cancel_auth(before_offer: bool) {
    let tls = ServerTls::new(
        include_bytes!("../../../test/fixtures/tls-server.pem"),
        include_bytes!("../../../test/fixtures/tls-server-key.pem"),
    )
    .unwrap();
    let peer = Site::start().await;
    for protocol in [Protocol::Tcp, Protocol::Packet] {
        let (hop, view) = mapped(peer.port).await;
        let cancel = signal();
        let target = Target::new("target.test", 53);
        let opening = async {
            let watch = |stage| {
                assert_ne!(stage, stage::OPEN);
                if before_offer && stage == stage::AUTH {
                    cancel.abort(Fault::aborted("撤销认证"));
                }
            };
            if protocol == Protocol::Tcp {
                open_tcp(&view, &target, &cancel, &watch).await.err().unwrap()
            } else {
                open_packet(&view, &Request::Udp(target), &cancel, &watch).await.err().unwrap()
            }
        };
        let accepting = async {
            let (mut stream, negotiated) = tls.accept(peer.accept().await).await.unwrap();
            assert_eq!(negotiated, protocol);
            if before_offer {
                released_without_fin(&hop, async move {
                    assert_eq!(stream.read(&mut [0]).await.unwrap(), 0, "撤销后仍发送认证字节");
                })
                .await;
                return;
            }
            hop.swallow_replies();
            let tunnel = admit(stream, &view.identity.token, view.heartbeat, view.connect).await.unwrap();
            eventually("扣住 AUTH 应答", view.connect, || hop.lost() > 0).await;
            cancel.abort(Fault::aborted("撤销认证"));
            released_without_fin(&hop, async {
                let fault = tunnel.read().await.unwrap_err();
                assert_eq!(fault.to_string(), "隧道被截断：双向应用 END 完成前 TLS 已结束");
                assert!(!tunnel.received_end());
                assert_eq!(tunnel.closed().await, Err(fault));
            })
            .await;
        };
        let (fault, ()) = soon(async { tokio::join!(opening, accepting) }).await;
        let reason = Fault::aborted("撤销认证");
        assert_eq!(fault, if protocol == Protocol::Tcp { reason.at(stage::AUTH) } else { reason });
    }
}

#[tokio::test]
async fn a_request_sent_with_an_invalid_login_is_never_acted_upon() {
    let helper = Helper::new("printf '\\000\\000'; exec cat");
    let exit = TestExit::start(|config| {
        config.udp = true;
        config.tun_helper = helper.path();
    })
    .await;
    let (site, datagrams) = (Site::start().await, UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let stream = data(&[&encode_target(&Target::new("target.test", site.port)).unwrap()[..], b"early"].concat());
    let udp = Target::new("target.test", datagrams.local_addr().unwrap().port());
    let udp = data(&[&Request::Udp(udp).encode().unwrap()[..], &[0, 5], b"early"].concat());
    let ip = data(&Request::Ip { mtu: 1280 }.encode().unwrap());
    for (packet, request) in [(false, &stream), (true, &udp), (true, &ip)] {
        for (login, answer) in [
            (hello(1, WRONG, LIFETIME), &[1][..]),
            // 版本或期限无效时直接断开，不给出应答。
            (hello(0, TOKEN, LIFETIME), &[]),
            (hello(2, TOKEN, LIFETIME), &[]),
            (hello(6, TOKEN, LIFETIME), &[]),
            (hello(7, TOKEN, LIFETIME), &[]),
            (hello(1, TOKEN, 0), &[]),
            (hello(1, TOKEN, 0x8000_0000), &[]),
        ] {
            let reply = exchange(&exit, packet, &[&login[..], request].concat()).await;
            assert_eq!(reply, answer, "数据报 {packet}，认证 {:?}", &login[..1]);
        }
    }
    exit.drained().await;
    assert!(exit.names.asked().is_empty() && helper.opened().is_empty());
    site.untouched().await;
    assert!(datagrams.try_recv(&mut [0; 16]).is_err(), "目标不应收到数据报");
}

#[tokio::test]
async fn an_incomplete_or_unknown_request_is_never_acted_upon() {
    let helper = Helper::new("printf '\\000\\000'; exec cat");
    let exit = TestExit::start(|config| {
        config.udp = true;
        config.tun_helper = helper.path();
    })
    .await;
    let site = Site::start().await;
    let target = Target::new("target.test", site.port);
    let (stream, udp) = (encode_target(&target).unwrap(), Request::Udp(target).encode().unwrap());
    let ip = Request::Ip { mtu: 1280 }.encode().unwrap();
    for (packet, request) in [
        (false, &stream[..stream.len() - 1]),
        (false, &[9, 0, 0]),
        (true, &udp[..udp.len() - 1]),
        (true, &ip[..ip.len() - 1]),
        (true, &[0x7f, 0, 0, 0, 0]),
        // MTU 越过两端各一。
        (true, &[2, 0x04, 0xff]),
        (true, &[2, 0x23, 0x29]),
        // 另一种协议的请求。
        (false, &ip),
        (true, &stream),
    ] {
        let bytes = [&hello(1, TOKEN, LIFETIME)[..], &data(request), &END_FRAME].concat();
        let reply = exchange(&exit, packet, &bytes).await;
        // 认证通过了，但请求没有得到应答。数据报协议另发取消帧，让对端尽快释放。
        assert_eq!(reply[..1], [0], "{request:?}");
        assert!(reply[5..].is_empty() || packet && reply[5..] == CANCEL_FRAME, "{request:?}: {reply:?}");
    }
    exit.drained().await;
    assert!(exit.names.asked().is_empty() && helper.opened().is_empty());
    site.untouched().await;
}

/// 通过认证后只发来半个请求的连接不能一直占用名额。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_unfinished_request_is_dropped_after_the_idle_limit() {
    use std::time::Duration;
    use wataru_base::config::HANDSHAKE;

    let exit = TestExit::start(|_| {}).await;
    let open = encode_target(&Target::new("target.test", 80)).unwrap();
    let mut tls = exit.raw(false).await;
    tls.write_all(&[hello(1, TOKEN, LIFETIME), data(&open[..5])].concat()).await.unwrap();
    tls.flush().await.unwrap();
    soon(tls.read_exact(&mut [0; 5])).await.unwrap();
    // 出口已经读到开头的字节，正在等待其余部分。
    tokio::time::sleep(Duration::from_millis(50)).await;
    tokio::time::pause();
    tokio::time::advance(HANDSHAKE - Duration::from_secs(1)).await;
    tokio::time::resume();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(exit.sessions(), 1);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::time::resume();
    exit.drained().await;
    assert!(exit.names.asked().is_empty());
}

/// 独立客户端可以不等认证应答。已经收到的请求和数据不得丢失，也不得要求重发。
#[tokio::test]
async fn a_request_sent_with_a_valid_login_is_served() {
    let exit = TestExit::start(|config| config.udp = true).await;
    let site = Site::start().await;
    let open = encode_target(&Target::new("only-at-exit.test", site.port)).unwrap();
    let mut tls = exit.raw(false).await;
    let bytes = [&hello(1, TOKEN, LIFETIME)[..], &data(&[&open[..], b"request"].concat()), &END_FRAME].concat();
    tls.write_all(&bytes).await.unwrap();
    tls.flush().await.unwrap();
    let mut upstream = site.accept().await;
    let mut request = Vec::new();
    soon(upstream.read_to_end(&mut request)).await.unwrap();
    assert_eq!(request, b"request");
    upstream.write_all(b"response").await.unwrap();
    drop(upstream);
    let mut reply = vec![0; 5 + 4 + 3 + 8 + 3];
    soon(tls.read_exact(&mut reply)).await.unwrap();
    assert_eq!(reply[0], 0);
    assert_eq!(reply[5..], [&data(&[0])[..], &data(b"response"), &END_FRAME].concat());
    drop(tls);

    let origin = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let target = Target::new("only-at-exit.test", origin.local_addr().unwrap().port());
    let request = [&Request::Udp(target).encode().unwrap()[..], &[0, 8], b"question"].concat();
    let mut tls = exit.raw(true).await;
    tls.write_all(&[hello(1, TOKEN, LIFETIME), data(&request)].concat()).await.unwrap();
    tls.flush().await.unwrap();
    let mut buffer = [0; 32];
    let (length, _) = soon(origin.recv_from(&mut buffer)).await.unwrap();
    assert_eq!(&buffer[..length], b"question");
    assert_eq!(exit.names.asked(), ["only-at-exit.test"; 2]);
    drop(tls);
    exit.drained().await;
}
