//! 出口一侧的 Cloudflare 连接器：启动参数、就绪判断、令牌无效和回收。

use crate::stage::{Run, Stage, connector, guard, is_alive};
use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use wataru_base::clock::within;
use wataru_config::RouteState;
use wataru_transports::cloudflare::{Connector, check_connector, connector::edge_ready};

/// 产品等待 `/ready` 的期限。
const READY_LIMIT: Duration = Duration::from_millis(1500);

/// 连接器的指标端口，`/ready` 按 `ready` 应答。
async fn metrics(ready: Arc<AtomicBool>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let ready = ready.load(SeqCst);
            tokio::spawn(async move {
                let _ = stream.read(&mut [0; 256]).await;
                let status = if ready { "200 OK" } else { "503 Service Unavailable" };
                let _ = stream.write_all(format!("HTTP/1.1 {status}\r\n\r\n").as_bytes()).await;
            });
        }
    });
    port
}

#[tokio::test]
async fn a_connector_is_ready_only_while_the_edge_accepts_it() {
    let stage = Stage::new();
    let cloudflared = stage.cloudflared("cloudflared", "");
    let (home, token) = (stage.path("Connector"), stage.path("connector token"));
    let mut run = Run::new(vec![connector(&cloudflared.path, &home, &token)], guard());
    let mut component = cloudflared.started().await;
    let expected = [
        "tunnel",
        "--config",
        "connector.yml",
        "--no-autoupdate",
        "--metrics",
        "127.0.0.1:0",
        "--grace-period",
        "1s",
        "run",
        "--token-file",
        &token,
    ];
    assert_eq!(component.args(), expected);
    let env = [("HOME", home.as_str()), ("LANG", "en_US.UTF-8"), ("PATH", "/usr/bin:/bin")];
    assert!(component.env().iter().map(|(name, value)| (name.as_str(), value.as_str())).eq(env));
    assert_eq!(fs::read_to_string(format!("{home}/connector.yml")).unwrap(), "{}\n", "不读取用户自己的隧道配置");

    let edge = Arc::new(AtomicBool::new(false));
    let port = metrics(edge.clone()).await;
    component.warn("INF Starting tunnel tunnelID=0-1").await;
    let states = run.until(|states| states[0].code.is_some()).await;
    assert_eq!((states[0].state, states[0].code.as_deref()), (RouteState::Starting, Some("ERR_CLOUDFLARE_EDGE")));
    component.warn(&format!("INF Starting metrics server on 127.0.0.1:{port}/metrics")).await;
    edge.store(true, SeqCst);
    let states = run.until(|states| states[0].state == RouteState::Ready).await;
    // 指标端口不是可以拨号的线路端点。
    assert_eq!((&states[0].code, states[0].dial_port, &states[0].access), (&None, None, &None));
    edge.store(false, SeqCst);
    run.until(|states| states[0].state == RouteState::Starting).await;
    component.warn("ERR Register tunnel error from server side error=\"Unauthorized: Tunnel not found\"").await;
    run.until(|states| states[0].code.as_deref() == Some("ERR_CLOUDFLARE_REFUSED")).await;
    edge.store(true, SeqCst);
    let states = run.until(|states| states[0].state == RouteState::Ready).await;
    assert_eq!((states[0].component_generation, &states[0].code), (1, &None), "恢复不需要重启");

    let processes = [component.pid(), component.parent()];
    run.pool.stop().await.unwrap();
    assert!(!processes.into_iter().any(is_alive));
}

#[tokio::test]
async fn an_invalid_token_is_not_retried() {
    let stage = Stage::new();
    let cloudflared = stage.cloudflared("cloudflared", "");
    let mut run = Run::eager(vec![connector(&cloudflared.path, &stage.path("Connector"), "/token")], guard());
    let mut component = cloudflared.started().await;
    component.warn("Provided Tunnel token is not valid.").await;
    component.exit(1).await;
    let states = run.until(|states| states[0].state == RouteState::Failed).await;
    assert_eq!(states[0].code.as_deref(), Some("ERR_CLOUDFLARE_TOKEN"));
    // 其他退出照常退避重启。
    run.pool.stop().await.unwrap();
    let mut run = Run::eager(vec![connector(&cloudflared.path, &stage.path("Connector"), "/token")], guard());
    cloudflared.started().await.exit(1).await;
    let _second = cloudflared.started().await;
    let states = run.until(|states| states[0].component_generation == 2).await;
    assert_eq!(states[0].state, RouteState::Starting);
    run.pool.stop().await.unwrap();
}

#[tokio::test]
async fn the_check_needs_a_readable_token_file() {
    let stage = Stage::new();
    let helper = stage.cloudflared("cloudflared", "").path;
    let token = stage.path("token");
    let config = |token_file: &str| Connector {
        helper: helper.clone(),
        state_dir: stage.path("Connector"),
        token_file: token_file.to_owned(),
    };
    for (file, content) in [(token.as_str(), None), (&token, Some("")), ("relative", None), ("/", None)] {
        if let Some(content) = content {
            fs::write(file, content).unwrap();
        }
        let fault = check_connector(&config(file)).await.unwrap_err();
        assert_eq!((fault.code(), fault.field.as_deref()), ("ERR_CONFIG", Some("connectorToken")), "{file}");
    }
    fs::write(&token, "synthetic").unwrap();
    check_connector(&config(&token)).await.unwrap();
    let broken = Connector { helper: "/bin/false".into(), ..config(&token) };
    assert_eq!(check_connector(&broken).await.unwrap_err().code(), "ERR_CLOUDFLARE_HELPER");
}

async fn asked(reply: Option<&'static str>) -> Option<bool> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let answer = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            assert!(stream.read_buf(&mut request).await.unwrap() > 0);
        }
        assert!(request.starts_with(b"GET /ready HTTP/1.1\r\n"));
        match reply {
            Some(reply) => stream.write_all(reply.as_bytes()).await.unwrap(),
            None => std::future::pending().await,
        }
        stream
    };
    tokio::join!(edge_ready(port), async { within(READY_LIMIT * 2, answer).await }).0
}

#[tokio::test]
async fn readiness_is_unknown_unless_the_connector_says_so() {
    assert_eq!(asked(Some("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")).await, Some(true));
    assert_eq!(asked(Some("HTTP/1.1 503 Service Unavailable\r\n\r\n")).await, Some(false));
    assert_eq!(asked(Some("HTTP/1.1 500 Internal Server Error\r\n\r\n")).await, None);
    assert_eq!(asked(Some("HTTP/1.1")).await, None);
    let unused = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
    assert_eq!(edge_ready(unused).await, None);
}

#[tokio::test(start_paused = true)]
async fn a_silent_connector_does_not_hold_up_the_answer() {
    let started = tokio::time::Instant::now();
    assert_eq!(asked(None).await, None);
    assert!(started.elapsed() >= READY_LIMIT);
}
