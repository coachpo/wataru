//! 规则下载经过真实 TLS 的本机站点。

use rustls::{
    ServerConfig,
    crypto::aws_lc_rs::default_provider,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use tokio_rustls::TlsAcceptor;
use twinferry_base::Abort;
use twinferry_fetch::Https;
use twinferry_policy::{Fetch, Reply};
use twinferry_tls::Trust;

/// 按路径给出固定应答的站点，记录每条连接上的请求。
struct Site {
    port: u16,
    connections: Arc<Mutex<Vec<Vec<String>>>>,
}

impl Site {
    async fn start(answers: &[(&'static str, String)]) -> Self {
        let certificate =
            CertificateDer::from_pem_slice(include_bytes!("../../../test/fixtures/tls-server.pem")).unwrap();
        let key = PrivateKeyDer::from_pem_slice(include_bytes!("../../../test/fixtures/tls-server-key.pem")).unwrap();
        let config = ServerConfig::builder_with_provider(Arc::new(default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate], key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let connections = Arc::new(Mutex::new(Vec::new()));
        let answers: Arc<HashMap<_, _>> = Arc::new(answers.iter().cloned().collect());
        let log = connections.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let Ok(mut stream) = acceptor.accept(stream).await else { continue };
                let (answers, log) = (answers.clone(), log.clone());
                let index = {
                    let mut log = log.lock().unwrap();
                    log.push(Vec::new());
                    log.len() - 1
                };
                tokio::spawn(async move {
                    loop {
                        let mut request = Vec::new();
                        while !request.ends_with(b"\r\n\r\n") {
                            let Ok(byte) = stream.read_u8().await else { return };
                            request.push(byte);
                        }
                        let request = String::from_utf8(request).unwrap();
                        let path = request.split(' ').nth(1).unwrap().to_owned();
                        log.lock().unwrap()[index].push(request);
                        let answer = &answers[path.as_str()];
                        stream.write_all(answer.as_bytes()).await.unwrap();
                        stream.flush().await.unwrap();
                        if answer.contains("close") {
                            let _ = stream.shutdown().await;
                            return;
                        }
                    }
                });
            }
        });
        Self { port, connections }
    }

    fn url(&self, path: &str) -> String {
        format!("https://localhost:{}{path}", self.port)
    }

    fn paths(&self) -> Vec<Vec<String>> {
        let connections = self.connections.lock().unwrap();
        let path = |request: &String| request.split(' ').nth(1).unwrap().to_owned();
        connections.iter().map(|requests| requests.iter().map(path).collect()).collect()
    }
}

fn client() -> Https {
    Https::with_trust(&Trust::from_pem(include_bytes!("../../../test/fixtures/tls-ca.pem")))
}

async fn get(client: &Https, url: &str) -> twinferry_base::Result<Reply> {
    let signal = Abort::new();
    let headers = [("Accept", "application/octet-stream"), ("Range", "bytes=0-3")];
    tokio::time::timeout(Duration::from_secs(10), client.get(url, &headers, &signal)).await.expect("等待超时")
}

#[tokio::test]
async fn ranges_reuse_one_connection() {
    let part = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/9\r\nContent-Length: 4\r\n\r\nabcd";
    let site = Site::start(&[("/file?x=1", part.into())]).await;
    let client = client();
    for _ in 0..3 {
        let reply = get(&client, &site.url("/file?x=1#ignored")).await.unwrap();
        assert_eq!((reply.status, reply.content_range.as_deref()), (206, Some("bytes 0-3/9")));
        assert_eq!(reply.body, b"abcd");
    }
    assert_eq!(site.paths(), [["/file?x=1", "/file?x=1", "/file?x=1"]]);
    let request = site.connections.lock().unwrap()[0][0].clone();
    assert!(request.contains(&format!("\r\nHost: localhost:{}\r\n", site.port)));
    assert!(request.contains("\r\nUser-Agent: TwinFerry\r\n") && request.contains("\r\nRange: bytes=0-3\r\n"));
}

#[tokio::test]
async fn redirects_stay_on_https_without_credentials() {
    let to = |location: &str| format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n");
    let site = Site::start(&[
        ("/relative", to("/target")),
        ("/plain", to("http://localhost/target")),
        ("/secret", to("https://user:pass@localhost/target")),
        ("/loop", to("/loop")),
        ("/target", "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".into()),
    ])
    .await;
    let reply = get(&client(), &site.url("/relative")).await.unwrap();
    assert_eq!((reply.body, reply.final_url), (b"ok".to_vec(), site.url("/target")));
    for path in ["/plain", "/secret", "/loop"] {
        let fault = get(&client(), &site.url(path)).await.err().unwrap();
        assert_eq!(fault.to_string(), "规则下载重定向无效");
    }
}

#[tokio::test]
async fn truncated_bodies_are_connection_failures() {
    let site = Site::start(&[
        ("/length", "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 9\r\n\r\nabc".into()),
        ("/chunked", "HTTP/1.1 200 OK\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n".into()),
        ("/until-close", "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nabc".into()),
        ("/head", "HTTP/1.1 200 OK\r\nConnection: close\r\n".into()),
    ])
    .await;
    for path in ["/length", "/chunked", "/head"] {
        assert_eq!(get(&client(), &site.url(path)).await.err().unwrap().code(), "ECONNRESET", "{path}");
    }
    assert_eq!(get(&client(), &site.url("/until-close")).await.unwrap().body, b"abc");
}

#[tokio::test]
async fn a_stale_idle_connection_is_replaced() {
    let site = Site::start(&[
        ("/kept", "HTTP/1.1 200 OK\r\nX-Then: close\r\nContent-Length: 1\r\n\r\n1".into()),
        ("/next", "HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n2".into()),
    ])
    .await;
    let client = client();
    // 站点应答后直接关闭，却没有在应答中说明。
    assert_eq!(get(&client, &site.url("/kept")).await.unwrap().body, b"1");
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(get(&client, &site.url("/next")).await.unwrap().body, b"2");
    assert_eq!(site.paths(), [vec!["/kept"], vec!["/next"]]);
}

#[tokio::test]
async fn only_the_given_trust_is_accepted() {
    let site = Site::start(&[]).await;
    let fault = get(&Https::default(), &site.url("/")).await.err().unwrap();
    assert_ne!(fault.code(), "ECONNRESET");
    assert!(site.paths().iter().all(Vec::is_empty));
}
