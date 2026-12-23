use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
};
use uu_identity::{Error, Provider, Role, State};

#[tokio::test]
async fn login_expiration_reauthorization_and_opaque_device_ids() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("id.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let provider = Provider::new(path, "example".into());
    let task = tokio::spawn(async move {
        for (action, response) in [
            ("status", r#"{"code":0,"data":{"state":"login_required"}}"#),
            ("room", r#"{"code":1120,"data":{}}"#),
            (
                "login",
                r#"{"code":0,"data":{"state":"authorized","secret":"test-value"}}"#,
            ),
            (
                "devices",
                r#"{"code":0,"data":[{"id":"a/b","online":false,"secret":"test-value"}]}"#,
            ),
            (
                "room",
                r#"{"code":0,"data":{"token":"opaque","signaling_server":"wss://localhost","ice":{}}}"#,
            ),
            ("status", r#"{"code":0,"data":{"state":"expired"}}"#),
            ("login", r#"{"code":0,"data":{"state":"authorized"}}"#),
        ] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(&mut socket)
                .read_line(&mut line)
                .await
                .unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["profile"], "example");
            assert_eq!(request["action"], action);
            if action == "room" {
                assert_eq!(request["role"], "client");
                assert_eq!(request["device"], "a/b");
            }
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.write_all(b"\n").await.unwrap();
        }
    });
    assert_eq!(provider.status().await.unwrap().state, State::LoginRequired);
    let result = provider.room(Role::Client, Some("a/b")).await;
    assert!(matches!(result, Err(e) if e.requires_login()));
    let status = provider.login().await.unwrap();
    assert_eq!(
        serde_json::to_string(&status).unwrap(),
        r#"{"state":"authorized"}"#
    );
    let devices = provider.devices().await.unwrap();
    assert_eq!(
        serde_json::to_string(&devices).unwrap(),
        r#"[{"id":"a/b","online":false}]"#
    );
    let ticket = provider.room(Role::Client, Some("a/b")).await.unwrap();
    assert_eq!(ticket.token, "opaque");
    assert_eq!(provider.status().await.unwrap().state, State::Expired);
    assert_eq!(provider.login().await.unwrap().state, State::Authorized);
    task.await.unwrap();
}

#[tokio::test]
async fn denied_and_incomplete_replies_are_not_echoed_or_replayed() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("id.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let provider = Provider::new(path, "example".into());
    let task = tokio::spawn(async move {
        for response in [
            "{\"code\":403,\"msg\":\"test-secret\"}\n",
            "{\"code\":0,\"data\":{\"token\":\"test-secret\"}}\n",
            "{\"code\":0,\"data\":{\"state\":\"authorized\"}}",
        ] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(&mut socket)
                .read_line(&mut line)
                .await
                .unwrap();
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let error = provider.login().await.unwrap_err();
    assert_eq!(error, Error::Denied);
    assert!(!format!("{error} {error:?}").contains("test-secret"));
    let room = provider.room(Role::Host, None).await;
    assert!(matches!(room, Err(Error::InvalidResponse)));
    assert_eq!(provider.status().await.unwrap_err(), Error::InvalidResponse);
    task.await.unwrap();
    assert_eq!(provider.status().await.unwrap_err(), Error::Unavailable);
    let result = provider.room(Role::Client, None).await;
    assert!(matches!(result, Err(Error::InvalidRequest)));
}

#[tokio::test]
async fn an_unanswered_request_times_out_and_releases_the_socket() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("id.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let provider = Provider::new(path, "example".into());
    let request = tokio::spawn(async move { provider.status().await });
    let (stream, _) = listener.accept().await.unwrap();
    let mut socket = BufReader::new(stream);
    let mut line = String::new();
    socket.read_line(&mut line).await.unwrap();
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(16)).await;
    assert_eq!(request.await.unwrap(), Err(Error::Timeout));
    tokio::time::resume();
    assert_eq!(socket.read_line(&mut line).await.unwrap(), 0);
}
