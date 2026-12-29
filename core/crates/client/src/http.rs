//! HTTP/1 代理：普通请求与 CONNECT。
//!
//! 每条普通请求独立选择目标、单独建链，任何情况下都不重发。响应按请求的顺序写回；连续的安全方法
//! 可以同时进行，其他方法独占连接，前一条完成后才开始。
//!
//! 一条连接的全部工作在同一个任务中推进：读取请求、处理请求、写出响应各是一个 future，返回时它们
//! 占用的上游都已释放。

mod exchange;
mod reply;
mod target;

use crate::{
    checks::Check,
    connection::{Ends, Local, ends},
    metrics::{Protocol, reject},
    open::{Entry, Opened, open},
};
use bytes::{Bytes, BytesMut};
use exchange::Request;
use reply::{End, Reply};
use std::{
    convert::Infallible,
    future::{pending, poll_fn},
    pin::{Pin, pin},
    sync::{Arc, Weak},
    task::Poll,
};
use tokio::{
    sync::{Semaphore, mpsc, watch},
    task::coop::consume_budget,
};
use wataru_base::{
    Fault, Result,
    addr::parse_authority,
    clock::sleep,
    config::HANDSHAKE,
    fault::TIMED_OUT,
    log::log,
    sock::{self, LINGER},
};
use wataru_http1::{Body, BodyReader, ESTABLISHED, HeadReader, RequestHead, error_response};
use wataru_tunnel::{Channel, Tcp, proto::status};

/// 一条连接上同时处理的请求数。
const MAX_ACTIVE: u32 = 4;
/// 请求地址、字段名和字段值的累计上限，也用于分块请求的尾部。
const HEAD_LIMIT: usize = 16 * 1024;
const BAD_TARGET: &str = "ERR_HTTP_TARGET";

/// 接管一条已判定为 HTTP 的本地连接，返回时连接与全部上游都已释放。
pub async fn serve(entry: Arc<Entry>, local: Local) {
    let Local { tcp, peer, check } = local;
    let tcp = Arc::new(tcp);
    let session = Session::new(&entry, &peer, &tcp, check.as_ref());
    let mut exchanges = Exchanges::default();
    let ending = session.converse(&tcp, &mut exchanges).await;
    // 普通请求到此为止，仍在途的全部取消。关闭连接不必等它们收尾。
    session.stop_after(0);
    let tcp = Arc::into_inner(tcp).expect("请求只在同步核对复位时借用应用连接");
    let closing = async {
        match ending {
            Ending::Close(last) => close(tcp, last).await,
            Ending::Truncated => {
                tokio::select! {
                    () = sock::drained(tcp.stream(), entry.common.stall) => {}
                    _ = discard(&tcp) => {}
                }
                tcp.reset();
            }
            Ending::Reset => tcp.reset(),
            Ending::Connect(head, early) => {
                tcp.put_back(&early);
                let local = Local { tcp, peer: peer.clone(), check: check.clone() };
                Box::pin(connect(&entry, local, &head)).await;
            }
        }
    };
    tokio::join!(closing, exchanges.finish());
}

/// 连接上的普通请求处理完之后做什么。
enum Ending {
    /// 写出最后的应答并正常关闭。
    Close(&'static [u8]),
    /// 最后写出的响应不完整。已经写出的内容送达之后复位。
    Truncated,
    /// 立即复位。
    Reset,
    /// 前面的响应都已写完，附带请求头之后已经到达的字节。
    Connect(Box<RequestHead>, BytesMut),
}

/// 停止读取请求的原因。
enum Stop {
    /// 应用不会再发请求。
    Done,
    /// 首条请求头迟迟没有收全。
    Late,
    /// 没有请求，空闲太久。
    Idle,
    /// 报文无法解析，或在中途结束。
    Invalid(Fault),
    /// 应用已离开。
    Gone(Fault),
    Connect(Box<RequestHead>, BytesMut),
}

impl From<Fault> for Stop {
    fn from(fault: Fault) -> Self {
        Self::Invalid(fault)
    }
}

/// 一条连接上各部分共用的状态。
struct Session<'a> {
    entry: &'a Entry,
    peer: &'a str,
    /// 上游的收尾可能晚于本地关闭或 CONNECT 接管，不延长应用套接字的寿命。
    client: Weak<Tcp>,
    ends: Option<Ends>,
    check: Option<&'a Arc<Check>>,
    /// 安全方法占一个名额，其他方法占全部名额。
    slots: Semaphore,
    /// 最后一条还能得到应答的请求。后面的不再开始，已经开始的取消。收发中置零表示立即复位。
    last: watch::Sender<u64>,
}

impl<'a> Session<'a> {
    fn new(entry: &'a Entry, peer: &'a str, tcp: &Arc<Tcp>, check: Option<&'a Arc<Check>>) -> Self {
        let (slots, last) = (Semaphore::new(MAX_ACTIVE as usize), watch::Sender::new(u64::MAX));
        Self { entry, peer, client: Arc::downgrade(tcp), ends: ends(tcp), check, slots, last }
    }

    fn reject(&self, protocol: Option<Protocol>, code: &str) {
        reject(self.entry.metrics.as_ref(), self.check, protocol, code);
    }

    /// 序号为 `sequence` 的响应写完后，连接不再继续使用。
    fn stop_after(&self, sequence: u64) {
        self.last.send_if_modified(|last| {
            let sooner = sequence < *last;
            *last = sequence.min(*last);
            sooner
        });
    }

    /// 等到这条请求不会再得到应答。
    async fn cancelled(&self, sequence: u64) -> Fault {
        let _ = self.last.subscribe().wait_for(|last| *last < sequence).await;
        Fault::aborted("应用已取消请求")
    }

    /// 外层负责监听复位，但一次轮询内可以有多条建链完成。交接前还要核对套接字：
    /// 若这里先取走系统错误，必须同步撤销全部请求，不能让下一次读取把它当作 FIN。
    async fn opening_cancelled(&self, sequence: u64) -> Fault {
        let mut cancelled = pin!(self.cancelled(sequence));
        poll_fn(|cx| {
            if let Some(tcp) = self.client.upgrade()
                && let Err(fault) = sock::check_connected(tcp.stream())
            {
                self.stop_after(0);
                return Poll::Ready(fault);
            }
            cancelled.as_mut().poll(cx)
        })
        .await
    }

    /// 收发普通请求，直到连接应当关闭或改作隧道。返回时未完成的请求仍留在 `exchanges` 中。
    async fn converse<'s>(&'s self, tcp: &Tcp, exchanges: &mut Exchanges<'s>) -> Ending {
        let (start, mut started) = mpsc::unbounded_channel();
        let (line, replies) = mpsc::unbounded_channel();
        let mut limit = self.last.subscribe();
        let mut intake = pin!(self.read_requests(tcp, start, line));
        let mut output = pin!(write_replies(tcp, replies));
        let mut leftover = pin!(discard(tcp));
        let mut gone = pin!(sock::failed(tcp.stream()));
        let (mut reading, mut greeted) = (true, false);
        loop {
            // 先推进已经开始的请求，再开始新的，最后读取：同批到达的前一条决定关闭连接后，后面的不再开始；
            // 应用看到响应写完之后发来的内容，也不会被当成与它同时到达。
            let stop = tokio::select! {
                biased;
                fault = &mut gone => Stop::Gone(fault),
                () = exchanges.finish(), if !exchanges.is_empty() => continue,
                // 写出超时和归还名额可能发生在同一次轮询中。先判断连接能否继续，才能让出名额给 CONNECT。
                Ok(last) = limit.wait_for(|&last| last == 0 || (reading && last < u64::MAX)) => {
                    if *last == 0 {
                        return Ending::Reset;
                    }
                    reading = false;
                    continue;
                }
                Some(request) = started.recv() => {
                    greeted = true;
                    if request.sequence <= *self.last.borrow() {
                        exchanges.push(self.exchange(request));
                    }
                    continue;
                }
                Err(stop) = &mut intake, if reading => stop,
                ending = &mut output => match ending {
                    Ok(ending) => return ending,
                    Err(fault) => Stop::Gone(fault),
                },
                fault = &mut leftover, if !reading => Stop::Gone(fault),
            };
            match stop {
                Stop::Done => reading = false,
                Stop::Connect(head, early) => return Ending::Connect(head, early),
                Stop::Idle => return Ending::Close(b""),
                Stop::Late => {
                    log(format_args!("拒绝 {}: 握手超时（{}ms）", self.peer, HANDSHAKE.as_millis()));
                    self.reject(None, TIMED_OUT);
                    return Ending::Close(b"");
                }
                Stop::Invalid(fault) => {
                    self.reject(Some(Protocol::Http), fault.code());
                    log(format_args!("拒绝 [HTTP]: {fault}"));
                    // 还有响应没写完时，这里的 400 会被当成它的一部分。
                    let busy = self.slots.available_permits() < MAX_ACTIVE as usize;
                    return if busy { Ending::Reset } else { Ending::Close(error_response(400)) };
                }
                Stop::Gone(fault) => {
                    // 在途请求各自记录取消，空闲时离开不是一次新的拒绝。
                    if !greeted {
                        self.reject(Some(Protocol::Http), fault.code());
                    }
                    log(format_args!("中断 [HTTP]: {fault}"));
                    return Ending::Reset;
                }
            }
        }
    }

    /// 依次读取并解析请求，直到不再需要读取。
    ///
    /// 只要没有已解析但还不能开始的请求就继续读，这样后面的错误才能及时中断连接；一旦有就停读，
    /// 不能把后面的内容都收进内存。
    async fn read_requests<'s>(
        &'s self,
        tcp: &Tcp,
        start: mpsc::UnboundedSender<Request<'s>>,
        line: mpsc::UnboundedSender<Arc<Reply>>,
    ) -> Result<Infallible, Stop> {
        let mut input = BytesMut::new();
        let mut heads = HeadReader::new(Some(HEAD_LIMIT));
        let mut sequence = 0;
        loop {
            sequence += 1;
            let head = loop {
                if let Some(head) = heads.request(&mut input)? {
                    break head;
                }
                let more = tokio::select! {
                    biased;
                    more = fill(tcp, &mut input) => more?,
                    stop = self.idle(sequence == 1) => return Err(stop),
                };
                if !more {
                    heads.finish()?;
                    return Err(Stop::Done);
                }
            };
            let safe = matches!(&head.method[..], "GET" | "HEAD" | "OPTIONS" | "TRACE");
            let permit = self.slots.acquire_many(if safe { 1 } else { MAX_ACTIVE }).await;
            let permit = permit.expect("名额不会关闭");
            if head.method == "CONNECT" {
                return Err(Stop::Connect(Box::new(head), input));
            }
            let last = !head.keep_alive;
            let mut reader = BodyReader::new(head.framing, Some(HEAD_LIMIT));
            let (upload, body) = mpsc::channel(1);
            let reply = Arc::new(Reply::new());
            let _ = line.send(reply.clone());
            let _ = start.send(Request { sequence, head, body, reply, permit });
            loop {
                let Some(item) = reader.next(&mut input)? else {
                    if !fill(tcp, &mut input).await? {
                        reader.finish()?;
                    }
                    continue;
                };
                let end = matches!(item, Body::End(_));
                // 接收方提前离开，说明连接已经确定要关闭。
                upload.send(item).await.map_err(|_| Stop::Done)?;
                if end {
                    break;
                }
            }
            if last {
                return Err(Stop::Done);
            }
        }
    }

    /// 等待请求头超过期限。首条请求头受握手期限约束，之后只在没有在途请求时计时。
    async fn idle(&self, first: bool) -> Stop {
        if first {
            sleep(HANDSHAKE).await;
            return Stop::Late;
        }
        let _all = self.slots.acquire_many(MAX_ACTIVE).await;
        sleep(self.entry.common.stall).await;
        Stop::Idle
    }
}

/// 按请求顺序写出响应。没有后续响应时正常关闭。
async fn write_replies(tcp: &Tcp, mut line: mpsc::UnboundedReceiver<Arc<Reply>>) -> Result<Ending> {
    while let Some(reply) = line.recv().await {
        match reply.write_to(tcp).await? {
            End::Next => {}
            End::Close => break,
            End::Reset => return Ok(Ending::Truncated),
        }
    }
    Ok(Ending::Close(b""))
}

/// 不再解析之后，继续读掉应用发来的内容：它可能发完才开始读响应，停止接收会使双方互相等待。
///
/// 应用离开时返回原因。复位只报告一次，由这里读到之后，等待它的其他地方就看不到了。
async fn discard(tcp: &Tcp) -> Fault {
    loop {
        match tcp.read().await {
            // 应用可能不停地发送，不能因此耽误写出响应。
            Ok(Some(_)) => consume_budget().await,
            Ok(None) => pending().await,
            Err(fault) => return fault,
        }
    }
}

/// 读取一段应用数据，应用结束写侧时返回 `false`。
async fn fill(tcp: &Tcp, input: &mut BytesMut) -> Result<bool, Stop> {
    extend(input, tcp.read()).await.map_err(Stop::Gone)
}

/// 把下一段数据接在还没解析的内容之后，没有更多数据时返回 `false`。
async fn extend(input: &mut BytesMut, more: impl Future<Output = Result<Option<Bytes>>>) -> Result<bool> {
    if input.is_empty() {
        // 解析完的内存立即释放，等待期间不占着缓冲。
        *input = BytesMut::new();
    }
    let Some(chunk) = more.await? else { return Ok(false) };
    if input.is_empty() {
        *input = chunk.into();
    } else {
        input.extend_from_slice(&chunk);
    }
    Ok(true)
}

const fn gateway_status(code: u8) -> u16 {
    if code == status::TTL_EXPIRED { 504 } else { 502 }
}

/// 写出最后的应答，结束写侧，再读掉应用仍在发送的内容。
///
/// 立即关闭会让还在上传的应用收到 RST，读不到这段应答。
async fn close(tcp: Tcp, last: &'static [u8]) {
    if tcp.write(Bytes::from_static(last), Some(LINGER)).await.is_ok() {
        let _ = Channel::Tcp(tcp).settle(LINGER).await;
    }
}

/// 建立 CONNECT 隧道。此后不再解析 HTTP。
async fn connect(entry: &Entry, local: Local, head: &RequestHead) {
    let Some(target) = parse_authority(&head.target, Some(443)) else {
        reject(entry.metrics.as_ref(), local.check.as_ref(), Some(Protocol::Connect), BAD_TARGET);
        return close(local.tcp, error_response(400)).await;
    };
    let origin = local.origin(Protocol::Connect);
    let opened = open(entry, origin, &target.clone().into(), local.gone()).await;
    let Opened { channel, flow } = match opened {
        Ok(opened) => opened,
        Err(refused) => return close(local.tcp, error_response(gateway_status(refused.status))).await,
    };
    // 前面的响应可能还占满发送缓冲。应答没有写完就不能转发，否则应用收到的字节会错位。
    if let Err(fault) = local.tcp.write(Bytes::from_static(ESTABLISHED), Some(entry.common.stall)).await {
        log(format_args!("中断 [CONNECT] {} → {target}: {fault}", local.peer));
        flow.interrupted(&fault);
        local.tcp.reset();
        return channel.abort(fault).await;
    }
    log(format_args!("隧道 [CONNECT] {} → {target}", local.peer));
    local.relay(entry, channel, &flow, Protocol::Connect, &target).await;
}

/// 进行中的请求，以及已经完成、仍在等上游关闭的请求。
#[derive(Default)]
struct Exchanges<'a>(Vec<Pin<Box<dyn Future<Output = ()> + Send + 'a>>>);

impl<'a> Exchanges<'a> {
    fn push(&mut self, exchange: impl Future<Output = ()> + Send + 'a) {
        self.0.push(Box::pin(exchange));
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// 推进到全部结束。
    async fn finish(&mut self) {
        poll_fn(|cx| {
            self.0.retain_mut(|exchange| exchange.as_mut().poll(cx).is_pending());
            if self.0.is_empty() { Poll::Ready(()) } else { Poll::Pending }
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::{
        io::AsyncWriteExt,
        net::{TcpListener, TcpStream},
    };
    use wataru_base::clock::within;

    /// 系统只报告一次复位。读取先遇到它时如果不算离开，连接和上游要到期限才会释放。
    #[tokio::test]
    async fn a_reset_found_while_discarding_means_the_application_left() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (app, local) = tokio::join!(TcpStream::connect(listener.local_addr().unwrap()), listener.accept());
        let (mut app, tcp) = (app.unwrap(), Tcp::new(local.unwrap().0));
        app.write_all(b"more").await.unwrap();
        sock::reset(app, false);
        let left = within(Duration::from_secs(10), discard(&tcp)).await.expect("应当得知应用已经离开");
        assert_eq!(left.code(), "ECONNRESET");
    }
}
