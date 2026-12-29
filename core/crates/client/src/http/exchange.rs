//! 一条普通请求：选择目标、建链、双向转发，直到响应写完且请求体读完。

use super::{
    BAD_TARGET, Session, extend, gateway_status,
    reply::{BUFFER, End, Reply},
    target,
};
use crate::{
    metrics::{Flow, Protocol},
    open::{Opened, Origin, open},
};
use bytes::BytesMut;
use std::{
    mem,
    pin::{Pin, pin},
    sync::Arc,
    time::Duration,
};
use tokio::sync::{Notify, SemaphorePermit, mpsc};
use wataru_base::{
    Fault, Result,
    fault::{ABORTED, TIMED_OUT},
    log::log,
    sock::LINGER,
};
use wataru_http1::{Body, BodyReader, BodyWriter, Expect, HeadReader, RequestHead, request_out, response_out};
use wataru_tunnel::Channel;

/// 源站没有给出完整的响应。
const INCOMPLETE: &str = "ERR_INCOMPLETE_RESPONSE";
/// 响应收全后等待源站结束连接的时间。它的 FIN 通常紧跟在响应之后，不等的话出口会把每条请求都记成中断；
/// 不肯关闭的源站也不能因此一直占着出口名额。
const SETTLE: Duration = Duration::from_millis(100);
/// 分块写法在数据之外多出的长度，预留后不必为它扩容。
const CHUNK_MARGIN: usize = 32;

/// 获准开始的一条请求。
pub struct Request<'a> {
    /// 在本连接上的序号，从 1 开始。
    pub sequence: u64,
    pub head: RequestHead,
    /// 请求体。交出 `Body::End` 之后发送端关闭。
    pub body: mpsc::Receiver<Body>,
    pub reply: Arc<Reply>,
    pub permit: SemaphorePermit<'a>,
}

struct Upstream {
    channel: Channel,
    flow: Flow,
    /// 应用与目标的地址，用于日志。
    route: String,
    /// 发给源站的 Host。
    host: String,
}

enum Failure {
    /// 应用已经离开，或者前面的响应已经结束了连接。
    Cancelled,
    /// 持续没有进展。
    Stalled,
    /// 上游中断，或者源站的应答无法解析。
    Broken(Fault),
}

impl Session<'_> {
    /// 处理一条请求。名额在响应写完、请求体读完后归还，之后可能仍要等上游关闭才返回。
    pub async fn exchange(&self, request: Request<'_>) {
        let Request { sequence, head, mut body, reply, permit } = request;
        if head.expect == Expect::Continue {
            reply.invite();
        }
        // 建链的状态远大于转发，用完即释放。
        let upstream = match Box::pin(self.open(sequence, &head)).await {
            Ok(upstream) => upstream,
            Err(status) => {
                self.refuse(sequence, &reply, status);
                // 应答很短，但前面的响应可能还堵在发送缓冲里，等待同样要有期限。
                if let Err(Failure::Stalled) = self.drive(sequence, &reply, pin!(delivered(&reply, &mut body))).await {
                    self.stop_after(0);
                }
                return;
            }
        };
        let Upstream { channel, flow, route, host } = upstream;
        let stalled = || {
            let limit = self.entry.limits().stall.as_millis();
            log(format_args!("失败 [HTTP] {route}: 请求无进展（{limit}ms）"));
            flow.response_failed(TIMED_OUT);
        };

        let outcome = {
            let transfer = Transfer { channel: &channel, head: &head, host: &host, reply: &reply };
            self.drive(sequence, &reply, pin!(flow.signal().attempt(transfer.run(&mut body)))).await
        };
        let complete = outcome.is_ok();
        match outcome {
            Ok(end) => {
                reply.finish(end);
                if end == End::Close {
                    self.stop_after(sequence);
                }
            }
            Err(Failure::Broken(fault)) => {
                log(format_args!("中断 [HTTP] {route}: {fault}"));
                flow.response_failed(INCOMPLETE);
                self.refuse(sequence, &reply, 502);
            }
            Err(Failure::Stalled) => {
                stalled();
                if reply.is_exposed() {
                    self.stop_after(0);
                } else {
                    self.refuse(sequence, &reply, 504);
                }
            }
            Err(Failure::Cancelled) => {}
        }

        // 上游应答完整不等于已交给应用。排队或写出期间仍可能撤销，不能把等待 TLS 收尾
        // 的驱动留到存活期限。已经写完的响应则按正常关闭处理。
        let settling = match &channel {
            Channel::Tunnel(tunnel) if complete && flow.check().is_none() => Some(tunnel.observer()),
            _ => None,
        };
        tokio::join!(release(channel, complete, &flow, &route, self.entry.limits().stall), async {
            let outcome = self.drive(sequence, &reply, pin!(delivered(&reply, &mut body))).await;
            if outcome.is_err()
                && !reply.is_written()
                && let Some(tunnel) = settling
            {
                tunnel.destroy(Fault::aborted("HTTP 响应未能交付"));
            }
            match outcome {
                Err(Failure::Stalled) => {
                    stalled();
                    self.stop_after(0);
                }
                // 响应已经写完，只是不再等剩余的上传，不算取消。
                Err(_) if !reply.is_written() => flow.response_failed(ABORTED),
                _ => {}
            }
            drop(permit);
        });
    }

    /// 选择目标并建链。失败时返回应答给应用的状态码。
    async fn open(&self, sequence: u64, head: &RequestHead) -> Result<Upstream, u16> {
        if head.missing_host {
            return Err(400);
        }
        if head.expect == Expect::Unsupported {
            return Err(417);
        }
        let Some((target, host)) = target::parse(&head.target) else {
            self.reject(Some(Protocol::Http), BAD_TARGET);
            return Err(400);
        };
        let route = format!("{} → {target}", self.peer);
        let origin =
            Origin { peer: self.peer, ends: self.ends, check: self.check, protocol: Protocol::Http, applicant: self };
        let opened = open(self.entry, origin, &target.into(), self.cancelled(sequence)).await;
        let Opened { channel, flow } = opened.map_err(|refused| gateway_status(&refused))?;
        log(format_args!("隧道 [HTTP] {route}"));
        Ok(Upstream { channel, flow, route, host })
    }

    /// 得不到这条请求的完整响应。前面的响应照常写完，之后关闭连接。
    fn refuse(&self, sequence: u64, reply: &Reply, status: u16) {
        reply.fail(status);
        self.stop_after(sequence);
    }

    /// 推进 `work`，直到完成、请求被取消或持续没有进展。
    async fn drive<T>(
        &self,
        sequence: u64,
        reply: &Reply,
        work: Pin<&mut impl Future<Output = Result<T>>>,
    ) -> Result<T, Failure> {
        tokio::select! {
            biased;
            _ = self.cancelled(sequence) => Err(Failure::Cancelled),
            result = work => result.map_err(Failure::Broken),
            () = reply.stalled(self.entry.limits().stall) => Err(Failure::Stalled),
        }
    }
}

/// 等到响应写完且请求体读完。应用可能要发完请求才开始读响应，两者必须同时进行。
async fn delivered(reply: &Reply, body: &mut mpsc::Receiver<Body>) -> Result<()> {
    tokio::join!(reply.written(), drain(reply, body));
    Ok(())
}

async fn drain(reply: &Reply, body: &mut mpsc::Receiver<Body>) {
    while body.recv().await.is_some() {
        reply.uploaded();
    }
}

/// 释放上游。响应不完整时取消，让出口立即断开源站。
///
/// 链路检查等出口释放名额再开始下一项，收尾不改变已经得出的检查结论。
async fn release(channel: Channel, complete: bool, flow: &Flow, route: &str, stall: Duration) {
    if flow.check().is_some() {
        let _ = channel.settle(LINGER).await;
    } else if !complete {
        channel.abort(Fault::aborted("请求已结束")).await;
    } else if let Err(fault) = channel.settle_response(SETTLE, stall).await {
        // HTTP 已经完整，只记录上游中断，不改写响应或取消后续请求。
        log(format_args!("中断 [HTTP] {route}: {fault}"));
        flow.interrupted(&fault);
    }
}

/// 一条请求与上游之间的双向转发。
struct Transfer<'a> {
    channel: &'a Channel,
    head: &'a RequestHead,
    host: &'a str,
    reply: &'a Reply,
}

impl Transfer<'_> {
    /// 源站可能边读边应答；明确拒收或写入失败后不能再等它接收，否则发完才读的应用和大响应会互相等待。
    async fn run(&self, body: &mut mpsc::Receiver<Body>) -> Result<End> {
        let rejected = Notify::new();
        let mut response = pin!(self.receive(&rejected));
        tokio::select! {
            biased;
            end = &mut response => return end,
            () = rejected.notified() => {}
            () = self.send(body) => {}
        }
        // 不再向源站写入，已交接的部分不会重发。沿用同一个响应读取进度。
        tokio::select! {
            biased;
            end = &mut response => end,
            () = drain(self.reply, body) => response.await,
        }
    }

    /// 写不进去不等于请求失败：源站可能已经应答并停止接收，结果由读取一侧判断。
    async fn send(&self, body: &mut mpsc::Receiver<Body>) {
        let mut out = BytesMut::new();
        let writer = request_out(self.head, self.host, &mut out);
        let mut invited = self.head.expect == Expect::Continue;
        loop {
            // 已经到达的正文与前面的内容一次写出，没有更多内容时必须先写完再等。
            let item = match body.try_recv() {
                Ok(item) => item,
                Err(_) => {
                    if !out.is_empty() {
                        let data = mem::take(&mut out).freeze();
                        if self.channel.write_with_progress(data, || self.reply.touch()).await.is_err() {
                            break;
                        }
                    }
                    let Some(item) = body.recv().await else { break };
                    item
                }
            };
            if invited {
                self.reply.uploaded();
                invited = false;
            }
            match item {
                Body::Data(data) => encode(writer, &data, &mut out),
                Body::End(trailers) => writer.end(&trailers, &mut out),
            }
        }
    }

    async fn receive(&self, rejected: &Notify) -> Result<End> {
        let mut input = BytesMut::new();
        let mut heads = HeadReader::new(None);
        let head = loop {
            if let Some(head) = heads.response(&mut input, &self.head.method)? {
                break head;
            }
            if !self.fill(&mut input).await? {
                return Err(Fault::new(INCOMPLETE, "源站没有返回响应"));
            }
        };
        let (writer, keep) = self.reply.start(|out| response_out(&head, self.head, out))?;
        // 413 明确拒收请求体；不能由错误类别推断拒收，错误详情也可能取决于余下的上传。
        if head.status == 413 {
            rejected.notify_one();
        }
        let mut body = BodyReader::new(head.framing, None);
        loop {
            // 只在确实还要读或排入更多正文时等余量。最后一段恰好填满队列，也得先认出 End 才能排空上传。
            let item = match body.next(&mut input)? {
                Some(item) => item,
                None => {
                    self.reply.room().await;
                    if self.fill(&mut input).await? {
                        continue;
                    }
                    body.finish()?
                }
            };
            match item {
                Body::Data(data) => {
                    for part in data.chunks(BUFFER) {
                        self.reply.room().await;
                        self.reply.push(|out| encode(writer, part, out));
                    }
                }
                Body::End(trailers) => {
                    self.reply.push(|out| writer.end(&trailers, out));
                    return Ok(if keep { End::Next } else { End::Close });
                }
            }
        }
    }

    /// 读取一段响应，对端正常结束时返回 `false`。
    async fn fill(&self, input: &mut BytesMut) -> Result<bool> {
        let more = extend(input, self.channel.read()).await?;
        self.reply.touch();
        Ok(more)
    }
}

fn encode(writer: BodyWriter, data: &[u8], out: &mut BytesMut) {
    out.reserve(data.len() + CHUNK_MARGIN);
    writer.data(data, out);
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };
    use wataru_base::{clock::within, sock};
    use wataru_tunnel::Tcp;

    async fn sockets() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (client, server) = tokio::join!(TcpStream::connect(listener.local_addr().unwrap()), listener.accept());
        (client.unwrap(), server.unwrap().0)
    }

    /// 应用可能要发完请求才开始读响应。等响应写出期间不能停止接收上传，否则双方互相等待。
    #[tokio::test]
    async fn the_rest_of_an_upload_is_read_while_the_response_waits() {
        let reply = Reply::new();
        reply.finish(End::Next);
        let (upload, mut body) = mpsc::channel(1);
        let sending = async {
            for _ in 0..10 {
                upload.send(Body::Data(vec![1; 1000].into())).await.unwrap();
            }
        };
        tokio::select! {
            _ = delivered(&reply, &mut body) => panic!("响应还没有写出"),
            () = sending => {}
        }
    }

    /// 直连时上游就是普通 TCP。
    struct Direct {
        channel: Channel,
        head: RequestHead,
        reply: Reply,
    }

    impl Direct {
        async fn new(request: &[u8]) -> (Self, TcpStream) {
            let (near, site) = sockets().await;
            let head = HeadReader::new(None).request(&mut request.into()).unwrap().unwrap();
            (Self { channel: Channel::Tcp(Tcp::new(near)), head, reply: Reply::new() }, site)
        }

        fn transfer(&self) -> Transfer<'_> {
            let Self { channel, head, reply } = self;
            Transfer { channel, head, host: "h", reply }
        }
    }

    // macOS 会自行扩大套接字缓冲，无法保证一段内容必须分几次才能写完。
    #[cfg(target_os = "linux")]
    mod progress {
        use super::*;
        use tokio::{net::TcpSocket, time};

        /// 每次确认又有一部分写入后才推进时间。尚未写完整段时，总耗时就已超过期限。
        async fn slow_reader(upload: bool) {
            let listener = TcpSocket::new_v4().unwrap();
            listener.set_recv_buffer_size(4096).unwrap();
            listener.bind(([127, 0, 0, 1], 0).into()).unwrap();
            let listener = listener.listen(1).unwrap();
            let sender = TcpSocket::new_v4().unwrap();
            sender.set_send_buffer_size(4096).unwrap();
            let (sender, receiver) = tokio::join!(sender.connect(listener.local_addr().unwrap()), listener.accept());
            let mut reader = receiver.unwrap().0;
            let tcp = Tcp::new(sender.unwrap());
            tcp.meter().start();
            let channel = Channel::Tcp(tcp);

            let request =
                format!("PUT http://h/ HTTP/1.1\r\nHost: h\r\nContent-Length: {BUFFER}\r\nConnection: close\r\n\r\n");
            let head = HeadReader::new(None).request(&mut request.as_bytes().into()).unwrap().unwrap();
            let reply = Reply::new();
            let payload = vec![7; BUFFER];
            let writing = async {
                if upload {
                    let (tx, mut body) = mpsc::channel(1);
                    tx.send(Body::Data(payload.clone().into())).await.unwrap();
                    let transfer = Transfer { channel: &channel, head: &head, host: "h", reply: &reply };
                    transfer.run(&mut body).await.unwrap();
                } else {
                    let Channel::Tcp(tcp) = &channel else { unreachable!() };
                    reply.push(|out| out.extend_from_slice(&payload));
                    reply.write_to(tcp).await.unwrap();
                }
            };
            let limit = Duration::from_secs(6);
            let reading = async {
                let expected = if upload { [request.as_bytes(), &payload].concat() } else { payload.clone() };
                let mut received = vec![0; expected.len()];
                reader.read_exact(&mut received[..1]).await.unwrap();
                let mut read = 1;
                for _ in 0..2 {
                    let written = channel.meter().up() as usize;
                    assert!(written < BUFFER, "已经写完整段");
                    time::pause();
                    time::advance(limit * 2 / 3).await;
                    time::resume();
                    // 比刚才已经写出的内容多读一个字节，确保期间至少又成功写入一次。
                    reader.read_exact(&mut received[read..=written]).await.unwrap();
                    read = written + 1;
                }
                reader.read_exact(&mut received[read..]).await.unwrap();
                assert!(received == expected);
            };
            tokio::select! {
                biased;
                () = reply.stalled(limit) => panic!("写入仍有进展"),
                () = writing => panic!("报文尚未结束"),
                () = reading => {}
            }
        }

        #[tokio::test]
        async fn partial_writes_to_the_application_refresh_the_limit() {
            slow_reader(false).await;
        }

        #[tokio::test]
        async fn partial_writes_to_the_origin_refresh_the_limit() {
            slow_reader(true).await;
        }
    }

    /// FIN 只能结束靠关闭定界的响应，复位则一律是截断。
    #[tokio::test]
    async fn direct_responses_are_judged_by_how_the_connection_ends() {
        for (response, resets, complete) in [
            ("HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nbody", false, true),
            ("HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nbody", false, false),
            ("HTTP/1.0 200 OK\r\n\r\nbody", false, true),
            ("HTTP/1.0 200 OK\r\n\r\nbody", true, false),
            ("", false, false),
        ] {
            let (direct, mut site) = Direct::new(b"GET http://h/ HTTP/1.1\r\nHost: h\r\n\r\n").await;
            let (_, mut body) = mpsc::channel(1);
            let origin = async {
                site.read_buf(&mut BytesMut::new()).await.unwrap();
                site.write_all(response.as_bytes()).await.unwrap();
                sock::reset(site, !resets);
            };
            let transfer = direct.transfer();
            let (end, ()) = tokio::join!(transfer.run(&mut body), origin);
            assert_eq!(end.is_ok(), complete, "{response:?} {end:?}");
        }
    }

    /// 源站中途复位，而发现它的是还在上传的一侧。靠关闭定界的响应不能因此变成完整的；
    /// 源站先正常结束、然后才因为不读上传而复位的，仍是完整的。
    #[tokio::test]
    async fn a_reset_seen_by_the_upload_does_not_change_how_the_response_ended() {
        for (finishes, resets) in [(false, true), (true, false), (true, true)] {
            let request = b"PUT http://h/ HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: chunked\r\n\r\n";
            let (direct, mut site) = Direct::new(request).await;
            let (mut app, local) = sockets().await;
            let local = Tcp::new(local);
            let (upload, mut body) = mpsc::channel(1);
            let transfer = direct.transfer();
            let origin = async {
                site.read_buf(&mut BytesMut::new()).await.unwrap();
                site.write_all(b"HTTP/1.0 200 OK\r\n\r\n").await.unwrap();
                site.write_all(&vec![7; BUFFER * 3 / 2]).await.unwrap();
                sock::drained(&site, Duration::from_secs(5)).await;
                if finishes {
                    site.shutdown().await.unwrap();
                }
                if resets {
                    sock::reset(site, false);
                    // 响应还没轮到写出，队列排满后停读，只有上传会碰到错误。
                    while direct.channel.refusal().is_none() {
                        let _ = upload.try_send(Body::Data(vec![1; 1000].into()));
                        tokio::task::yield_now().await;
                    }
                    // 只等响应已经写出才排空上传，会与发完才读的应用互相等待。
                    let rest = async {
                        for _ in 0..2 {
                            upload.send(Body::Data(vec![1; 1000].into())).await.unwrap();
                        }
                    };
                    within(Duration::from_secs(3), rest).await.expect("拒收后应排空上传");
                }
                let mut received = Vec::new();
                let _ = tokio::join!(direct.reply.write_to(&local), app.read_to_end(&mut received));
            };
            let end = tokio::select! {
                end = transfer.run(&mut body) => end,
                () = origin => unreachable!("响应还没有结束"),
            };
            // 先结束再复位时，macOS 不再报告结束，只报告复位，这时只能按截断处理。
            let ambiguous = finishes && resets && cfg!(target_os = "macos");
            assert!(end.is_ok() == finishes || ambiguous, "{end:?}");
        }
    }
}
