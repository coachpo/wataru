//! Authenticated loopback WSS. All room tickets and network descriptions are synthetic.
use flate2::{Compression, write::GzEncoder};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{io::Write, net::Ipv4Addr, sync::Arc, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time::timeout,
};
use tokio_rustls::{TlsAcceptor, server::TlsStream};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async,
    tungstenite::{
        Message,
        handshake::server::{Request, Response},
        http::StatusCode,
    },
};
use uu_identity::{Role, Room};
use uu_signaling::{Description, Error, Signal};

type Ws = WebSocketStream<TlsStream<TcpStream>>;
const ICE: &str = "test-ice";
const SDP: &str = "v=0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=candidate:one\r\n";

fn ticket(role: Role, endpoint: String) -> Room {
    Room {
        role,
        signaling_list: vec![endpoint],
        token: "test-grant".into(),
        ws_connect_timeout_ms: 3000,
        client_id: "local".into(),
        device_id: "device".into(),
        controller_platform: 92,
        client_version: "1".into(),
    }
}

async fn scripted<F, Fut>(role: Role, status: StatusCode, serve: F) -> Result<Signal, Error>
where
    F: FnOnce(Ws, oneshot::Receiver<()>) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let dir = tempfile::tempdir().unwrap();
    let ca = dir.path().join("test.pem");
    let key = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    std::fs::write(&ca, key.cert.pem()).unwrap();
    let cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![key.cert.der().clone()],
        rustls::pki_types::PrivatePkcs8KeyDer::from(key.key_pair.serialize_der()).into(),
    )
    .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(cfg));
    let tcp = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let room = ticket(role, format!("wss://{}/", tcp.local_addr().unwrap()));
    let (publish, published) = oneshot::channel();
    let server = async move {
        let (conn, _) = tcp.accept().await.unwrap();
        let tls = acceptor.accept(conn).await.unwrap();
        let ws = accept_hdr_async(tls, move |req: &Request, resp: Response| {
            assert_eq!(req.uri().path(), "/socket.io/");
            assert_eq!(req.uri().query(), Some("transport=websocket&EIO=4"));
            assert_eq!(req.headers()["x-nrd-auth"], "test-grant");
            assert!(req.headers().get("authorization").is_none());
            if status != StatusCode::OK {
                return Err(tokio_tungstenite::tungstenite::http::Response::builder()
                    .status(status)
                    .body(None)
                    .unwrap());
            }
            Ok(resp)
        })
        .await;
        if status != StatusCode::OK {
            assert!(ws.is_err());
            return;
        }
        let mut ws = ws.unwrap();
        ws.send(Message::text(
            r#"0{"sid":"one","pingInterval":50000,"pingTimeout":50000}"#,
        ))
        .await
        .unwrap();
        assert_eq!(next(&mut ws).await, Message::text("40"));
        ws.send(Message::text("40")).await.unwrap();
        serve(ws, published).await;
    };
    let (result, ()) = timeout(Duration::from_secs(8), async {
        let notify = || {
            let _ = publish.send(());
        };
        tokio::join!(Signal::connect_room(room, Some(&ca), true, notify), server)
    })
    .await
    .unwrap();
    result
}

async fn next(ws: &mut Ws) -> Message {
    ws.next().await.unwrap().unwrap()
}

async fn send(ws: &mut Ws, text: &str) {
    ws.send(Message::text(text)).await.unwrap();
}

async fn control(ws: &mut Ws) -> String {
    let request = next(ws).await;
    let header: Value =
        serde_json::from_str(request.to_text().unwrap().strip_prefix("451-11").unwrap()).unwrap();
    assert_eq!(header[0], "control");
    assert_eq!(header[1]["app_data"], json!({"_placeholder":true,"num":0}));
    let options = next(ws).await;
    assert_eq!(
        options.into_data().as_ref(),
        b"\x04\x08\x09\x40\x5c\x4a\x06device\x50\x01\x62\x011"
    );
    header[1]["app_control_id"].as_str().unwrap().to_string()
}

async fn invite(ws: &mut Ws, app: &str, payload: Vec<u8>) {
    let body = json!({"ice_id":ICE,"client_id":"peer","app_control_id":app,"data":{"iceServers":[],"force_relay":false},
        "app_data":{"_placeholder":true,"num":0}});
    send(ws, &format!("451-{}", json!(["be-controlled", body]))).await;
    send(ws, "2between").await;
    assert_eq!(next(ws).await, Message::text("3between"));
    ws.send(Message::binary(payload)).await.unwrap();
}

#[tokio::test]
async fn room_info_publishes_only_on_the_matching_ack_and_still_waits_for_control() {
    for ack in [
        r#"4311[{"room_id":"test-room","publisher":{}}]"#,
        r#"4311["success",{}]"#,
    ] {
        let result = scripted(
            Role::Host,
            StatusCode::OK,
            move |mut ws, mut published| async move {
                assert_eq!(next(&mut ws).await, Message::text(r#"4211["room_info"]"#));
                send(&mut ws, r#"4312[{"room_id":"other","publisher":{}}]"#).await;
                send(&mut ws, r#"4311[{}]"#).await;
                send(&mut ws, r#"4311[{"room_id":"","publisher":{}}]"#).await;
                send(&mut ws, r#"4311[{"room_id":"room"}]"#).await;
                send(&mut ws, r#"4311[{"room_id":"room","publisher":false}]"#).await;
                // Pongs prove all preceding packets were processed, without a timing assumption.
                send(&mut ws, "2before").await;
                assert_eq!(next(&mut ws).await, Message::text("3before"));
                assert!(matches!(
                    published.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                ));
                send(&mut ws, ack).await;
                send(&mut ws, "2after").await;
                assert_eq!(next(&mut ws).await, Message::text("3after"));
                published.try_recv().unwrap();
                send(&mut ws, r#"42["expired",{}]"#).await;
            },
        )
        .await;
        assert_eq!(result.err(), Some(Error::LoginRequired));
    }
}

#[tokio::test]
async fn host_waits_for_explicit_mapping_and_checks_every_route_identity() {
    let mut s = scripted(Role::Host, StatusCode::OK, |mut ws, _| async move {
        assert_eq!(next(&mut ws).await, Message::text(r#"4211["room_info"]"#));
        send(&mut ws, r#"4311["success",{}]"#).await;
        send(&mut ws, r#"42["be-controlled",{"ice_id":"plain"}]"#).await;
        send(&mut ws, r#"42["left",{"iceId":"other"}]"#).await;
        invite(&mut ws, "not-this", vec![4, 8, 1]).await;
        invite(&mut ws, "one", vec![8, 9]).await;
        for (outer, inner) in [
            (json!({"ice_id":ICE}), json!({"ice_id":"stale"})),
            (json!({"ice_id":ICE,"iceId":"stale"}), json!({})),
            (json!({"client_id":"peer"}), json!({"client_id":"stale"})),
            (
                json!({"app_control_id":"one","ice_id":""}),
                json!({"app_control_id":"stale"}),
            ),
            (
                json!({"client_id":"peer"}),
                json!({"client_id":"stale","iceId":ICE}),
            ),
            (
                json!({"app_control_id":"one"}),
                json!({"app_control_id":"stale","ice_id":ICE}),
            ),
        ] {
            let mut routing = outer;
            routing["data"] = inner;
            for name in ["released", "left", "soac"] {
                send(&mut ws, &format!("42{}", json!([name, routing]))).await;
            }
        }
        let offer = json!(["soac",{"client_id":"peer","data":{"type":"offer","ice_id":ICE,
            "app_control_id":"one","sdp":format!("a=x-uu-transport-cert:ZGVy\r\n{SDP}")}}]);
        send(&mut ws, &format!("42{offer}")).await;
        send(&mut ws, r#"42["leave",{"ice_id":""}]"#).await;
    })
    .await
    .unwrap();
    assert_eq!(s.ice(), &json!({"iceServers":[],"force_relay":false}));
    let description = s.recv_description().await.unwrap();
    assert_eq!(description.sdp, SDP);
    assert_eq!(description.certificate, "ZGVy");
    assert_eq!(s.monitor().await, Err(Error::Disconnected));
}

#[tokio::test]
async fn no_or_bad_attachment_does_not_authorize_a_mapping() {
    for (event, expected) in [
        (
            r#"42["be-controlled",{"app_data":{"_placeholder":true,"num":0}}]"#,
            Error::Protocol,
        ),
        (r#"42["left",{}]"#, Error::Disconnected),
        (r#"42["leave",{"iceId":""}]"#, Error::Disconnected),
    ] {
        let result = scripted(Role::Host, StatusCode::OK, move |mut ws, _| async move {
            next(&mut ws).await;
            send(&mut ws, event).await;
        })
        .await;
        assert_eq!(result.err(), Some(expected));
    }
}

#[tokio::test]
async fn binary_sdp_candidate_before_ack_and_terminal_release() {
    let mut signal = scripted(Role::Client, StatusCode::OK, |mut ws, _| async move {
        let control = control(&mut ws).await;
        let early = json!(["soac",{"client_id":"host","data":{"ice_id":ICE,"app_control_id":control,
            "type":"candidate","candidate":{"candidate":"candidate:first"}}}]);
        send(&mut ws, &format!("42{early}")).await;
        let ack = json!(["success",{"client_id":"host","ice_id":ICE,"app_control_id":control,
            "iceServers":[{"urls":"turn:127.0.0.1:3478"}],"force_relay":true}]);
        send(&mut ws, &format!("4311{ack}")).await;
        let body = json!(["soac",{"client_id":"host","data":{"ice_id":ICE,"app_control_id":control,
            "type":"answer","gzip_sdp":{"_placeholder":true,"num":0}}}]);
        send(&mut ws, &format!("451-{body}")).await;
        let mut compressed = GzEncoder::new(vec![4], Compression::fast());
        write!(compressed, "a=x-uu-transport-cert:ZGVy\r\n{SDP}").unwrap();
        ws.send(Message::binary(compressed.finish().unwrap()))
            .await
            .unwrap();
        send(&mut ws, r#"42["released",{"ice_id":"test-ice"}]"#).await;
    })
    .await
    .unwrap();
    assert_eq!(signal.ice()["force_relay"], true);
    let mut candidates = signal.take_candidates().unwrap();
    assert_eq!(candidates.recv().await.as_deref(), Some("first"));
    let Description { sdp, certificate } = signal.recv_description().await.unwrap();
    assert_eq!((sdp.as_str(), certificate.as_str()), (SDP, "ZGVy"));
    assert_eq!(signal.monitor().await, Err(Error::Released));
}

#[tokio::test]
async fn room_expiry_remains_observable_if_setup_closes_before_monitoring() {
    let mut signal = scripted(Role::Host, StatusCode::OK, |mut ws, _| async move {
        next(&mut ws).await;
        invite(&mut ws, "one", vec![8, 9]).await;
        send(&mut ws, r#"42["expired",{}]"#).await;
        // Ensure the background signaling task has consumed the revocation.
        let _ = ws.next().await;
    })
    .await
    .unwrap();
    signal.close().await;
    assert_eq!(signal.monitor().await, Err(Error::LoginRequired));
}

#[tokio::test]
async fn control_denials_and_room_expiry_are_distinct() {
    for event in [
        r#"42["expired",{}]"#,
        r#"44{"code":1120}"#,
        r#"4311["fail",{"code":1120}]"#,
    ] {
        let result = scripted(Role::Host, StatusCode::OK, move |mut ws, _| async move {
            next(&mut ws).await;
            send(&mut ws, event).await;
        })
        .await;
        assert_eq!(result.err(), Some(Error::LoginRequired));
    }
    for (code, expected) in [(1120, Error::LoginRequired), (900005, Error::Denied)] {
        let result = scripted(Role::Client, StatusCode::OK, move |mut ws, _| async move {
            control(&mut ws).await;
            send(
                &mut ws,
                &format!(
                    "4311{}",
                    json!(["fail",{"code":code,"msg":"synthetic-private"}])
                ),
            )
            .await;
        })
        .await;
        assert_eq!(result.err(), Some(expected));
    }
    let result = scripted(Role::Host, StatusCode::UNAUTHORIZED, |_, _| async {
        panic!("upgrade not rejected")
    })
    .await;
    assert_eq!(result.err(), Some(Error::RoomExpired));
    let r = ticket(Role::Client, "wss://192.0.2.1:1234".into());
    assert_eq!(
        Signal::connect_room(r, None, true, || {}).await.err(),
        Some(Error::InvalidTicket)
    );
}
