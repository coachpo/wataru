//! 建链结果的归类。对端是逐字节控制的出口。

mod support;

use std::time::Duration;
use support::*;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
};
use wataru_base::{Abort, Fault, Target, resolve::Resolver};
use wataru_tls::{ClientTls, ServerTls, Trust};
use wataru_tunnel::{
    frame::{END_FRAME, HEARTBEAT_FRAME, data_header},
    open::{Exit, Identity, open_packet, open_tcp},
    packet::Request,
};

const FIXTURES: &str = "../../test/fixtures";

/// 应答之后的行为。
#[derive(Clone, Copy, PartialEq)]
enum Then {
    /// 立即关闭 TLS，不等客户端的 END。
    Close,
    /// 不断发送心跳，始终不结束。
    Beat,
}

/// 只接待一条连接的出口：认证通过后等到 OPEN，写出 `reply`。
async fn scripted_exit(reply: Vec<u8>, then: Then) -> (Exit, JoinHandle<()>) {
    let read = |name: &str| std::fs::read(format!("{FIXTURES}/{name}")).unwrap();
    let tls = ServerTls::new(&read("tls-server.pem"), &read("tls-server-key.pem")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let serving = tokio::spawn(async move {
        let (mut peer, _) = tls.accept(listener.accept().await.unwrap().0).await.unwrap();
        peer.read_exact(&mut [0; 37]).await.unwrap();
        peer.write_all(&[0, 0, 0, 0x75, 0x30]).await.unwrap();
        peer.flush().await.unwrap();
        assert_ne!(peer.read(&mut [0; 512]).await.unwrap(), 0);
        peer.write_all(&reply).await.unwrap();
        peer.flush().await.unwrap();
        while then == Then::Beat && peer.write_all(&HEARTBEAT_FRAME).await.is_ok() && peer.flush().await.is_ok() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let _ = peer.shutdown().await;
        let _ = peer.read_to_end(&mut Vec::new()).await;
    });
    let identity = Identity {
        name: "localhost".into(),
        tls: ClientTls::new(&Trust::from_pem(&read("tls-ca.pem"))),
        token: token(3),
    };
    let server = Target::new(address.ip().to_string(), address.port());
    let resolver = Resolver::new(Duration::ZERO);
    (Exit { server, identity, resolver, avoid: None, connect: PATIENCE, heartbeat: Duration::from_secs(5) }, serving)
}

fn message(payload: &[u8], tail: &[u8]) -> Vec<u8> {
    [&data_header(payload.len())[..], payload, tail].concat()
}

async fn tcp(reply: Vec<u8>) -> Fault {
    let (exit, serving) = scripted_exit(reply, Then::Close).await;
    let target = Target::new("a.test", 80);
    let fault = soon(open_tcp(&exit, &target, &Abort::new(), &|_| {})).await.err().unwrap();
    soon(serving).await.unwrap();
    fault
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_is_reported_even_if_the_exit_closes_at_once() {
    for code in [1, 2, 5] {
        let fault = tcp(message(&[code], &END_FRAME)).await;
        assert_eq!(
            (fault.code(), fault.status, fault.stage.as_deref()),
            ("ERR_TARGET", Some(code), Some("OPEN/RESULT"))
        );
    }
    let (exit, serving) = scripted_exit(message(&[7, 0, 0, 0], &END_FRAME), Then::Close).await;
    let request = Request::Udp(Target::new("a.test", 53));
    let fault = soon(open_packet(&exit, &request, &Abort::new(), &|_| {})).await.err().unwrap();
    assert_eq!(fault.code(), "ERR_TUNNEL_CAPABILITY");
    soon(serving).await.unwrap();
}

/// 探测只确认协商结果。附带业务数据，或只有心跳而不结束，都不能算作可用的出口。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_probe_must_end_without_any_data() {
    let answer = [0, 1, 0, 0];
    for (reply, code, limit) in [
        (message(&[&answer[..], &[0xab]].concat(), &END_FRAME), "ERR_PACKET_PROTOCOL", PATIENCE),
        (message(&answer, &[]), "ETIMEDOUT", Duration::from_secs(2)),
    ] {
        let (mut exit, serving) = scripted_exit(reply, Then::Beat).await;
        exit.connect = limit;
        let fault = soon(open_packet(&exit, &Request::Probe, &Abort::new(), &|_| {})).await.err().unwrap();
        assert_eq!((fault.code(), fault.stage.as_deref()), (code, Some("OPEN/RESULT")), "{fault}");
        soon(serving).await.unwrap();
    }
}

/// 成功状态与非法字节同批到达时，隧道已经不可信，不能当成已接通。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn success_followed_by_invalid_bytes_is_not_a_connection() {
    for tail in [vec![9, 0, 0], [&END_FRAME[..], &data_header(1), &[1]].concat()] {
        let fault = tcp(message(&[0], &tail)).await;
        assert_eq!((fault.code(), fault.status), ("", None), "{tail:?}: {fault}");
    }
}
