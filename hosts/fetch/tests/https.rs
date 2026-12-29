//! 规则下载经过真实 TLS 的本机站点。

use rustls::{
    ServerConfig,
    crypto::aws_lc_rs::default_provider,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
};
use std::{
    collections::HashMap,
    future::pending,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Notify, Semaphore},
};
use tokio_rustls::TlsAcceptor;
use url::Url;
use wataru_base::{Abort, Fault, Result, Target, clock::Tick};
use wataru_fetch::{Https, Route};
use wataru_policy::{Fetch, Reply};
use wataru_tls::Trust;

/// 按路径给出固定应答的站点，记录每条连接上的请求。
///
/// 首条连接收到 `/stalled` 之后不应答，等到放行 `leave` 才断开。
struct Site {
    port: u16,
    connections: Arc<Mutex<Vec<Vec<String>>>>,
    leave: Arc<Notify>,
}

impl Site {
    async fn start(answers: &[(&'static str, String)]) -> Self {
        let certificate =
            CertificateDer::from_pem_slice(include_bytes!("../../../core/test/fixtures/tls-server.pem")).unwrap();
        let key =
            PrivateKeyDer::from_pem_slice(include_bytes!("../../../core/test/fixtures/tls-server-key.pem")).unwrap();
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
        let leave = Arc::new(Notify::new());
        let (log, leaving) = (connections.clone(), leave.clone());
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let Ok(mut stream) = acceptor.accept(stream).await else { continue };
                let (answers, log, leaving) = (answers.clone(), log.clone(), leaving.clone());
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
                        if index == 0 && path == "/stalled" {
                            return leaving.notified().await;
                        }
                        if path == "/delayed" {
                            leaving.notified().await;
                        }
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
        Self { port, connections, leave }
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

fn trust() -> Trust {
    Trust::from_pem(include_bytes!("../../../core/test/fixtures/tls-ca.pem"))
}

fn client() -> Https {
    Https::with_trust(&trust())
}

async fn get<R: Route>(client: &Https<R>, url: &str) -> Result<Reply> {
    let signal = Abort::new();
    let headers = [("Accept", "application/octet-stream"), ("Range", "bytes=0-3")];
    let limit = Duration::from_secs(10);
    tokio::time::timeout(limit, client.get(url, &headers, &signal, Tick::now() + limit)).await.expect("等待超时")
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
    assert!(request.contains("\r\nUser-Agent: Wataru\r\n") && request.contains("\r\nRange: bytes=0-3\r\n"));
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
async fn a_malformed_response_on_a_reused_connection_is_not_retried() {
    let site = Site::start(&[
        ("/first", "HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n1".into()),
        ("/invalid", "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 1\r\n\r\n2".into()),
    ])
    .await;
    let client = client();
    assert_eq!(get(&client, &site.url("/first")).await.unwrap().body, b"1");
    let fault = get(&client, &site.url("/invalid")).await.err().unwrap();
    assert_eq!(fault.code(), "HPE_UNEXPECTED_CONTENT_LENGTH");
    assert_eq!(site.paths(), [["/first", "/invalid"]]);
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

/// 空闲连接停顿一阵才断开，新的线路接通得也慢。两条连接各自计时，不能合用一个期限。
#[tokio::test]
async fn a_stalled_idle_connection_leaves_the_next_its_full_limit() {
    let ok = |body: &str| format!("HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n{body}");
    let site = Site::start(&[("/first", ok("1")), ("/stalled", ok("2"))]).await;
    let route = Detour::with_permits(Some(site.port), 1);
    let client = Https::via(route.clone(), &trust());
    assert_eq!(get(&client, "https://localhost/first").await.unwrap().body, b"1");
    let signal = Abort::new();
    let deadline = Tick::now() + Duration::from_secs(150);
    let requesting = client.get("https://localhost/stalled", &[], &signal, deadline);
    let delaying = async {
        until(|| site.paths()[0].len() == 2).await;
        skip(Duration::from_secs(7)).await;
        site.leave.notify_one();
        until(|| route.opened.load(Ordering::SeqCst) == 2).await;
        skip(Duration::from_secs(7)).await;
        route.permits.add_permits(1);
    };
    let (reply, ()) = tokio::join!(requesting, delaying);
    assert_eq!(reply.unwrap().body, b"2");
    assert_eq!(site.paths(), [vec!["/first", "/stalled"], vec!["/stalled"]]);
}

async fn no_fresh_connection_after_expiry(path: &str) {
    let ok = "HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n1";
    let redirect = "HTTP/1.1 302 Found\r\nLocation: /first\r\nContent-Length: 0\r\n\r\n";
    let limit = Duration::from_secs(5);
    let site = Site::start(&[("/first", ok.into()), ("/stalled", ok.into()), ("/delayed", redirect.into())]).await;
    let route = Detour::with_permits(Some(site.port), 2);
    let client = Https::via(route.clone(), &trust());
    assert_eq!(get(&client, "https://localhost/first").await.unwrap().body, b"1");
    let signal = Abort::new();
    let url = format!("https://localhost{path}");
    let request = client.get(&url, &[], &signal, Tick::now() + limit);
    let delay = async {
        until(|| site.paths()[0].len() == 2).await;
        skip(limit).await;
        site.leave.notify_one();
    };
    let (reply, ()) = tokio::join!(request, delay);
    assert_eq!(route.opened.load(Ordering::SeqCst), 1);
    assert_eq!(reply.err().unwrap().code(), "ETIMEDOUT");
    assert_eq!(site.paths(), [vec!["/first", path]]);
}

#[tokio::test]
async fn the_update_deadline_prevents_a_fresh_connection_after_failed_reuse() {
    no_fresh_connection_after_expiry("/stalled").await;
}

#[tokio::test]
async fn the_update_deadline_prevents_a_fresh_connection_after_a_redirect() {
    no_fresh_connection_after_expiry("/delayed").await;
}

async fn until(condition: impl Fn() -> bool) {
    while !condition() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// 让时间跳过一段。只在双方都在等待时使用，数据在途时跳过会变成另一种超时。
async fn skip(span: Duration) {
    tokio::time::pause();
    tokio::time::advance(span).await;
    tokio::time::resume();
}

#[tokio::test]
async fn only_the_given_trust_is_accepted() {
    let site = Site::start(&[]).await;
    let fault = get(&Https::default(), &site.url("/")).await.err().unwrap();
    assert_ne!(fault.code(), "ECONNRESET");
    assert!(site.paths().iter().all(Vec::is_empty));
}

#[tokio::test]
async fn a_failed_reply_is_reported_without_waiting_for_its_body() {
    let site = Site::start(&[
        ("/missing", "HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\n\r\nabc".into()),
        ("/ok", "HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n1".into()),
    ])
    .await;
    let client = client();
    let reply = get(&client, &site.url("/missing")).await.unwrap();
    assert_eq!((reply.status, reply.body), (404, vec![]));
    // 正文没有读完的连接不能再用。
    assert_eq!(get(&client, &site.url("/ok")).await.unwrap().body, b"1");
    assert_eq!(site.paths(), [["/missing"], ["/ok"]]);
}

/// 只允许访问 `localhost` 上 `/closed` 以外的地址，不论端口都接到 `port`；没有给出时一直接不通。
#[derive(Clone)]
struct Detour {
    port: Option<u16>,
    /// 开始接通的次数。
    opened: Arc<AtomicUsize>,
    /// 每接通一次用掉一个。
    permits: Arc<Semaphore>,
}

impl Detour {
    fn new(port: Option<u16>) -> Https<Self> {
        Https::via(Self::with_permits(port, 100), &trust())
    }

    fn with_permits(port: Option<u16>, permits: usize) -> Self {
        Self { port, opened: Arc::default(), permits: Arc::new(Semaphore::new(permits)) }
    }
}

impl Route for Detour {
    fn check(&self, url: &Url) -> Result<()> {
        let allowed = url.host_str() == Some("localhost") && url.path() != "/closed";
        if allowed { Ok(()) } else { Err(Fault::plain("不允许的地址")) }
    }

    async fn open(&self, _: &Target, _: &Abort, deadline: Tick) -> Result<TcpStream> {
        self.opened.fetch_add(1, Ordering::SeqCst);
        self.permits.acquire().await.unwrap().forget();
        if Tick::now() >= deadline {
            return Err(self.timed_out());
        }
        match self.port {
            Some(port) => Ok(TcpStream::connect(("127.0.0.1", port)).await?),
            None => pending().await,
        }
    }

    fn timed_out(&self) -> Fault {
        Fault::plain("线路没有接通")
    }
}

#[tokio::test]
async fn a_route_approves_every_hop_and_connects_it() {
    let to = |location: &str| format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n");
    let site = Site::start(&[
        ("/start", to("https://localhost:8443/target")),
        ("/target", "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".into()),
        ("/inside", to("/closed")),
        ("/outside", to("https://127.0.0.1/target")),
    ])
    .await;
    let client = Detour::new(Some(site.port));
    let reply = get(&client, "https://localhost/start").await.unwrap();
    assert_eq!((reply.body, &*reply.final_url), (b"ok".to_vec(), "https://localhost:8443/target"));
    for path in ["/closed", "/inside", "/outside"] {
        let fault = get(&client, &format!("https://localhost{path}")).await.err().unwrap();
        assert_eq!(fault, Fault::plain("不允许的地址"), "{path}");
    }
    assert_eq!(site.paths(), [["/start"], ["/target"], ["/inside"], ["/outside"]]);
}

#[tokio::test(start_paused = true)]
async fn a_route_names_the_failure_when_it_never_connects() {
    let client = Detour::new(None);
    let started = Tick::now();
    let deadline = started + Duration::from_secs(150);
    let fault = client.get("https://localhost/", &[], &Abort::new(), deadline).await.err().unwrap();
    assert_eq!((fault, started.elapsed()), (Fault::plain("线路没有接通"), Duration::from_secs(10)));
}

#[tokio::test]
async fn the_caller_can_stop_a_download_by_its_size() {
    let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nabcd\r\n4\r\nefgh\r\n0\r\n\r\n";
    let site = Site::start(&[("/", chunked.into())]).await;
    let client = client();
    for (limit, expected) in [(8, Ok(b"abcdefgh".to_vec())), (7, Err(Fault::plain("过大")))] {
        let mut size = 0;
        let admit = |part| {
            size += part;
            if size > limit { Err(Fault::plain("过大")) } else { Ok(()) }
        };
        let deadline = Tick::now() + Duration::from_secs(150);
        let reply = client.get_admitted(&site.url("/"), &[], &Abort::new(), deadline, admit).await;
        assert_eq!(reply.map(|reply| reply.body), expected);
    }
}
