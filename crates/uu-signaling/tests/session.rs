mod support;

use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::{net::Ipv4Addr, path::Path, time::Duration};
use support::{Fixture, Socket};
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle, time::timeout};
use tokio_tungstenite::{
    accept_async,
    tungstenite::{
        Message,
        protocol::{CloseFrame, frame::coding::CloseCode},
    },
};
use uu_identity::{Provider, Role, State, Ticket};
use uu_signaling::{Description, Error, Signal};

fn description(sdp: &str) -> Description {
    Description {
        sdp: sdp.into(),
        certificate: "session-certificate".into(),
    }
}

async fn pair(host: Ticket, client: Ticket, ca: &Path) -> (Signal, Signal) {
    timeout(Duration::from_secs(8), async {
        tokio::try_join!(
            Signal::connect(host, Some(ca)),
            Signal::connect(client, Some(ca))
        )
    })
    .await
    .unwrap()
    .unwrap()
}

#[tokio::test]
async fn authorize_pair_exchange_release_and_rejoin_with_fresh_grants() {
    let temp = tempfile::tempdir().unwrap();
    let ice = json!({"iceServers":[{"urls":"turn:127.0.0.1:1234"}],"force_relay":true});
    let fixture = Fixture::bind(temp.path(), ice.clone()).await.unwrap();
    let ca = fixture.ca.clone();
    let host = Provider::new(fixture.socket.clone(), "host".into());
    let client = Provider::new(fixture.socket.clone(), "client".into());
    let serving = tokio::spawn(fixture.run());
    assert_eq!(host.status().await.unwrap().state, State::LoginRequired);
    assert!(matches!(client.room(Role::Client, Some("host")).await, Err(e) if e.requires_login()));
    assert_eq!(client.login().await.unwrap().state, State::Authorized);
    assert_eq!(host.login().await.unwrap().state, State::Authorized);
    assert_eq!(client.devices().await.unwrap()[0].id, "host");
    assert!(matches!(
        client.room(Role::Client, Some("other")).await,
        Err(uu_identity::Error::Denied)
    ));
    let grant = host.room(Role::Host, None).await.unwrap();
    let retry = Ticket {
        token: grant.token.clone(),
        signaling_server: grant.signaling_server.clone(),
        ice: grant.ice.clone(),
    };
    assert_eq!(grant.ice, ice);
    let (mut h, mut c) = pair(
        grant,
        client.room(Role::Client, Some("host")).await.unwrap(),
        &ca,
    )
    .await;
    assert!(client.devices().await.unwrap()[0].online);
    assert!(matches!(Signal::connect(retry,Some(&ca)).await, Err(e) if e.requires_login()));
    c.send_description(description("offer")).await.unwrap();
    assert_eq!(h.recv_description().await.unwrap().sdp, "offer");
    h.send_description(description("answer")).await.unwrap();
    let received = c.recv_description().await.unwrap();
    assert_eq!(received.sdp, "answer");
    assert_eq!(received.certificate, "session-certificate");
    assert_eq!(
        c.send_description(description("duplicate")).await,
        Err(Error::Protocol)
    );
    h.close().await;
    assert_eq!(
        timeout(Duration::from_secs(3), c.monitor()).await.unwrap(),
        Err(Error::Released)
    );
    c.close().await;
    let (mut h, mut c) = pair(
        host.room(Role::Host, None).await.unwrap(),
        client.room(Role::Client, Some("host")).await.unwrap(),
        &ca,
    )
    .await;
    c.close().await;
    assert!(matches!(
        timeout(Duration::from_secs(3), h.recv_description())
            .await
            .unwrap(),
        Err(Error::Released)
    ));
    h.close().await;
    serving.abort();
    assert!(serving.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn no_plain_ws_untrusted_ca_or_wrong_wss_name_even_with_a_ticket() {
    let temp = tempfile::tempdir().unwrap();
    let fixture = Fixture::bind(temp.path(), json!({})).await.unwrap();
    let host = Provider::new(fixture.socket.clone(), "host".into());
    let ca = fixture.ca.clone();
    let serving = tokio::spawn(fixture.run());
    host.login().await.unwrap();
    let ticket = host.room(Role::Host, None).await.unwrap();
    let result = Signal::connect(ticket, None).await;
    assert!(matches!(result, Err(Error::Tls)));
    let mut ticket = host.room(Role::Host, None).await.unwrap();
    // Same trusted test certificate and server, but its SAN is only 127.0.0.1.
    ticket.signaling_server = ticket.signaling_server.replace("127.0.0.1", "localhost");
    let result = Signal::connect(ticket, Some(&ca)).await;
    assert!(matches!(result, Err(Error::Tls)));
    let mut ticket = host.room(Role::Host, None).await.unwrap();
    ticket.signaling_server = "ws://localhost:1/secret".into();
    let result = Signal::connect(ticket, None).await;
    assert!(matches!(result, Err(Error::InvalidTicket)));
    serving.abort();
    assert!(serving.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn upgrade_redirect_does_not_send_the_grant_to_another_listener() {
    use tokio_tungstenite::tungstenite::{
        handshake::server::{Request, Response},
        http::{StatusCode, header::LOCATION},
    };
    let temp = tempfile::tempdir().unwrap();
    let fixture = Fixture::bind(temp.path(), json!({})).await.unwrap();
    let entry = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let other = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let target = format!("wss://{}/", other.local_addr().unwrap());
    let grant = Ticket {
        signaling_server: format!("wss://{}/", entry.local_addr().unwrap()),
        token: "synthetic-ticket".into(),
        ice: json!({}),
    };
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
        result = Signal::connect(grant,Some(&fixture.ca)) => assert!(matches!(result,Err(Error::Protocol))),
    }
    task.await.unwrap();
}

async fn scripted<F, Fut>(scenario: F, window_ms: u32) -> (Signal, JoinHandle<()>)
where
    F: FnOnce(Socket) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send,
{
    let temp = tempfile::tempdir().unwrap();
    let fixture = Fixture::bind(temp.path(), json!({})).await.unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let ticket = Ticket {
        signaling_server: format!("wss://{}/", listener.local_addr().unwrap()),
        token: "mock-ticket".into(),
        ice: json!({}),
    };
    let task = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let tls = fixture.tls.accept(tcp).await.unwrap();
        let mut ws = accept_async(tls).await.unwrap();
        let open = json!({"sid":"script","pingInterval":window_ms / 2,"pingTimeout":window_ms / 2});
        ws.send(Message::text(format!("0{open}"))).await.unwrap();
        assert_eq!(ws.next().await.unwrap().unwrap(), Message::text("40"));
        ws.send(Message::text("40")).await.unwrap();
        ws.send(Message::text(r#"42["paired",{"session":"pair"}]"#))
            .await
            .unwrap();
        scenario(ws).await;
    });
    (
        Signal::connect(ticket, Some(&fixture.ca)).await.unwrap(),
        task,
    )
}

#[tokio::test]
async fn heartbeat_runs_without_polling_ignores_stale_releases_but_obeys_expiry() {
    let (done, heartbeat) = oneshot::channel();
    let (mut signal, task) = scripted(
        move |mut ws| async move {
            ws.send(Message::text(r#"42["released",{"session":"old"}]"#))
                .await
                .unwrap();
            ws.send(Message::text(
                r#"42["soac",{"session":"old","data":{"sdp":"stale","certificate":"old"}}]"#,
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
                    .send(Message::text(r#"42["left",{"session":"old"}]"#))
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
    let fixture = Fixture::bind(temp.path(), json!({})).await.unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let ticket = Ticket {
        signaling_server: format!("wss://{}/", listener.local_addr().unwrap()),
        token: "mock-ticket".into(),
        ice: json!({}),
    };
    let ca = fixture.ca.clone();
    let waiting = tokio::spawn(async move { Signal::connect(ticket, Some(&ca)).await });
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
