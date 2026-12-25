//! 固定 TCP 与 SOCKS5 入口，以及它们产生的事件。

#[path = "support/lab.rs"]
mod lab;

use lab::*;
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use twinferry_base::{Target, sock};
use twinferry_client::{fixed, socks5};

const SHORT: Duration = Duration::from_millis(200);
const LONG: Duration = Duration::from_secs(5);

async fn site() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

fn connect_request(port: u16) -> Vec<u8> {
    [&[5, 1, 0, 5, 1, 0, 1, 127, 0, 0, 1][..], &port.to_be_bytes()].concat()
}

const GRANTED: [u8; 12] = [5, 0, 5, 0, 0, 1, 0, 0, 0, 0, 0, 0];

#[tokio::test]
async fn a_fixed_target_may_speak_first() {
    let exit = TestExit::start(&[]).await;
    let (listener, port) = site().await;
    let target = Target::new("127.0.0.1", port);
    let mut lab = TestEntry::with(exit.address, TOKEN, Some(target.clone()), LONG, LONG);
    let (mut app, local) = local().await;
    let entry = lab.entry.clone();
    let session = tokio::spawn(async move { fixed::serve(&entry, local, &target).await });
    let mut upstream = soon(listener.accept()).await.unwrap().0;
    upstream.write_all(b"220 welcome").await.unwrap();
    let mut welcome = [0; 11];
    soon(app.read_exact(&mut welcome)).await.unwrap();
    app.write_all(b"bye").await.unwrap();
    app.shutdown().await.unwrap();
    let mut received = Vec::new();
    soon(upstream.read_to_end(&mut received)).await.unwrap();
    assert_eq!(received, b"bye");
    let sample = lab.entry.metrics.as_ref().unwrap().sample();
    assert_eq!((&sample["activeCount"], &sample["tunnels"][0]["phase"]), (&1.into(), &"halfClosed".into()));
    assert_eq!(sample["tunnels"][0]["peerPort"], app.local_addr().unwrap().port());
    assert_eq!(sample["recentClosed"], serde_json::json!([]));
    drop(upstream);
    soon(session).await.unwrap();
    let events = lab.events_until("tunnel.closed").await;
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["kind"], "tunnel.opened");
    assert_eq!(events[0]["message"], "隧道已建立");
    assert_eq!(events[0]["target"], format!("127.0.0.1:{port}"));
    assert_eq!(events[0]["tunnelID"], events[1]["tunnelID"]);
    let sample = lab.entry.metrics.as_ref().unwrap().sample();
    assert_eq!((&sample["upBytes"], &sample["downBytes"], &sample["activeCount"]), (&3.into(), &11.into(), &0.into()));
    assert_eq!(sample["proxyUpBytes"], 3);
    let receipt = &sample["recentClosed"][0];
    assert_eq!((&receipt["tunnelID"], &receipt["phase"]), (&events[1]["tunnelID"], &"closed".into()));
    assert_eq!((&receipt["upBytes"], &receipt["downBytes"]), (&3.into(), &11.into()));
}

#[tokio::test]
async fn an_unreachable_fixed_target_resets_the_application() {
    let exit = TestExit::start(&[]).await;
    let (_, port) = site().await;
    let target = Target::new("127.0.0.1", port);
    let mut lab = TestEntry::with(exit.address, TOKEN, Some(target.clone()), LONG, LONG);
    let (mut app, local) = local().await;
    soon(fixed::serve(&lab.entry, local, &target)).await;
    assert!(soon(app.read(&mut [0; 1])).await.is_err());
    let event = lab.event().await;
    assert_eq!(event["kind"], "tunnel.failed");
    assert_eq!((&event["stage"], &event["code"]), (&"OPEN/RESULT".into(), &"ERR_TARGET".into()));
    assert_eq!((&event["resultByte"], &event["message"]), (&5.into(), &"连接被拒绝".into()));
}

#[tokio::test]
async fn socks5_keeps_optimistic_data_and_reports_half_close() {
    let exit = TestExit::start(&[]).await;
    let (listener, port) = site().await;
    let lab = TestEntry::new(exit.address);
    let (mut app, local) = local().await;
    let entry = lab.entry.clone();
    let session = tokio::spawn(async move { socks5::serve(&entry, local).await });
    // 协商、请求和业务数据同批到达，随后只结束写侧。
    app.write_all(&[&connect_request(port)[..], b"hello"].concat()).await.unwrap();
    app.shutdown().await.unwrap();
    let mut upstream = soon(listener.accept()).await.unwrap().0;
    let mut request = Vec::new();
    soon(upstream.read_to_end(&mut request)).await.unwrap();
    assert_eq!(request, b"hello");
    upstream.write_all(b"world").await.unwrap();
    drop(upstream);
    let mut reply = Vec::new();
    soon(app.read_to_end(&mut reply)).await.unwrap();
    assert_eq!(reply, [&GRANTED[..], b"world"].concat());
    soon(session).await.unwrap();
    // 没有赶上采样的短连接也留下来源端口和最终字节数。
    let sample = lab.entry.metrics.as_ref().unwrap().sample();
    let receipt = &sample["recentClosed"][0];
    assert_eq!((&receipt["protocol"], &receipt["host"]), (&"SOCKS5".into(), &"127.0.0.1".into()));
    assert_eq!(receipt["peerPort"], app.local_addr().unwrap().port());
    assert_eq!((&receipt["upBytes"], &receipt["downBytes"]), (&5.into(), &5.into()));
}

#[tokio::test]
async fn socks5_refusals_name_their_reason() {
    let exit = TestExit::start(&[]).await;
    let (_, unused) = site().await;
    for (input, expected, code) in [
        (vec![5, 1, 2], vec![5, 0xff], "ERR_SOCKS_METHOD"),
        (vec![5, 0], vec![5, 1, 0, 1, 0, 0, 0, 0, 0, 0], "ERR_SOCKS_REQUEST"),
        (vec![5, 1, 0, 5, 2, 0, 1, 127, 0, 0, 1, 0, 80], vec![5, 0, 5, 7, 0, 1, 0, 0, 0, 0, 0, 0], "ERR_SOCKS_COMMAND"),
        (vec![5, 1, 0, 5, 1, 0, 9], vec![5, 0, 5, 8, 0, 1, 0, 0, 0, 0, 0, 0], "ERR_SOCKS_REQUEST"),
        (vec![5, 1, 0, 5, 1, 0, 3, 0], vec![5, 0, 5, 4, 0, 1, 0, 0, 0, 0, 0, 0], "ERR_SOCKS_REQUEST"),
        (connect_request(unused), vec![5, 0, 5, 5, 0, 1, 0, 0, 0, 0, 0, 0], "ERR_TARGET"),
    ] {
        let mut lab = TestEntry::new(exit.address);
        let (mut app, local) = local().await;
        app.write_all(&input).await.unwrap();
        app.shutdown().await.unwrap();
        soon(socks5::serve(&lab.entry, local)).await;
        let mut reply = Vec::new();
        soon(app.read_to_end(&mut reply)).await.unwrap();
        assert_eq!(reply, expected, "{input:?}");
        assert_eq!(lab.event().await["code"], code);
    }
}

/// 协商途中复位多半是端口探测或应用取消，不是一次协议错误，不应出现在活动记录里。
#[tokio::test]
async fn a_reset_during_the_negotiation_is_not_a_refusal() {
    let exit = TestExit::start(&[]).await;
    let mut lab = TestEntry::new(exit.address);
    let (mut app, first) = local().await;
    app.write_all(&[5, 1, 0]).await.unwrap();
    let entry = lab.entry.clone();
    let session = tokio::spawn(async move { socks5::serve(&entry, first).await });
    let mut method = [0; 2];
    soon(app.read_exact(&mut method)).await.unwrap();
    assert_eq!(method, [5, 0]);
    sock::reset(app, false);
    soon(session).await.unwrap();
    // 随后的第一条事件属于另一条连接上真正的拒绝。
    let (mut app, second) = local().await;
    app.write_all(&[5, 1, 2]).await.unwrap();
    soon(socks5::serve(&lab.entry, second)).await;
    assert_eq!(lab.event().await["code"], "ERR_SOCKS_METHOD");
}

/// 应用离开后不能再向出口提交目标。
#[tokio::test]
async fn an_application_reset_cancels_the_opening() {
    // 接受连接但从不应答的出口。
    let (silent, port) = site().await;
    let mut lab = TestEntry::new(([127, 0, 0, 1], port).into());
    let (mut app, local) = local().await;
    app.write_all(&connect_request(80)).await.unwrap();
    let entry = lab.entry.clone();
    let session = tokio::spawn(async move { socks5::serve(&entry, local).await });
    let _held = soon(silent.accept()).await.unwrap();
    soon(app.read_exact(&mut [0; 2])).await.unwrap();
    sock::reset(app, false);
    soon(session).await.unwrap();
    let event = lab.event().await;
    assert_eq!((&event["code"], &event["stage"]), (&"ABORT_ERR".into(), &"TCP/TLS".into()));
}

#[tokio::test]
async fn one_deadline_covers_the_whole_opening() {
    let (silent, port) = site().await;
    let mut lab = TestEntry::with(([127, 0, 0, 1], port).into(), TOKEN, None, SHORT, LONG);
    let (mut app, local) = local().await;
    app.write_all(&connect_request(80)).await.unwrap();
    soon(socks5::serve(&lab.entry, local)).await;
    drop(silent);
    let mut reply = Vec::new();
    soon(app.read_to_end(&mut reply)).await.unwrap();
    assert_eq!(reply[2..4], [5, 6]);
    assert_eq!(lab.event().await["code"], "ETIMEDOUT");
}

#[tokio::test]
async fn a_wrong_credential_is_not_a_target_failure() {
    let exit = TestExit::start(&[]).await;
    let mut lab = TestEntry::with(exit.address, &"A".repeat(43), None, LONG, LONG);
    let (mut app, local) = local().await;
    app.write_all(&connect_request(80)).await.unwrap();
    soon(socks5::serve(&lab.entry, local)).await;
    let mut reply = Vec::new();
    soon(app.read_to_end(&mut reply)).await.unwrap();
    assert_eq!(reply[2..4], [5, 1]);
    let event = lab.event().await;
    assert_eq!((&event["code"], &event["stage"]), (&"ERR_TUNNEL_AUTH".into(), &"AUTH".into()));
}
