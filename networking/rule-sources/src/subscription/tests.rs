//! 下载经过真实 TLS 的回环网站。解析与拨号换成替身，地址和证书的校验与产品相同。

use super::*;
use crate::testing::{CA, LOCALHOST, OTHER_CA, Proxy, Site, Step, Tunnel, field, path, raw, reply};
use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

const SOURCE: &str = "https://feed.example/list?auth=hidden";
const PUBLIC: &str = "1.1.1.1";

/// 把核对过的地址接到测试网站，记下拨号的目标和地址。
struct Local {
    port: u16,
    dialed: Mutex<Vec<(Target, Vec<String>)>>,
}

impl Connect for Local {
    async fn connect(&self, target: &Target, addresses: Addresses, deadline: Tick) -> Result<Option<TcpStream>> {
        if Tick::now() >= deadline {
            return Ok(None);
        }
        let addresses = addresses.iter().map(|address| address.ip().to_string()).collect();
        self.dialed.lock().unwrap().push((target.clone(), addresses));
        Ok(Some(TcpStream::connect(("127.0.0.1", self.port)).await?))
    }
}

struct Lab {
    network: Network<Local>,
    lookups: Arc<Mutex<Vec<String>>>,
}

impl Lab {
    /// 直连时，所有主机名都解析到 [`PUBLIC`]，再接到 `port`。
    fn new(port: u16) -> Self {
        Self::resolving(port, |_| vec![PUBLIC])
    }

    /// `answer` 按第几次查询给出地址，从 1 数起。
    fn resolving(port: u16, answer: impl Fn(usize) -> Vec<&'static str> + Send + Sync + 'static) -> Self {
        let lookups = Arc::new(Mutex::new(Vec::new()));
        let log = lookups.clone();
        let resolver = Resolver::with_lookup(Duration::ZERO, move |host, configured| {
            assert!(!configured, "不能按本机地址族删减结果，删掉的地址就没有核对过");
            let mut log = log.lock().unwrap();
            log.push(host.to_owned());
            Ok(answer(log.len()).iter().map(|ip| SocketAddr::new(ip.parse().unwrap(), 0)).collect())
        });
        let connect = Local { port, dialed: Mutex::default() };
        Self { network: Network { web: WebTls::new(&Trust::from_pem(CA)), resolver, connect }, lookups }
    }

    fn trusting(mut self, pem: &[u8]) -> Self {
        self.network.web = WebTls::new(&Trust::from_pem(pem));
        self
    }

    async fn send(&self, request: Value) -> Result<Outcome, &'static str> {
        self.network.serve(&request).await
    }

    async fn get(&self, url: &str) -> Result<Outcome, &'static str> {
        self.send(json!({ "url": url })).await
    }

    /// 应当失败的下载的原因。
    async fn fault(&self, request: Value) -> &'static str {
        self.send(request).await.expect_err("下载不应成功")
    }

    fn lookups(&self) -> usize {
        self.lookups.lock().unwrap().len()
    }

    fn dialed(&self) -> Vec<(Target, Vec<String>)> {
        self.network.connect.dialed.lock().unwrap().clone()
    }
}

fn file(data: &str) -> Result<Outcome, &'static str> {
    Ok(Outcome::File { data: data.into(), cache: Validators::default() })
}

fn validators(etag: Option<&str>, last_modified: Option<&str>) -> Validators {
    Validators { etag: etag.map(str::to_owned), last_modified: last_modified.map(str::to_owned) }
}

const NOT_ALLOWED: &str = "仅支持无登录信息的 HTTPS 标准端口，且不允许跨站重定向。";
const NOT_NAMED: &str = "请使用完整的公网主机名。";
const NOT_GLOBAL: &str = "订阅地址不是公网地址。";
const TOO_MANY: &str = "订阅重定向次数过多或目的地无效。";
const DIRECT_FAILED: &str = "下载失败，请检查网络和服务器证书。";
const PROXY_FAILED: &str = "代理下载失败，请检查所选入口、加密 DNS 与证书。未改为直连。";
const PROXY_REFUSED: &str = "所选代理未能建立 HTTPS 隧道，未改为直连。";
const UNCONFIRMED: &str = "请先确认下载入口和加密 DNS。";
const PARTIAL: &str = "服务器没有返回完整文件。";

#[tokio::test]
async fn unsafe_addresses_are_refused_before_any_lookup_or_dial() {
    let lab = Lab::new(1);
    let long = format!("https://feed.example/{}", "a".repeat(4076));
    for (url, reason) in [
        ("http://feed.example/", NOT_ALLOWED),
        ("file:///etc/hidden", NOT_ALLOWED),
        ("", NOT_ALLOWED),
        ("feed.example/list", NOT_ALLOWED),
        ("https://u:pass@feed.example/", NOT_ALLOWED),
        ("https://u@feed.example/", NOT_ALLOWED),
        ("https://:pass@feed.example/", NOT_ALLOWED),
        ("https://feed.example:8443/", NOT_ALLOWED),
        ("https://feed.example:80/", NOT_ALLOWED),
        ("https://feed.example/#secret", INVALID_URL),
        ("https://feed.example/a b", INVALID_URL),
        ("https://feed.example/a\r\nCookie:x", INVALID_URL),
        ("https://feed.example\\@other.example/", INVALID_URL),
        ("https://feed.example/\u{7f}", INVALID_URL),
        (&long, INVALID_URL),
        ("https://localhost/", NOT_NAMED),
        ("https://feed/", NOT_NAMED),
        ("https://feed.example./", NOT_NAMED),
        ("https://a_b.example/", NOT_NAMED),
        ("https://-a.example/", NOT_NAMED),
        ("https://a.LOCALHOST/", NOT_NAMED),
        ("https://gateway.local/", NOT_NAMED),
        ("https://a.internal/", NOT_NAMED),
        ("https://a.localdomain/", NOT_NAMED),
        ("https://a.home.arpa/", NOT_NAMED),
        ("https://127.1/", NOT_GLOBAL),
        ("https://0177.1/", NOT_GLOBAL),
        ("https://0x7f000001/", NOT_GLOBAL),
        ("https://0.0.0.0/", NOT_GLOBAL),
        ("https://10.2.3.4/", NOT_GLOBAL),
        ("https://100.64.0.1/", NOT_GLOBAL),
        ("https://169.254.169.254/", NOT_GLOBAL),
        ("https://172.31.255.255/", NOT_GLOBAL),
        ("https://192.0.0.1/", NOT_GLOBAL),
        ("https://192.0.2.1/", NOT_GLOBAL),
        ("https://192.88.99.1/", NOT_GLOBAL),
        ("https://192.168.0.1/", NOT_GLOBAL),
        ("https://198.18.1.2/", NOT_GLOBAL),
        ("https://198.51.100.1/", NOT_GLOBAL),
        ("https://203.0.113.1/", NOT_GLOBAL),
        ("https://224.0.0.1/", NOT_GLOBAL),
        ("https://255.255.255.255/", NOT_GLOBAL),
        ("https://[::1]/", NOT_GLOBAL),
        ("https://[::ffff:7f00:1]/", NOT_GLOBAL),
        ("https://[::ffff:10.0.0.1]/", NOT_GLOBAL),
        ("https://[fd00::1]/", NOT_GLOBAL),
        ("https://[fe80::2]/", NOT_GLOBAL),
        ("https://[64:ff9b::a00:1]/", NOT_GLOBAL),
        ("https://[2001::1]/", NOT_GLOBAL),
        ("https://[2001:db8::1]/", NOT_GLOBAL),
        ("https://[2002:0a02:0304::]/", NOT_GLOBAL),
        ("https://[3fff::1]/", NOT_GLOBAL),
        ("https://[4000::1]/", NOT_GLOBAL),
        ("https://[ff0e::1]/", NOT_GLOBAL),
    ] {
        assert_eq!(lab.get(url).await, Err(reason), "{url}");
    }
    for request in [json!({}), json!({ "url": null }), json!({ "url": 5 }), json!([SOURCE])] {
        assert_eq!(lab.fault(request.clone()).await, INVALID_URL, "{request}");
    }
    assert_eq!((lab.lookups(), lab.dialed()), (0, vec![]));
}

#[test]
fn ordinary_public_addresses_are_accepted_in_canonical_form() {
    for (url, expected) in [
        (SOURCE, SOURCE),
        ("https://FEED.Example:443", "https://feed.example/"),
        ("https://例子.test/规则", "https://xn--fsqu00a.test/%E8%A7%84%E5%88%99"),
        ("https://1.1.1/x", "https://1.1.0.1/x"),
        ("https://100.128.0.1/", "https://100.128.0.1/"),
        ("https://[::ffff:1.1.1.1]/", "https://[::ffff:101:101]/"),
        ("https://[2001:200::1]/", "https://[2001:200::1]/"),
        ("https://[2606:4700:4700::1111]/", "https://[2606:4700:4700::1111]/"),
    ] {
        assert_eq!(target(url, None).as_ref().map(Url::as_str), Ok(expected), "{url}");
    }
}

#[tokio::test]
async fn same_origin_hops_carry_no_credentials_and_pin_each_resolved_target() {
    let site = Site::start(|request| match path(request) {
        "/next" => reply(200, &[], "payload: []"),
        _ => reply(302, &[("Location", "/next"), ("Set-Cookie", "token=spoof")], ""),
    })
    .await;
    let lab = Lab::new(site.port);
    assert_eq!(lab.get(SOURCE).await, file("payload: []"));
    assert_eq!(site.paths(), ["/list?auth=hidden", "/next"]);
    let expected = |path| {
        format!("GET {path} HTTP/1.1\r\nHost: feed.example\r\nConnection: close\r\nAccept-Encoding: identity\r\n\r\n")
    };
    assert_eq!(site.requests(), [expected("/list?auth=hidden"), expected("/next")]);
    let dialed = (Target::new("feed.example", 443), vec![PUBLIC.to_owned()]);
    assert_eq!((lab.lookups(), lab.dialed()), (2, vec![dialed.clone(), dialed.clone()]));

    // 第二跳改为解析到内网，或者只混入一个内网地址，都不能拨号。
    for poisoned in [&["10.0.0.2"][..], &[PUBLIC, "10.0.0.2"], &[PUBLIC, "::ffff:10.0.0.2"], &["fd00::1", PUBLIC]] {
        let seen = site.requests().len();
        let lab = Lab::resolving(site.port, move |nth| if nth == 1 { vec![PUBLIC] } else { poisoned.to_vec() });
        assert_eq!(lab.get(SOURCE).await, Err(NOT_PUBLIC));
        assert_eq!((lab.lookups(), lab.dialed()), (2, vec![dialed.clone()]));
        assert_eq!(site.requests().len(), seen + 1);
    }
}

#[tokio::test]
async fn a_late_redirect_cannot_repeat_the_system_lookup() {
    use tokio::sync::Notify;

    let (asked, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (arrived, gate) = (asked.clone(), release.clone());
    let site = Site::start(move |_| {
        arrived.notify_one();
        let head = b"HTTP/1.1 302 Found\r\nLocation: /next\r\nContent-Length: 0\r\n\r\n";
        Step::Held(head.to_vec(), gate.clone())
    })
    .await;
    let lab = Lab::new(site.port);
    let stored = Validators::default();
    let download = lab.network.download(SOURCE, None, &stored, Tick::now() + DEADLINE);
    let delay = async {
        asked.notified().await;
        tokio::time::pause();
        tokio::time::advance(DEADLINE).await;
        tokio::time::resume();
        release.notify_one();
    };
    let (result, ()) = tokio::join!(download, delay);
    assert_eq!(result, Err(Failure::Shown(TIMED_OUT)));
    assert_eq!((lab.lookups(), lab.dialed().len()), (1, 1));
}

#[tokio::test]
async fn a_literal_address_is_dialed_as_written_and_named_in_the_certificate() {
    let site = Site::start(|_| reply(200, &[], "by address")).await;
    let lab = Lab::new(site.port);
    assert_eq!(lab.get("https://1.1.1.1/list").await, file("by address"));
    assert_eq!(field(&site.requests()[0], "Host"), Some("1.1.1.1"));
    assert_eq!(lab.dialed(), [(Target::new("1.1.1.1", 443), vec![PUBLIC.to_owned()])]);
    // 证书没有写明这个地址。
    assert_eq!(lab.get("https://8.8.8.8/list").await, Err(DIRECT_FAILED));
    assert_eq!((lab.lookups(), site.requests().len()), (0, 1));
}

#[tokio::test]
async fn unapproved_redirects_and_cycles_are_refused() {
    for (destination, reason) in [
        ("https://other.example/secret", NOT_ALLOWED),
        ("//other.example/secret", NOT_ALLOWED),
        ("https://feed.example:8443/", NOT_ALLOWED),
        ("https://u:p@feed.example/", NOT_ALLOWED),
        ("file:///tmp/x", NOT_ALLOWED),
        ("http://feed.example/", NOT_ALLOWED),
        ("/a#fragment", INVALID_URL),
        ("", TOO_MANY),
    ] {
        let site = Site::start(move |_| reply(301, &[("Location", destination)], "")).await;
        assert_eq!(Lab::new(site.port).get(SOURCE).await, Err(reason), "{destination}");
        assert_eq!(site.requests().len(), 1, "{destination}");
    }
    let nowhere = Site::start(|_| reply(302, &[], "")).await;
    assert_eq!(Lab::new(nowhere.port).get(SOURCE).await, Err(TOO_MANY));
    for status in [301, 302, 303, 307, 308] {
        let circle = Site::start(move |_| reply(status, &[("Location", "/again")], "")).await;
        assert_eq!(Lab::new(circle.port).get(SOURCE).await, Err(TOO_MANY), "{status}");
        assert_eq!(circle.requests().len(), 3, "{status}");
    }
}

#[tokio::test]
async fn only_a_trusted_certificate_for_the_requested_name_is_accepted() {
    let answer = |_: &str| reply(200, &[], "ok");
    // 一个由不信任的 CA 签发，一个属于别的主机。
    let sites = [Site::start(answer).await, Site::presenting(LOCALHOST, answer).await];
    for site in &sites {
        assert_eq!(Lab::new(site.port).trusting(OTHER_CA).get(SOURCE).await, Err(DIRECT_FAILED));
    }
    // 产品使用的信任设置不认识测试 CA。
    let mut lab = Lab::new(sites[0].port);
    lab.network.web = Network::new().web;
    assert_eq!(lab.get(SOURCE).await, Err(DIRECT_FAILED));
    assert!(sites.iter().all(|site| site.requests().is_empty()), "核对证书之前不能发出请求");
}

#[tokio::test]
async fn the_checked_addresses_are_dialed_without_another_lookup() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    // 这个名称无法解析，能接通说明用的是给出的地址。
    let target = Target::new("unresolvable.invalid", port);
    let addresses = vec!["127.0.0.1:0".parse().unwrap()];
    let stream = System.connect(&target, addresses, Tick::now() + DEADLINE).await.unwrap().unwrap();
    assert_eq!(stream.peer_addr().unwrap(), listener.local_addr().unwrap());
}

#[tokio::test(start_paused = true)]
async fn an_expired_download_cannot_start_a_direct_or_proxied_connection() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let target = Target::new("feed.example", port);
    let addresses = vec!["127.0.0.1:0".parse().unwrap()];
    let deadline = Tick::now();
    assert!(System.connect(&target, addresses, deadline).await.unwrap().is_none());
    let proxy = wataru_base::clock::within(DEADLINE, open_tunnel(port, PUBLIC, deadline)).await;
    assert_eq!(proxy.unwrap().unwrap_err(), Failure::Shown("下载超时。"));
    assert!(wataru_base::clock::within(DEADLINE, listener.accept()).await.is_none());
}

#[tokio::test(start_paused = true)]
async fn a_late_proxy_socket_cannot_send_connect() {
    use std::task::{Context, Waker};
    use tokio::io::AsyncReadExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut connecting = Box::pin(with_deadline(DEADLINE, |deadline| open_tunnel(port, PUBLIC, deadline)));
    assert!(connecting.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
    let (mut peer, _) = listener.accept().await.unwrap();
    tokio::time::advance(DEADLINE).await;
    let result = connecting.await;
    assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
    assert_eq!(result.unwrap().unwrap_err(), Failure::Shown("下载超时。"));
}

#[tokio::test]
async fn the_subscription_deadline_resets_an_unanswered_connect() {
    let (port, incoming) = crate::testing::pending_connect("1.1.1.1:443").await;
    let lab = Lab::new(1);
    let expire = async {
        let proxy = incoming.await;
        tokio::time::pause();
        tokio::time::advance(DEADLINE).await;
        tokio::time::resume();
        proxy
    };
    let (fault, proxy) = tokio::join!(lab.fault(through(port)), expire);
    assert_eq!(fault, "下载超时。");
    crate::testing::expect_reset(proxy).await;
}

/// 正文之后带有尾部字段的完整应答，字段值长 `length` 字节。
fn trailed(length: usize) -> String {
    let value = "x".repeat(length);
    format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nok\r\n0\r\nX: {value}\r\n\r\n")
}

#[tokio::test]
async fn partial_empty_encoded_and_interrupted_responses_are_not_files() {
    const NOT_IDENTITY: &str = "服务器应直接返回原始文件。";
    const EMPTY: &str = "响应为空或下载不完整。";
    let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
    let cases: [(fn() -> Step, _); 15] = [
        (|| reply(206, &[], "only part"), PARTIAL),
        (|| reply(200, &[("Content-Range", "bytes 0-8/90")], "only part"), PARTIAL),
        (|| reply(404, &[], "missing"), PARTIAL),
        (|| reply(204, &[], ""), PARTIAL),
        (|| reply(304, &[], ""), PARTIAL),
        (|| reply(200, &[("Content-Encoding", "gzip")], "ignored"), NOT_IDENTITY),
        (|| reply(200, &[("Content-Encoding", "identity"), ("Content-Encoding", "br")], "ignored"), NOT_IDENTITY),
        (|| reply(200, &[], ""), EMPTY),
        (|| raw("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"), EMPTY),
        (|| raw("HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\npart"), DIRECT_FAILED),
        (|| raw("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\npart\r\n"), DIRECT_FAILED),
        (|| raw("HTTP/1.1 200 OK\r\nContent-Length: 4\r\nContent-Length: 5\r\n\r\npart"), DIRECT_FAILED),
        (|| raw("HTTP/1.1 200 OK\r\nContent-"), DIRECT_FAILED),
        (|| reply(200, &[("X", &"x".repeat(HEAD_LIMIT))], "too much head"), DIRECT_FAILED),
        (|| raw(trailed(HEAD_LIMIT)), DIRECT_FAILED),
    ];
    for (index, (answer, reason)) in cases.into_iter().enumerate() {
        let site = Site::start(move |_| answer()).await;
        assert_eq!(Lab::new(site.port).get(SOURCE).await, Err(reason), "第 {index} 种");
        assert_eq!(site.requests().len(), 1, "第 {index} 种");
    }
    for complete in [
        raw(format!("{chunked}2\r\nok\r\n0\r\n\r\n")),
        raw(trailed(HEAD_LIMIT / 2)),
        raw("HTTP/1.1 200 OK\r\n\r\nok"),
        reply(200, &[("Content-Encoding", "identity")], "ok"),
    ] {
        let complete = Mutex::new(Some(complete));
        let site = Site::start(move |_| complete.lock().unwrap().take().unwrap()).await;
        assert_eq!(Lab::new(site.port).get(SOURCE).await, file("ok"));
    }
}

#[tokio::test]
async fn only_self_delimited_files_survive_a_missing_tls_close_notify() {
    let site = Site::start(|request| {
        let body = match path(request) {
            "/length" => "Content-Length: 2\r\n\r\nok",
            "/chunks" => "Transfer-Encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n",
            _ => "Connection: close\r\n\r\nok",
        };
        Step::Cut(format!("HTTP/1.1 200 OK\r\n{body}").into_bytes())
    })
    .await;
    let lab = Lab::new(site.port);
    assert_eq!(lab.get("https://feed.example/length").await, file("ok"));
    assert_eq!(lab.get("https://feed.example/chunks").await, file("ok"));
    assert_eq!(lab.get(SOURCE).await, Err(DIRECT_FAILED));
}

#[tokio::test]
async fn both_the_declared_and_the_received_size_are_limited() {
    let declared = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\na", FILE_LIMIT + 1);
    let site = Site::start(move |_| raw(declared.clone())).await;
    assert_eq!(Lab::new(site.port).get(SOURCE).await, Err(FILE_TOO_BIG));

    // 分两块发送，第二块只有一个字节。
    for (last, accepted) in [("", true), ("a", false)] {
        let mut body = format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{FILE_LIMIT:x}\r\n").into_bytes();
        body.extend(vec![0; FILE_LIMIT]);
        let end = if accepted { "\r\n0\r\n\r\n".to_owned() } else { format!("\r\n1\r\n{last}\r\n0\r\n\r\n") };
        body.extend(end.as_bytes());
        let site = Site::start(move |_| raw(body.clone())).await;
        match Lab::new(site.port).get(SOURCE).await {
            Ok(Outcome::File { data, .. }) => assert!(accepted && data.len() == FILE_LIMIT),
            other => assert_eq!((accepted, other), (false, Err(FILE_TOO_BIG))),
        }
    }
}

#[tokio::test(start_paused = true)]
async fn one_deadline_covers_the_whole_download() {
    // 字面地址不经过解析线程，暂停的时钟只在等待网站时前进。
    let silent = Site::start(|_| Step::Hang).await;
    let started = Tick::now();
    assert_eq!(Lab::new(silent.port).get("https://1.1.1.1/list").await, Err("下载超时。"));
    assert_eq!(started.elapsed(), Duration::from_secs(20));

    let proxy = Proxy::start(|_| Tunnel::Hang).await;
    let started = Tick::now();
    assert_eq!(Lab::new(1).fault(through(proxy.port)).await, "下载超时。");
    assert_eq!(started.elapsed(), Duration::from_secs(20));
}

#[tokio::test]
async fn validators_are_sent_only_to_the_address_they_came_from() {
    const DATE: &str = "Thu, 01 Jan 2026 10:11:12 GMT";
    let served = Arc::new(AtomicUsize::new(0));
    let site = Site::start(move |_| match served.fetch_add(1, Ordering::SeqCst) {
        1 => reply(304, &[], ""),
        2 => reply(302, &[("Location", "/next")], ""),
        _ => reply(200, &[("ETag", "W/\"abc\""), ("Last-Modified", DATE)], "ok"),
    })
    .await;
    let lab = Lab::new(site.port);
    let cache = validators(Some("W/\"abc\""), Some(DATE));
    assert_eq!(lab.get(SOURCE).await, Ok(Outcome::File { data: b"ok".to_vec(), cache: cache.clone() }));
    let again = json!({ "url": SOURCE, "cache": cache });
    assert_eq!(lab.send(again.clone()).await, Ok(Outcome::NotModified(cache)));
    assert_eq!(lab.send(again).await, file("ok"), "重定向之后的校验器属于另一个地址");
    let requests = site.requests();
    let sent: Vec<_> = requests.iter().map(|r| (field(r, "If-None-Match"), field(r, "If-Modified-Since"))).collect();
    let conditions = (Some("W/\"abc\""), Some(DATE));
    assert_eq!(sent, [(None, None), conditions, conditions, (None, None)]);

    // 格式不符的校验器不发送，此时 304 没有意义。
    let site = Site::start(|_| reply(304, &[], "")).await;
    let forged = json!({ "url": SOURCE, "cache": { "etag": "\"ok\"\r\nCookie: bad", "lastModified": 5 } });
    assert_eq!(Lab::new(site.port).fault(forged).await, PARTIAL);
    assert!(!site.requests()[0].contains("If-") && !site.requests()[0].contains("Cookie"));
    // 重定向之后的请求没有条件，304 同样不能接受。
    let moved =
        Site::start(
            |r| if path(r) == "/next" { reply(304, &[], "") } else { reply(302, &[("Location", "/next")], "") },
        );
    let moved = moved.await;
    assert_eq!(Lab::new(moved.port).fault(json!({ "url": SOURCE, "cache": { "etag": "\"a\"" } })).await, PARTIAL);
}

#[tokio::test]
async fn validators_are_kept_only_when_the_server_allows_it() {
    for (header, kept) in [
        (("Cache-Control", "no-cache, private"), true),
        (("Cache-Control", "max-age=0, No-Store"), false),
        (("Cache-Control", "no-store;max-age=0"), false),
        (("Cache-Control", "x_no-store"), true),
        (("Vary", "Accept-Encoding"), true),
        (("Vary", "*"), false),
        (("Vary", "Accept-Encoding, *"), false),
    ] {
        let site = Site::start(move |_| reply(200, &[("ETag", "\"tag\""), header], "ok")).await;
        let Ok(Outcome::File { cache, .. }) = Lab::new(site.port).get(SOURCE).await else { panic!("{header:?}") };
        assert_eq!(cache, validators(kept.then_some("\"tag\""), None), "{header:?}");
    }
}

#[test]
fn validators_must_be_safe_to_send_back() {
    let longest = format!("\"{}\"", "a".repeat(256));
    for tag in ["\"abc\"", "W/\"abc\"", "\"\"", "\"~!#\"", &longest] {
        assert!(is_etag(tag), "{tag}");
    }
    let oversized = format!("\"{}\"", "a".repeat(257));
    for tag in
        ["", "abc", "\"", "w/\"abc\"", "\"a\"b\"", "\"a b\"", "\"é\"", "\"ok\"\r\nCookie: bad", "\"ok\"\n", &oversized]
    {
        assert!(!is_etag(tag), "{tag:?}");
    }
    for date in ["Thu, 01 Jan 2026 10:11:12 GMT", "Thu, 29 Feb 2024 23:59:59 GMT", "Fri, 31 Dec 9999 23:59:59 GMT"] {
        assert!(is_http_date(date), "{date}");
    }
    for date in [
        "",
        "Fri, 01 Jan 2026 10:11:12 GMT",
        "Thu, 1 Jan 2026 10:11:12 GMT",
        "Thu, +1 Jan 2026 10:11:12 GMT",
        "thu, 01 Jan 2026 10:11:12 GMT",
        "Thu, 01 Jan 2026 24:00:00 GMT",
        "Thu, 01 Jan 2026 23:59:60 GMT",
        "Thu, 01 Jan 2026 10:11:12 UTC",
        "Thu, 01 Jan 2026 10-11-12 GMT",
        "Fri, 29 Feb 2025 00:00:00 GMT",
        "Mon, 01 Jan 0001 00:00:00 GMT",
        "2026-01-01T10:11:12Z",
    ] {
        assert!(!is_http_date(date), "{date}");
    }
}

/// 经代理下载的请求。
fn through(port: u16) -> Value {
    json!({ "url": SOURCE, "port": port, "resolver": "cloudflare", "cache": { "etag": "\"previous\"" } })
}

/// 一次查询的类型代码。
fn asked(request: &str) -> u8 {
    if request.contains("&type=AAAA ") { 28 } else { 1 }
}

/// 给出 `data` 的 DNS 应答。
fn resolved(request: &str, data: &str) -> Step {
    let code = asked(request);
    let question = json!([{ "name": "feed.example.", "type": code }]);
    let body = json!({ "Status": 0, "TC": false, "Question": question, "Answer": [{ "type": code, "data": data }] });
    reply(200, &[], body.to_string())
}

/// 同时充当加密 DNS 和订阅源的网站，前者由 `answer` 应答。
async fn feed(content: &'static str, answer: impl Fn(&str) -> Step + Send + Sync + 'static) -> Site {
    Site::start(move |request| match field(request, "Host").unwrap() {
        "cloudflare-dns.com" => answer(request),
        "feed.example" => reply(200, &[], content),
        other => panic!("意外的主机 {other}"),
    })
    .await
}

fn public(request: &str) -> Step {
    resolved(request, if asked(request) == 1 { "8.8.8.8" } else { "2606:4700:4700::1111" })
}

#[tokio::test]
async fn the_confirmed_entry_carries_both_the_encrypted_lookup_and_the_pinned_download() {
    for content in ["A", "B"] {
        let site = feed(content, public).await;
        let port = site.port;
        let proxy = Proxy::start(move |_| Tunnel::Open(port)).await;
        let lab = Lab::new(1);
        assert_eq!(lab.send(through(proxy.port)).await, file(content));
        let connect = |target| format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nConnection: close\r\n\r\n");
        assert_eq!(proxy.heads(), [connect("1.1.1.1:443"), connect("1.1.1.1:443"), connect("8.8.8.8:443")]);
        let query = |kind| {
            format!(
                "GET /dns-query?name=feed.example&type={kind} HTTP/1.1\r\nHost: cloudflare-dns.com\r\n\
                 Connection: close\r\nAccept-Encoding: identity\r\nAccept: application/dns-json\r\n\r\n"
            )
        };
        let list = "GET /list?auth=hidden HTTP/1.1\r\nHost: feed.example\r\nConnection: close\r\n\
                    Accept-Encoding: identity\r\nIf-None-Match: \"previous\"\r\n\r\n";
        assert_eq!(site.requests(), [query("A"), query("AAAA"), list.to_owned()]);
        assert_eq!((lab.lookups(), lab.dialed()), (0, vec![]), "不能查询系统 DNS 或直接拨号");
    }
}

#[tokio::test]
async fn every_hop_through_the_entry_is_resolved_again() {
    let site = Site::start(|request| match (field(request, "Host").unwrap(), path(request)) {
        ("cloudflare-dns.com", _) => public(request),
        (_, "/next") => reply(200, &[], "moved"),
        _ => reply(302, &[("Location", "/next")], ""),
    })
    .await;
    let port = site.port;
    let proxy = Proxy::start(move |_| Tunnel::Open(port)).await;
    assert_eq!(Lab::new(1).send(through(proxy.port)).await, file("moved"));
    let hop = ["1.1.1.1:443", "1.1.1.1:443", "8.8.8.8:443"];
    assert_eq!(proxy.targets(), [hop, hop].concat());
}

#[tokio::test]
async fn an_entry_that_refuses_or_misbehaves_never_leads_to_a_direct_download() {
    for (answer, reason) in [
        ("HTTP/1.1 403 Forbidden\r\n\r\n", PROXY_REFUSED),
        ("HTTP/1.1 201 Created\r\n\r\n", PROXY_REFUSED),
        // 目标还没有收到任何内容，不可能有数据回来。
        ("HTTP/1.1 200 OK\r\n\r\nx", PROXY_REFUSED),
        ("", PROXY_FAILED),
        ("HTTP/1.1 200 OK\r\n", PROXY_FAILED),
        ("not a proxy\r\n\r\n", PROXY_FAILED),
        // 隧道里不是 TLS。
        ("HTTP/1.1 200 OK\r\n\r\n", PROXY_FAILED),
    ] {
        let proxy = Proxy::start(move |_| Tunnel::Reply(answer)).await;
        let lab = Lab::new(1);
        assert_eq!(lab.fault(through(proxy.port)).await, reason, "{answer:?}");
        assert_eq!(proxy.targets(), ["1.1.1.1:443"], "{answer:?}");
        assert_eq!((lab.lookups(), lab.dialed()), (0, vec![]));
    }
    // 没有程序在监听。
    let lab = Lab::new(1);
    let unused = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    assert_eq!(lab.fault(through(unused)).await, PROXY_FAILED);
    assert_eq!((lab.lookups(), lab.dialed()), (0, vec![]));
}

#[tokio::test]
async fn the_download_itself_may_be_refused_after_the_lookup() {
    let site = feed("unreachable", public).await;
    let port = site.port;
    let proxy = Proxy::start(move |target| match target {
        "1.1.1.1:443" => Tunnel::Open(port),
        _ => Tunnel::Reply("HTTP/1.1 502 Bad Gateway\r\n\r\n"),
    })
    .await;
    let lab = Lab::new(1);
    assert_eq!(lab.fault(through(proxy.port)).await, PROXY_REFUSED);
    assert_eq!(proxy.targets(), ["1.1.1.1:443", "1.1.1.1:443", "8.8.8.8:443"]);
    assert_eq!((lab.lookups(), lab.dialed()), (0, vec![]));
}

#[tokio::test]
async fn unusable_encrypted_answers_stop_before_the_source_is_contacted() {
    const MISMATCH: &str = "加密 DNS 应答与问题不符。";
    type Answer = fn(&str) -> Step;
    /// 在正常应答上改动一处。
    fn changed(request: &str, change: impl FnOnce(&mut Value)) -> Step {
        let code = asked(request);
        let mut body = json!({
            "Status": 0,
            "TC": false,
            "Question": [{ "name": "Feed.Example", "type": code }],
            "Answer": [{ "type": 5, "data": "alias.example." }, { "type": code, "data": "2606:4700:4700::1111" }],
        });
        if code == 1 {
            body["Answer"][1]["data"] = "8.8.8.8".into();
        }
        change(&mut body);
        reply(200, &[], body.to_string())
    }
    let cases: [(Answer, usize, &str); 21] = [
        (|r| resolved(r, if asked(r) == 1 { "8.8.8.8" } else { "fd00::12" }), 2, NOT_PUBLIC),
        (|r| resolved(r, "10.0.0.1"), 1, NOT_PUBLIC),
        (|r| resolved(r, "::ffff:8.8.8.8"), 1, NOT_PUBLIC),
        (|r| resolved(r, "alias.example"), 1, NOT_PUBLIC),
        (|r| changed(r, |body| body["Answer"][1]["type"] = 28.into()), 1, NOT_PUBLIC),
        (|r| changed(r, |body| body["Answer"][1]["data"] = Value::Null), 1, NOT_PUBLIC),
        (|r| changed(r, |body| body["Answer"] = json!([{ "type": 5, "data": "alias." }])), 2, NOTHING),
        (|r| changed(r, |body| drop(body.as_object_mut().unwrap().remove("Answer"))), 2, NOTHING),
        (|r| changed(r, |body| body["Answer"] = "8.8.8.8".into()), 1, PROXY_FAILED),
        (|r| changed(r, |body| body["Answer"][0] = Value::Null), 1, PROXY_FAILED),
        (|r| changed(r, |body| body["Status"] = 3.into()), 1, MISMATCH),
        (|r| changed(r, |body| body["TC"] = true.into()), 1, MISMATCH),
        (|r| changed(r, |body| body["Question"][0]["name"] = "other.example".into()), 1, MISMATCH),
        (|r| changed(r, |body| body["Question"][0]["type"] = 28.into()), 1, MISMATCH),
        (|r| changed(r, |body| body["Question"] = json!([])), 1, MISMATCH),
        (|r| changed(r, |body| body["Question"] = json!([body["Question"][0], body["Question"][0]])), 1, MISMATCH),
        (|_| reply(200, &[], "not json"), 1, PROXY_FAILED),
        (|_| reply(200, &[], vec![b' '; ANSWER_LIMIT + 1]), 1, ANSWER_TOO_BIG),
        (|_| reply(301, &[("Location", "https://cloudflare-dns.com/elsewhere")], ""), 1, PARTIAL),
        (|_| reply(200, &[("Content-Encoding", "gzip")], "x"), 1, "服务器应直接返回原始文件。"),
        (|_| reply(503, &[], "busy"), 1, PARTIAL),
    ];
    const NOTHING: &str = "加密 DNS 没有返回可用的订阅地址。";
    for (index, (answer, lookups, reason)) in cases.into_iter().enumerate() {
        let site = feed("unreachable", answer).await;
        let port = site.port;
        let proxy = Proxy::start(move |_| Tunnel::Open(port)).await;
        let lab = Lab::new(1);
        assert_eq!(lab.fault(through(proxy.port)).await, reason, "第 {index} 种");
        assert_eq!(proxy.targets(), vec!["1.1.1.1:443"; lookups], "第 {index} 种");
        assert!(site.paths().iter().all(|path| path.starts_with("/dns-query?")), "第 {index} 种");
        assert_eq!((lab.lookups(), lab.dialed()), (0, vec![]));
    }
}

#[tokio::test]
async fn the_first_public_address_is_used_whichever_family_it_belongs_to() {
    let site = feed("v6", |r| {
        let code = asked(r);
        let answers = if code == 1 {
            json!([])
        } else {
            json!([{ "type": 28, "data": "2606:4700:4700::1111" }, { "type": 28, "data": "2606:4700:4700::1001" }])
        };
        let question = json!([{ "name": "feed.example", "type": code }]);
        reply(200, &[], json!({ "Status": 0, "Question": question, "Answer": answers }).to_string())
    })
    .await;
    let port = site.port;
    let proxy = Proxy::start(move |_| Tunnel::Open(port)).await;
    assert_eq!(Lab::new(1).send(through(proxy.port)).await, file("v6"));
    assert_eq!(proxy.targets().last().unwrap(), "[2606:4700:4700::1111]:443");

    // 字面地址不需要查询。
    let request = json!({ "url": "https://1.1.1.1/list", "port": proxy.port, "resolver": "cloudflare" });
    let _ = Lab::new(1).send(request).await;
    assert_eq!(proxy.targets().len(), 4);
}

#[tokio::test]
async fn an_entry_without_a_confirmed_resolver_is_refused_rather_than_skipped() {
    let proxy = Proxy::start(|_| Tunnel::Hang).await;
    let lab = Lab::new(1);
    for (port, resolver) in [
        (json!(proxy.port), None),
        (json!(proxy.port), Some(Value::Null)),
        (json!(proxy.port), Some(json!("google"))),
        (json!(0), Some(json!("cloudflare"))),
        (json!(65_536), Some(json!("cloudflare"))),
        (json!(-1), Some(json!("cloudflare"))),
        (json!(1.5), Some(json!("cloudflare"))),
        (json!("80"), Some(json!("cloudflare"))),
        (Value::Null, Some(json!("cloudflare"))),
        (Value::Null, None),
    ] {
        let mut request = json!({ "url": SOURCE, "port": port });
        if let Some(resolver) = &resolver {
            request["resolver"] = resolver.clone();
        }
        assert_eq!(lab.fault(request.clone()).await, UNCONFIRMED, "{request}");
    }
    assert_eq!(lab.fault(json!({ "url": SOURCE, "resolver": "cloudflare" })).await, UNCONFIRMED);
    // 经代理时地址同样先核对。
    let mut request = through(proxy.port);
    request["url"] = "https://[::ffff:7f00:1]/".into();
    assert_eq!(lab.fault(request).await, NOT_GLOBAL);
    assert_eq!((lab.lookups(), lab.dialed(), proxy.targets()), (0, vec![], vec![]));
}
