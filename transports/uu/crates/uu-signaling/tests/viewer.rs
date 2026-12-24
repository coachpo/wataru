//! The controlling side of a room against a scripted loopback service.
mod support;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{net::Ipv4Addr, time::Duration};
use support::{Fixture, Socket};
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::timeout,
};
use tokio_tungstenite::{accept_async, tungstenite::Message};
use uu_identity::{Controller, Room};
use uu_signaling::{Description, Error, Signal};

const LIMIT: Duration = Duration::from_secs(5);

#[test]
fn routing_hints_exclude_ticket_material_and_url_syntax() {
    let room = Room {
        signaling_list: vec![
            "wss://host.invalid:7000/path?ticket=private".into(),
            "wss://[::1]:443/".into(),
            "wss://user:private@untrusted.invalid".into(),
            "http://untrusted.invalid".into(),
        ],
        token: "private".into(),
        ws_connect_timeout_ms: 3000,
    };
    assert_eq!(Signal::bootstrap(&room), ["host.invalid", "::1"]);
}

async fn next(ws: &mut Socket) -> Message {
    ws.next().await.unwrap().unwrap()
}

async fn event(ws: &mut Socket) -> Value {
    let message = next(ws).await;
    serde_json::from_str(message.to_text().unwrap().strip_prefix("42").unwrap()).unwrap()
}

async fn send(ws: &mut Socket, prefix: &str, body: Value) {
    ws.send(Message::text(format!("{prefix}{body}")))
        .await
        .unwrap();
}

/// Accept the viewer and its tool request, then hand over to the scenario.
/// The attachment is compared with bytes written out by hand.
async fn room<F, Fut>(scenario: F) -> (JoinHandle<Result<Signal, Error>>, JoinHandle<()>)
where
    F: FnOnce(Socket, String) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send,
{
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::bind(dir.path()).await.unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let grant = Room {
        signaling_list: vec![format!("wss://{}/", listener.local_addr().unwrap())],
        token: "synthetic".into(),
        ws_connect_timeout_ms: 3000,
    };
    let ca = fixture.ca.clone();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(fixture.tls.accept(tcp).await.unwrap())
            .await
            .unwrap();
        ws.send(Message::text(
            r#"0{"sid":"one","pingInterval":50000,"pingTimeout":50000}"#,
        ))
        .await
        .unwrap();
        assert_eq!(next(&mut ws).await, Message::text("40"));
        ws.send(Message::text("40")).await.unwrap();

        let request = next(&mut ws).await;
        let request = request.to_text().unwrap().strip_prefix("451-11").unwrap();
        let request: Value = serde_json::from_str(request).unwrap();
        assert_eq!(request[0], "control");
        assert_eq!(request[1]["app_data"], json!({"_placeholder":true,"num":0}));
        let id = request[1]["app_control_id"].as_str().unwrap().to_owned();
        let streamer = request[1]["streamer_data"].as_str().unwrap();
        let streamer: Value = serde_json::from_str(streamer).unwrap();
        assert_eq!(streamer["control_id"], id);
        let options = b"\x04\x08\x09\x40\x04\x4a\x03mac\x50\x01\x62\x064.50.0";
        assert_eq!(next(&mut ws).await, Message::binary(&options[..]));
        scenario(ws, id).await;
    });
    let client = tokio::spawn(async move {
        let _keep = &dir;
        let viewer = Controller {
            device_id: "mac".into(),
            version: "4.50.0".into(),
        };
        Signal::control_room(grant, &viewer, Some(&ca), true).await
    });
    (client, server)
}

#[tokio::test]
async fn offers_after_the_grant_and_keeps_events_that_overtook_it() {
    let (done, finished) = oneshot::channel();
    let (client, server) = room(|mut ws, id| async move {
        let early = json!(["soac",{"client_id":"host","data":{"ice_id":"ice","app_control_id":id,
            "type":"candidate","candidate":{"candidate":"candidate:early"}}}]);
        send(&mut ws, "42", early).await;
        // Another acknowledgement or another session's release grants nothing.
        let other = json!(["success",{"client_id":"x","ice_id":"x","iceServers":[]}]);
        send(&mut ws, "4310", other).await;
        send(&mut ws, "42", json!(["released",{"ice_id":"other"}])).await;
        let grant = json!(["success",{"client_id":"host","ice_id":"ice","iceServers":[],"force_relay":true}]);
        send(&mut ws, "4311", grant).await;
        assert_eq!(
            event(&mut ws).await,
            json!(["soac",{"client_id":"host","data":{"type":"offer","sdp":"offer","ice_network_type":3,
                "app_control_id":id,"ice_id":"ice"}}])
        );
        assert_eq!(
            event(&mut ws).await[1]["data"]["candidate"],
            json!({"candidate":"candidate:local","sdpMid":"0","sdpMLineIndex":0})
        );
        let answer =
            json!(["soac",{"client_id":"host","data":{"type":"answer","ice_id":"ice","sdp":"answer"}}]);
        send(&mut ws, "42", answer).await;
        finished.await.unwrap();
        send(&mut ws, "42", json!(["left",{"client_id":"host","ice_id":"ice"}])).await;
        assert!(!matches!(ws.next().await, Some(Ok(Message::Text(_)))));
    })
    .await;
    let mut signal = timeout(LIMIT, client).await.unwrap().unwrap().unwrap();
    assert_eq!(signal.peer_ip(), Some(Ipv4Addr::LOCALHOST.into()));
    assert_eq!(signal.ice(), &json!({"iceServers":[],"force_relay":true}));
    let (line, candidates) = mpsc::channel(1);
    line.send("local".into()).await.unwrap();
    signal
        .send_description(Description {
            sdp: "offer".into(),
            mid: "0".into(),
            index: 0,
            candidates,
        })
        .await
        .unwrap();
    let answer = timeout(LIMIT, signal.recv_description()).await.unwrap();
    assert_eq!(answer.unwrap(), "answer");
    let mut remote = signal.take_candidates().unwrap();
    assert_eq!(remote.recv().await.as_deref(), Some("early"));
    done.send(()).unwrap();
    assert_eq!(signal.monitor().await, Err(Error::Released));
    timeout(LIMIT, server).await.unwrap().unwrap();
}

#[tokio::test]
async fn an_offer_from_the_host_is_not_an_answer() {
    let (client, _server) = room(|mut ws, _| async move {
        let grant = json!(["success",{"client_id":"host","ice_id":"ice","iceServers":[]}]);
        send(&mut ws, "4311", grant).await;
        let offer =
            json!(["soac",{"client_id":"host","data":{"type":"offer","ice_id":"ice","sdp":"x"}}]);
        send(&mut ws, "42", offer).await;
        let _ = ws.next().await;
    })
    .await;
    let mut signal = timeout(LIMIT, client).await.unwrap().unwrap().unwrap();
    assert_eq!(signal.recv_description().await, Err(Error::Protocol));
}

#[tokio::test]
async fn a_refused_or_mismatched_grant_never_starts_a_session() {
    let named = |app: &str| json!(["success",{"client_id":"host","ice_id":"ice","iceServers":[],"app_control_id":app}]);
    for (prefix, reply, expected) in [
        ("4311", json!(["fail",{"code":1120}]), Error::LoginRequired),
        (
            "4311",
            json!(["fail",{"code":4007,"msg":"synthetic-private"}]),
            Error::Rejected(4007),
        ),
        ("4311", json!(["fail"]), Error::Protocol),
        ("4311", json!(["success"]), Error::Protocol),
        ("4311", json!(["success", "text"]), Error::Protocol),
        ("4311", named("other"), Error::Protocol),
        (
            "4311",
            json!(["success",{"client_id":"host","ice_id":"ice"}]),
            Error::Protocol,
        ),
        ("42", json!(["expired", {}]), Error::LoginRequired),
    ] {
        let (client, _server) = room(move |mut ws, _| async move {
            send(&mut ws, prefix, reply).await;
            let _ = ws.next().await;
        })
        .await;
        let error = timeout(LIMIT, client)
            .await
            .unwrap()
            .unwrap()
            .err()
            .unwrap();
        assert_eq!(error, expected);
        assert!(!format!("{error} {error:?}").contains("private"));
    }
}

#[tokio::test]
async fn heartbeats_do_not_extend_an_unanswered_request() {
    let (asked, waiting) = oneshot::channel();
    let (client, _server) = room(|mut ws, _| async move {
        ws.send(Message::text("2")).await.unwrap();
        assert_eq!(next(&mut ws).await, Message::text("3"));
        asked.send(()).unwrap();
        let _ = ws.next().await;
    })
    .await;
    timeout(LIMIT, waiting).await.unwrap().unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(12)).await;
    assert_eq!(client.await.unwrap().err(), Some(Error::Timeout));
}
