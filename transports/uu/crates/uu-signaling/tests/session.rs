mod support;

use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::{net::Ipv4Addr, time::Duration};
use support::{Fixture, Socket};
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle, time::timeout};
use tokio_tungstenite::{
    accept_async,
    tungstenite::{
        Message,
        protocol::{CloseFrame, frame::coding::CloseCode},
    },
};
use uu_identity::Room;
use uu_signaling::{Error, Signal};

fn ticket(endpoint: String) -> Room {
    Room {
        signaling_list: vec![endpoint],
        token: "mock-ticket".into(),
        ws_connect_timeout_ms: 3000,
    }
}

#[tokio::test]
async fn no_plain_ws_untrusted_ca_or_wrong_wss_name_even_with_a_ticket() {
    let temp = tempfile::tempdir().unwrap();
    let fixture = Fixture::bind(temp.path()).await.unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        for _ in 0..2 {
            let (socket, _) = listener.accept().await.unwrap();
            assert!(fixture.tls.accept(socket).await.is_err());
        }
    });
    for (name, ca) in [
        ("127.0.0.1", None),
        ("localhost", Some(fixture.ca.as_path())),
    ] {
        let room = ticket(format!("wss://{name}:{}", addr.port()));
        assert!(matches!(
            Signal::connect_room(room, ca, false, || {}).await,
            Err(Error::Tls)
        ));
    }
    task.await.unwrap();
    assert!(matches!(
        Signal::connect_room(ticket("ws://localhost:1".into()), None, false, || {}).await,
        Err(Error::InvalidTicket)
    ));
}

#[tokio::test]
async fn upgrade_redirect_does_not_send_the_grant_to_another_listener() {
    use tokio_tungstenite::tungstenite::{
        handshake::server::{Request, Response},
        http::{StatusCode, header::LOCATION},
    };
    let temp = tempfile::tempdir().unwrap();
    let fixture = Fixture::bind(temp.path()).await.unwrap();
    let entry = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let other = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let target = format!("wss://{}/", other.local_addr().unwrap());
    let grant = ticket(format!("wss://{}/", entry.local_addr().unwrap()));
    let task = tokio::spawn(async move {
        let (tcp, _) = entry.accept().await.unwrap();
        let tls = fixture.tls.accept(tcp).await.unwrap();
        let result = tokio_tungstenite::accept_hdr_async(tls, |_: &Request, _: Response| {
            Err(tokio_tungstenite::tungstenite::http::Response::builder()
                .status(StatusCode::TEMPORARY_REDIRECT)
                .header(LOCATION, target)
                .body(None)
                .unwrap())
        })
        .await;
        assert!(result.is_err());
    });
    tokio::select! {
        biased;
        _ = other.accept() => panic!("redirect followed"),
        result = Signal::connect_room(grant,Some(&fixture.ca),true,||{}) => assert!(matches!(result,Err(Error::Protocol))),
    }
    task.await.unwrap();
}

async fn scripted<F, Fut>(scenario: F, window_ms: u32) -> (Signal, JoinHandle<()>)
where
    F: FnOnce(Socket) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send,
{
    let temp = tempfile::tempdir().unwrap();
    let fixture = Fixture::bind(temp.path()).await.unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let ticket = ticket(format!("wss://{}/", listener.local_addr().unwrap()));
    let task = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let tls = fixture.tls.accept(tcp).await.unwrap();
        let mut ws = accept_async(tls).await.unwrap();
        let open = json!({"sid":"script","pingInterval":window_ms / 2,"pingTimeout":window_ms / 2});
        ws.send(Message::text(format!("0{open}"))).await.unwrap();
        assert_eq!(ws.next().await.unwrap().unwrap(), Message::text("40"));
        ws.send(Message::text("40")).await.unwrap();
        assert_eq!(
            ws.next().await.unwrap().unwrap(),
            Message::text(r#"4211["room_info"]"#)
        );
        ws.send(Message::text(r#"451-["be-controlled",{"ice_id":"pair","client_id":"mac","app_control_id":"ctl","iceServers":[],"app_data":{"_placeholder":true,"num":0}}]"#)).await.unwrap();
        ws.send(Message::binary(vec![8, 9])).await.unwrap();
        scenario(ws).await;
    });
    (
        Signal::connect_room(ticket, Some(&fixture.ca), true, || {})
            .await
            .unwrap(),
        task,
    )
}

#[tokio::test]
async fn heartbeat_runs_without_polling_ignores_stale_releases_but_obeys_expiry() {
    let (done, heartbeat) = oneshot::channel();
    let (mut signal, task) = scripted(
        move |mut ws| async move {
            ws.send(Message::text(r#"42["released",{"ice_id":"old"}]"#))
                .await
                .unwrap();
            ws.send(Message::text(
                r#"42["soac",{"ice_id":"old","data":{"sdp":"stale","certificate":"old"}}]"#,
            ))
            .await
            .unwrap();
            ws.send(Message::text("2test")).await.unwrap();
            assert_eq!(ws.next().await.unwrap().unwrap(), Message::text("3test"));
            done.send(()).unwrap();
            ws.send(Message::text(r#"42["expired",{"reason":"test-secret"}]"#))
                .await
                .unwrap();
        },
        5000,
    )
    .await;
    timeout(Duration::from_secs(2), heartbeat)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(signal.recv_description().await, Err(e) if e.requires_login() && !e.disconnected())
    );
    let err = signal.monitor().await.unwrap_err();
    assert!(!format!("{err} {err:?}").contains("test-secret"));
    task.await.unwrap();
}

#[tokio::test]
async fn heartbeat_timeout_is_not_postponed_by_unrelated_messages() {
    let (mut signal, task) = scripted(
        |mut ws| async move {
            let mut tick = tokio::time::interval(Duration::from_millis(50));
            loop {
                tick.tick().await;
                if ws
                    .send(Message::text(r#"42["left",{"ice_id":"old"}]"#))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        },
        500,
    )
    .await;
    let err = timeout(Duration::from_secs(3), signal.monitor())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(err, Error::Timeout);
    assert!(err.disconnected());
    timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn server_closure_classifies_revocation_separately_from_link_loss() {
    for (code, expected) in [
        (CloseCode::Policy, Error::Denied),
        (CloseCode::Restart, Error::Disconnected),
        (CloseCode::Normal, Error::Released),
    ] {
        let (mut signal, task) = scripted(
            move |mut ws| async move {
                ws.close(Some(CloseFrame {
                    code,
                    reason: "test-secret".into(),
                }))
                .await
                .unwrap();
            },
            5000,
        )
        .await;
        let error = signal.monitor().await.unwrap_err();
        assert_eq!(error, expected);
        assert_eq!(error.disconnected(), code == CloseCode::Restart);
        assert!(!format!("{error} {error:?}").contains("test-secret"));
        task.await.unwrap();
    }
}

#[tokio::test]
async fn cancelling_pair_wait_releases_the_websocket() {
    let temp = tempfile::tempdir().unwrap();
    let fixture = Fixture::bind(temp.path()).await.unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let ticket = ticket(format!("wss://{}/", listener.local_addr().unwrap()));
    let ca = fixture.ca.clone();
    let waiting =
        tokio::spawn(async move { Signal::connect_room(ticket, Some(&ca), true, || {}).await });
    timeout(Duration::from_secs(5), async {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(fixture.tls.accept(tcp).await.unwrap())
            .await
            .unwrap();
        ws.send(Message::text(
            r#"0{"sid":"waiting","pingInterval":5000,"pingTimeout":5000}"#,
        ))
        .await
        .unwrap();
        assert_eq!(ws.next().await.unwrap().unwrap(), Message::text("40"));
        ws.send(Message::text("40")).await.unwrap();
        assert_eq!(
            ws.next().await.unwrap().unwrap(),
            Message::text(r#"4211["room_info"]"#)
        );
        ws.send(Message::text("2")).await.unwrap();
        assert_eq!(ws.next().await.unwrap().unwrap(), Message::text("3"));
        waiting.abort();
        assert!(matches!(waiting.await, Err(e) if e.is_cancelled()));
        assert!(matches!(
            ws.next().await,
            Some(Err(_)) | None | Some(Ok(Message::Close(_)))
        ));
    })
    .await
    .unwrap();
}
