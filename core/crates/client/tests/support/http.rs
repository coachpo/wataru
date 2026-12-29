//! HTTP 代理测试的两端：能分辨 FIN 与 RST 的应用，能逐字节控制的源站，以及由测试决定何时应答的出口。

#![allow(dead_code, reason = "各测试文件只用到其中一部分")]

use crate::lab::{FIXTURES, TOKEN, TestEntry, identity, local, soon};
use serde_json::json;
use std::{
    fs,
    io::ErrorKind,
    net::SocketAddr,
    ops::{Deref, DerefMut},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpSocket, TcpStream},
    sync::mpsc,
    task::JoinHandle,
};
use wataru_base::{Fault, Target, config::Token, service::listen, sock};
use wataru_client::{connection::Local, http, open::Egress};
use wataru_routing::{Network, Options};
use wataru_tls::ServerTls;
use wataru_tunnel::{Tcp, Tunnel, handshake::admit, proto::read_target, proto::status};

pub const LONG: Duration = Duration::from_secs(10);
/// 确认“什么都没有发生”时等待的时间。
pub const PAUSE: Duration = Duration::from_millis(60);
/// 每个用例按整块和逐字节两种写法各跑一遍，结果必须相同。
pub const CUTS: [usize; 2] = [usize::MAX, 1];
/// 长内容只有开头和结尾这么多字节逐个写出，中间没有报文边界。
const EDGE: usize = 256;

/// 连接的结束方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    Fin,
    Reset,
}

/// 一条可以逐字节控制的 TCP 连接。
pub struct Wire {
    pub stream: TcpStream,
    /// 每次写入的最大长度。
    pub cut: usize,
    buffer: Vec<u8>,
    /// 写入时已经得知对端复位。系统只报告一次，之后的读取看起来像正常结束。
    broken: bool,
}

impl Wire {
    pub fn new(stream: TcpStream, cut: usize) -> Self {
        stream.set_nodelay(true).unwrap();
        Self { stream, cut, buffer: Vec::new(), broken: false }
    }

    pub async fn send(&mut self, bytes: impl AsRef<[u8]>) {
        assert!(self.try_send(bytes).await, "对端已经断开");
    }

    /// 对端可能不等收完就断开。返回是否全部写出。
    pub async fn try_send(&mut self, bytes: impl AsRef<[u8]>) -> bool {
        let bytes = bytes.as_ref();
        let (start, rest) = bytes.split_at(bytes.len().min(EDGE));
        let (middle, end) = rest.split_at(rest.len().saturating_sub(EDGE));
        let parts: Vec<&[u8]> = if self.cut < bytes.len() {
            start.chunks(self.cut).chain([middle]).chain(end.chunks(self.cut)).collect()
        } else {
            vec![bytes]
        };
        for part in parts {
            if soon(self.stream.write_all(part)).await.is_err() {
                self.broken = true;
                return false;
            }
            // 让对端先处理这一段。
            tokio::task::yield_now().await;
        }
        true
    }

    /// 一直写到对端不再接收，返回写出的长度。
    pub async fn fill_up(&mut self, bytes: &[u8]) -> usize {
        let mut sent = 0;
        while sent < bytes.len()
            && let Ok(ready) = tokio::time::timeout(PAUSE * 2, self.stream.writable()).await
        {
            ready.unwrap();
            match self.stream.try_write(&bytes[sent..]) {
                Ok(count) => sent += count,
                Err(error) => assert_eq!(error.kind(), ErrorKind::WouldBlock),
            }
        }
        sent
    }

    /// 只结束写侧。
    pub async fn finish(&mut self) {
        self.stream.shutdown().await.unwrap();
    }

    async fn fill(&mut self) -> Result<(), Ended> {
        match soon(self.stream.read_buf(&mut self.buffer)).await {
            Ok(0) if self.broken => Err(Ended::Reset),
            Ok(0) => Err(Ended::Fin),
            Ok(_) => Ok(()),
            Err(error) => {
                assert_eq!(error.kind(), ErrorKind::ConnectionReset);
                Err(Ended::Reset)
            }
        }
    }

    /// 读到 `mark` 为止，返回包括它在内的全部内容。
    pub async fn until(&mut self, mark: &str) -> String {
        loop {
            if let Some(at) = self.buffer.windows(mark.len()).position(|part| part == mark.as_bytes()) {
                let rest = self.buffer.split_off(at + mark.len());
                return text(&std::mem::replace(&mut self.buffer, rest));
            }
            if let Err(ended) = self.fill().await {
                panic!("等到 {mark:?} 之前连接以 {ended:?} 结束：{:?}", text(&self.buffer));
            }
        }
    }

    pub async fn take(&mut self, count: usize) -> Vec<u8> {
        while self.buffer.len() < count {
            self.fill().await.unwrap_or_else(|ended| panic!("只收到 {} 字节就 {ended:?}", self.buffer.len()));
        }
        let rest = self.buffer.split_off(count);
        std::mem::replace(&mut self.buffer, rest)
    }

    /// 接下来收到的恰好是 `expected`。
    pub async fn expect(&mut self, expected: &str) {
        let received = self.take(expected.len()).await;
        assert_eq!(text(&received), expected);
    }

    /// 读到连接结束。
    pub async fn rest(&mut self) -> (Vec<u8>, Ended) {
        loop {
            if let Err(ended) = self.fill().await {
                return (std::mem::take(&mut self.buffer), ended);
            }
        }
    }

    /// 不读取任何内容，等到对端复位。
    pub async fn until_reset(&mut self) {
        assert_eq!(soon(sock::failed(&self.stream)).await.code(), "ECONNRESET");
        self.broken = true;
    }

    /// 连接就此结束，没有更多内容。
    pub async fn ends(&mut self, expected: Ended) {
        let (rest, ended) = self.rest().await;
        assert_eq!((text(&rest), ended), (String::new(), expected));
    }

    /// 一小段时间内既没有内容也没有结束。
    pub async fn quiet(&mut self) {
        let more = tokio::time::timeout(PAUSE, self.stream.read_buf(&mut self.buffer)).await;
        assert!(more.is_err() && self.buffer.is_empty(), "不应收到内容：{:?}", text(&self.buffer));
    }

    pub fn reset(self) {
        sock::reset(self.stream, false);
    }
}

pub fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// 应用到入口的一条连接。
pub struct App {
    wire: Wire,
    session: JoinHandle<()>,
}

impl App {
    pub async fn open(lab: &TestEntry) -> Self {
        Self::with_cut(lab, usize::MAX).await
    }

    pub async fn with_cut(lab: &TestEntry, cut: usize) -> Self {
        let (stream, local) = local().await;
        Self::serve(lab, stream, local, cut)
    }

    /// 系统为响应提供的缓冲很小，应用不读，入口很快就写不动。
    pub async fn cramped(lab: &TestEntry) -> Self {
        const SMALL: u32 = 16 * 1024;
        let (near, far) = (TcpSocket::new_v4().unwrap(), TcpSocket::new_v4().unwrap());
        // 接入的连接沿用监听套接字的大小。
        near.set_send_buffer_size(SMALL).unwrap();
        near.bind(([127, 0, 0, 1], 0).into()).unwrap();
        let listener = near.listen(1).unwrap();
        far.set_recv_buffer_size(SMALL).unwrap();
        let (stream, accepted) = tokio::join!(far.connect(listener.local_addr().unwrap()), listener.accept());
        let (accepted, peer) = accepted.unwrap();
        let local = Local { tcp: Tcp::new(accepted), peer: peer.to_string(), check: None };
        Self::serve(lab, stream.unwrap(), local, usize::MAX)
    }

    /// 发给应用的方向已经堵死，入口一个字节也写不出去。
    pub async fn blocked(lab: &TestEntry) -> Self {
        let (stream, local) = local().await;
        let near = local.tcp.stream();
        while tokio::time::timeout(PAUSE * 2, near.writable()).await.is_ok() {
            let _ = near.try_write(&[0; 64 * 1024]);
        }
        Self::serve(lab, stream, local, usize::MAX)
    }

    fn serve(lab: &TestEntry, stream: TcpStream, local: Local, cut: usize) -> Self {
        sock::tune(local.tcp.stream());
        let session = tokio::spawn(http::serve(lab.entry.clone(), local));
        Self { wire: Wire::new(stream, cut), session }
    }

    /// 应用离开，不再收发。返回时入口已经释放这条连接和它的全部上游。
    pub async fn leave(self) {
        soon(self.depart()).await.unwrap();
    }

    /// 应用离开。返回的句柄在入口释放这条连接和它的全部上游之后完成。
    pub fn depart(self) -> JoinHandle<()> {
        self.wire.reset();
        self.session
    }

    /// 入口已经释放这条连接和它的全部上游。
    pub async fn released(self) {
        drop(self.wire);
        soon(self.session).await.unwrap();
    }
}

impl Deref for App {
    type Target = Wire;

    fn deref(&self) -> &Wire {
        &self.wire
    }
}

impl DerefMut for App {
    fn deref_mut(&mut self) -> &mut Wire {
        &mut self.wire
    }
}

/// 逐条接受连接的源站。
pub struct Origin {
    pub port: u16,
    listener: TcpListener,
}

impl Origin {
    pub async fn start() -> Self {
        Self::bind("127.0.0.1:0").await.unwrap()
    }

    pub async fn bind(address: &str) -> std::io::Result<Self> {
        let listener = TcpListener::bind(address).await?;
        Ok(Self { port: listener.local_addr()?.port(), listener })
    }

    pub async fn next(&self) -> Wire {
        self.next_cut(usize::MAX).await
    }

    pub async fn next_cut(&self, cut: usize) -> Wire {
        Wire::new(soon(self.listener.accept()).await.unwrap().0, cut)
    }

    /// 接受一条连接并读完它的请求头。
    pub async fn request(&self) -> (Wire, String) {
        let mut wire = self.next().await;
        let head = wire.until("\r\n\r\n").await;
        (wire, head)
    }

    /// 一小段时间内没有新的连接。
    pub async fn untouched(&self) {
        assert!(tokio::time::timeout(PAUSE, self.listener.accept()).await.is_err(), "源站不应被访问");
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    pub fn get(&self, path: &str) -> String {
        format!("GET {} HTTP/1.1\r\nHost: h\r\n\r\n", self.url(path))
    }
}

/// 没有人监听的端口。
pub async fn unused_port() -> u16 {
    Origin::start().await.port
}

/// 源站的定长响应。带上 `Date`，入口就不会补写，应用收到的字节可以整体比较。
pub fn answer(body: &str) -> String {
    format!("HTTP/1.1 200 OK\r\nDate: now\r\nContent-Length: {}\r\n\r\n{body}", body.len())
}

/// 应用看到的 [`answer`]。
pub fn answered(body: &str) -> String {
    format!("HTTP/1.1 200 OK\r\nDate: now\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}", body.len())
}

/// 应用看到的最后一条 [`answer`]。
pub fn answered_last(body: &str) -> String {
    answered(body).replace("keep-alive", "close")
}

/// 入口自己的应答。
pub fn refusal(line: &str) -> String {
    format!("HTTP/1.1 {line}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
}

/// 有辨识度的正文，错位或重复都会使比较失败。
pub fn pattern(length: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9u32;
    let words = std::iter::repeat_with(|| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state.to_ne_bytes()
    });
    let mut bytes = words.take(length.div_ceil(4)).collect::<Vec<_>>().into_flattened();
    bytes.truncate(length);
    bytes
}

/// 期限都很宽裕的入口，用于不考察期限的用例。
pub fn patient(server: SocketAddr) -> TestEntry {
    TestEntry::with(server, TOKEN, None, LONG, LONG * 6)
}

/// 规则判为直连的入口：上游是到源站的普通 TCP 连接。
pub fn direct() -> TestEntry {
    let profile = json!({
        "routes": [{"id": "tcp", "endpointID": "exit", "kind": "tcp"}], "endpointID": "exit", "selectedRouteID": "tcp",
        "routePolicy": "locked", "policy": {"mode": "direct"}, "capture": {"mode": "manual"},
    });
    let mut lab = patient(([127, 0, 0, 1], 9).into());
    let entry = Arc::get_mut(&mut lab.entry).unwrap();
    let options =
        Options { common: entry.common.clone(), identity: Some(identity(TOKEN)), rules_file: None, notify: None };
    let network = Network::new(serde_json::from_value(profile).unwrap(), Vec::new(), options).unwrap();
    entry.egress = Egress::Network(network);
    lab
}

/// 路径各自对应一个目标主机。并行建立的隧道到达出口的先后不固定，接通之前只能靠主机分辨是哪条请求。
pub fn host(path: &str) -> String {
    format!("h{}.test", &path[1..])
}

/// 由测试逐条控制的出口。
pub struct Gateway {
    pub address: SocketAddr,
    sessions: mpsc::UnboundedReceiver<Session>,
    /// 已经到达、还没有被 [`Gateway::to`] 要到的隧道。
    waiting: Vec<Session>,
    connections: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

/// 已认证并收到目标的一条隧道，此时还没有应答 RESULT。
pub struct Session {
    pub tunnel: Tunnel,
    pub target: Target,
    buffer: Vec<u8>,
}

impl Gateway {
    pub async fn start(heartbeat: Duration) -> Self {
        let read = |name: &str| fs::read(format!("{FIXTURES}/{name}")).unwrap();
        let tls = ServerTls::new(&read("tls-server.pem"), &read("tls-server-key.pem")).unwrap();
        let listening = listen("127.0.0.1", 0).await.unwrap();
        let address = listening.address;
        let (sender, sessions) = mpsc::unbounded_channel();
        let connections = Arc::new(AtomicUsize::new(0));
        let count = connections.clone();
        let task = tokio::spawn(async move {
            loop {
                let (stream, _) = listening.socket.accept().await.unwrap();
                count.fetch_add(1, SeqCst);
                sock::tune(&stream);
                let (tls, sender) = (tls.clone(), sender.clone());
                tokio::spawn(async move {
                    let (tls, _) = tls.accept(stream).await?;
                    let token = Token::parse(TOKEN).unwrap();
                    let tunnel = admit(tls, &token, heartbeat, LONG).await?;
                    let target = read_target(&tunnel).await?;
                    let _ = sender.send(Session { tunnel, target, buffer: Vec::new() });
                    Ok::<_, Fault>(())
                });
            }
        });
        Self { address, sessions, waiting: Vec::new(), connections, task }
    }

    /// 下一条到达的隧道。
    pub async fn next(&mut self) -> Session {
        assert!(self.waiting.is_empty(), "还有没认领的隧道");
        soon(self.sessions.recv()).await.unwrap()
    }

    /// 为 `path` 这条请求建立的隧道，与到达的先后无关。
    pub async fn to(&mut self, path: &str) -> Session {
        let host = host(path);
        loop {
            if let Some(at) = self.waiting.iter().position(|session| session.target.host == host) {
                return self.waiting.remove(at);
            }
            self.waiting.push(soon(self.sessions.recv()).await.unwrap());
        }
    }

    /// 已接受的连接数，包括还没完成认证的。
    pub fn connections(&self) -> usize {
        self.connections.load(SeqCst)
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Session {
    /// 目标已接通。
    pub fn grant(&self) {
        self.send([status::OK]);
        self.tunnel.monitor();
    }

    /// 拒绝目标并正常结束。
    pub async fn refuse(self, code: u8) {
        self.send([code]);
        self.tunnel.settle(LONG).await;
    }

    pub fn send(&self, bytes: impl AsRef<[u8]>) {
        self.tunnel.push(bytes.as_ref().to_vec()).unwrap();
    }

    pub async fn until(&mut self, mark: &str) -> String {
        loop {
            if let Some(at) = self.buffer.windows(mark.len()).position(|part| part == mark.as_bytes()) {
                let rest = self.buffer.split_off(at + mark.len());
                return text(&std::mem::replace(&mut self.buffer, rest));
            }
            let chunk = soon(self.tunnel.read()).await.unwrap().expect("隧道提前结束");
            self.buffer.extend_from_slice(&chunk);
        }
    }

    pub async fn take(&mut self, count: usize) -> Vec<u8> {
        while self.buffer.len() < count {
            let chunk = soon(self.tunnel.read()).await.unwrap().expect("隧道提前结束");
            self.buffer.extend_from_slice(&chunk);
        }
        let rest = self.buffer.split_off(count);
        std::mem::replace(&mut self.buffer, rest)
    }

    /// 对端没有正常结束就取消了隧道。
    pub async fn cancelled(&self) {
        let fault = soon(self.tunnel.failed()).await;
        assert!(fault.to_string().starts_with("隧道被截断"), "{fault}");
    }

    /// 发送完整的响应并正常结束。
    pub async fn reply(self, response: impl AsRef<[u8]>) {
        self.send(response);
        self.settled().await;
    }

    /// 双方都正常结束。
    pub async fn settled(self) {
        self.tunnel.finish();
        while let Some(rest) = soon(self.tunnel.read()).await.unwrap() {
            assert!(rest.is_empty(), "不应再有业务数据");
        }
        // 双向都已结束。入口不会为 TLS 收尾久等，最后的关闭方式不影响业务。
        let _ = soon(self.tunnel.closed()).await;
    }
}
