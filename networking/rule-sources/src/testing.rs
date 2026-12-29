//! 回环上的 HTTPS 网站与 CONNECT 代理，供下载测试使用。
//!
//! 网站证书由测试专用的 CA 签发，写明测试访问的全部真实主机名，因此客户端的证书校验一项也不用放宽。

use std::{
    fmt::Write,
    io::ErrorKind,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional},
    net::{TcpListener, TcpStream},
    sync::{Notify, Semaphore},
    time::timeout,
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{
        ServerConfig,
        crypto::aws_lc_rs::default_provider,
        pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    },
};

/// 签发 [`Site`] 证书的 CA。
pub const CA: &[u8] = include_bytes!("../tests/fixtures/sites-ca.pem");
/// 只签发过 `localhost` 证书的另一个 CA。
pub const OTHER_CA: &[u8] = include_bytes!("../../../core/test/fixtures/tls-ca.pem");
const SITES: &[u8] = include_bytes!("../tests/fixtures/sites.pem");
/// 由 [`OTHER_CA`] 签发，只写明 `localhost`。
pub const LOCALHOST: &[u8] = include_bytes!("../../../core/test/fixtures/tls-server.pem");
const KEY: &[u8] = include_bytes!("../../../core/test/fixtures/tls-server-key.pem");

/// 网站对一个请求的处理。
pub enum Step {
    /// 原样写出的应答。
    Reply(Vec<u8>),
    /// 写完直接断开 TCP，不发 TLS close_notify。
    Cut(Vec<u8>),
    /// 立即写出应答，只留最后一个字节等到放行。
    Held(Vec<u8>, Arc<Notify>),
    /// 收下请求，一直不应答。
    Hang,
}

/// 带长度的应答。
pub fn reply(status: u16, headers: &[(&str, &str)], body: impl AsRef<[u8]>) -> Step {
    let mut text = format!("HTTP/1.1 {status} Test\r\nContent-Length: {}\r\n", body.as_ref().len());
    for (name, value) in headers {
        write!(text, "{name}: {value}\r\n").unwrap();
    }
    raw([text.as_bytes(), b"\r\n", body.as_ref()].concat())
}

pub fn raw(reply: impl Into<Vec<u8>>) -> Step {
    Step::Reply(reply.into())
}

/// 按请求报文头给出应答的网站。
pub struct Site {
    pub port: u16,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Site {
    pub async fn start(answer: impl Fn(&str) -> Step + Send + Sync + 'static) -> Self {
        Self::presenting(SITES, answer).await
    }

    /// 出示指定的证书。
    pub async fn presenting(certificate: &[u8], answer: impl Fn(&str) -> Step + Send + Sync + 'static) -> Self {
        let config = ServerConfig::builder_with_provider(Arc::new(default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from_pem_slice(certificate).unwrap()],
                PrivateKeyDer::from_pem_slice(KEY).unwrap(),
            )
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let (listener, port) = listen().await;
        let (answer, requests) = (Arc::new(answer), Arc::new(Mutex::new(Vec::new())));
        let log = requests.clone();
        tokio::spawn(async move {
            loop {
                let stream = listener.accept().await.unwrap().0;
                let (acceptor, answer, log) = (acceptor.clone(), answer.clone(), log.clone());
                // 客户端拒绝证书或提前离开都是用例的一部分。
                tokio::spawn(async move {
                    let mut stream = acceptor.accept(stream).await.ok()?;
                    loop {
                        let request = read_head(&mut stream).await?;
                        log.lock().unwrap().push(request.clone());
                        match answer(&request) {
                            Step::Reply(reply) => stream.write_all(&reply).await.ok()?,
                            Step::Cut(reply) => {
                                stream.write_all(&reply).await.ok()?;
                                stream.flush().await.ok()?;
                                return Some(());
                            }
                            Step::Held(reply, gate) => {
                                let (last, first) = reply.split_last().unwrap();
                                stream.write_all(first).await.ok()?;
                                stream.flush().await.ok()?;
                                gate.notified().await;
                                stream.write_u8(*last).await.ok()?;
                            }
                            Step::Hang => std::future::pending().await,
                        }
                        stream.flush().await.ok()?;
                        if request.contains("\r\nConnection: close\r\n") {
                            stream.shutdown().await.ok()?;
                            return Some(());
                        }
                    }
                });
            }
        });
        Self { port, requests }
    }

    /// 收到的全部请求报文头。
    pub fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }

    pub fn paths(&self) -> Vec<String> {
        self.requests().iter().map(|request| path(request).to_owned()).collect()
    }
}

/// 请求报文头中的地址。
pub fn path(request: &str) -> &str {
    request.split(' ').nth(1).unwrap()
}

/// 请求报文头中一个字段的值。
pub fn field<'a>(request: &'a str, name: &str) -> Option<&'a str> {
    request.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
}

/// 代理对一个 CONNECT 的处理。
pub enum Tunnel {
    /// 接到这个本机端口。
    Open(u16),
    /// 写出这段应答后关闭。
    Reply(&'static str),
    Hang,
}

/// 只收一条 CONNECT，读完请求头再把套接字交给测试决定何时应答。
pub async fn pending_connect(target: &'static str) -> (u16, impl Future<Output = TcpStream>) {
    let (listener, port) = listen().await;
    let incoming = async move {
        let mut stream = listener.accept().await.unwrap().0;
        let head = read_head(&mut stream).await.unwrap();
        assert_eq!(head.lines().next().unwrap(), format!("CONNECT {target} HTTP/1.1"));
        stream
    };
    (port, async { timeout(Duration::from_secs(5), incoming).await.unwrap() })
}

pub async fn expect_reset(mut stream: TcpStream) {
    let received = timeout(Duration::from_secs(5), stream.read(&mut [0])).await.unwrap();
    assert_eq!(received.map_err(|error| error.kind()), Err(ErrorKind::ConnectionReset));
}

/// 只处理 CONNECT 的本机代理。
pub struct Proxy {
    pub port: u16,
    heads: Arc<Mutex<Vec<String>>>,
}

impl Proxy {
    pub async fn start(decide: impl Fn(&str) -> Tunnel + Send + Sync + 'static) -> Self {
        Self::limited(Semaphore::MAX_PERMITS, decide).await
    }

    /// 隧道占满时，等已有连接断开才接受下一条 CONNECT。
    pub async fn limited(limit: usize, decide: impl Fn(&str) -> Tunnel + Send + Sync + 'static) -> Self {
        let (listener, port) = listen().await;
        let (decide, heads) = (Arc::new(decide), Arc::new(Mutex::new(Vec::new())));
        let log = heads.clone();
        tokio::spawn(async move {
            let slots = Arc::new(Semaphore::new(limit));
            loop {
                let slot = slots.clone().acquire_owned().await.unwrap();
                let mut stream = listener.accept().await.unwrap().0;
                let (decide, log) = (decide.clone(), log.clone());
                tokio::spawn(async move {
                    let _slot = slot;
                    serve(&mut stream, &*decide, &log).await
                });
            }
        });
        Self { port, heads }
    }

    /// 收到的全部 CONNECT 报文头。
    pub fn heads(&self) -> Vec<String> {
        self.heads.lock().unwrap().clone()
    }

    /// 依次要求接通的目标。
    pub fn targets(&self) -> Vec<String> {
        self.heads().iter().map(|head| path(head).to_owned()).collect()
    }
}

async fn serve(stream: &mut TcpStream, decide: impl Fn(&str) -> Tunnel, log: &Mutex<Vec<String>>) -> Option<()> {
    let head = read_head(stream).await?;
    log.lock().unwrap().push(head.clone());
    match decide(path(&head)) {
        Tunnel::Open(port) => {
            let mut upstream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            stream.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await.ok()?;
            copy_bidirectional(stream, &mut upstream).await.ok()?;
        }
        Tunnel::Reply(reply) => stream.write_all(reply.as_bytes()).await.ok()?,
        Tunnel::Hang => std::future::pending().await,
    }
    Some(())
}

/// 逐字节读到空行，不会多取后面的内容。对端离开时没有结果。
async fn read_head(stream: &mut (impl AsyncReadExt + Unpin)) -> Option<String> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.ok()?);
    }
    Some(String::from_utf8(head).unwrap())
}

async fn listen() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}
