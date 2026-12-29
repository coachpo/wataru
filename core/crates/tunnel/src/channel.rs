//! 转发两端的统一视图：隧道，或本地应用与目标站点的 TCP 连接。

use crate::{frame::SEND_PAYLOAD, link::Tunnel, meter::Meter, proto::Exact};
use bytes::{Buf, Bytes, BytesMut};
use socket2::SockRef;
use std::{
    cell::RefCell,
    io,
    net::Shutdown,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpStream, sync::Notify};
use wataru_base::{
    Fault, Result,
    clock::{Tick, Timer, within},
    service::Slot,
    sock,
};

/// 转入隧道时恰好编码成四个装满的帧，不留下零头。
const READ_SIZE: usize = 4 * SEND_PAYLOAD;
/// 单次写出的上限。
///
/// Linux 依据每轮读取中首段之后的数据量放大接收窗口。攒成大段写出时，读一块停一下的应用可能一直
/// 得不到更大的窗口，每次停顿之后只有约 90 KiB 可读。
const WRITE_SIZE: usize = 16 * 1024;

thread_local! {
    // 按实际读到的长度复制，排队中的小块不会各自占住整块读缓冲。
    static SCRATCH: RefCell<Vec<u8>> = RefCell::new(vec![0; READ_SIZE]);
}

/// TCP 连接。同一方向同时只能有一处等待。
pub struct Tcp {
    stream: TcpStream,
    /// 放在套接字之后，释放时才标记关闭。普通 HTTP 请求可能仍在等待上传或按序写出。
    meter: TcpMeter,
    /// 协商阶段多读到的字节，先于后续数据交付。
    early: Mutex<BytesMut>,
    half: Mutex<Half>,
    /// `half` 中的状态有变化。
    changed: Notify,
    /// 连接关闭时归还的接入名额。放在最后，套接字先于它释放。
    _slot: Option<Slot>,
}

#[derive(Default)]
struct TcpMeter(Arc<Meter>);

impl Drop for TcpMeter {
    fn drop(&mut self) {
        self.0.close();
    }
}

struct Half {
    heard: Tick,
    write_ended: bool,
    /// 对端正常结束了它的方向，并且数据已经取完。
    read_ended: bool,
    /// 写入失败的原因。
    refusal: Option<Fault>,
    /// 读取已经得知连接失效。
    lost: bool,
}

impl Tcp {
    pub fn new(stream: TcpStream) -> Self {
        Self::with_early(stream, BytesMut::new())
    }

    pub fn with_early(stream: TcpStream, early: BytesMut) -> Self {
        Self {
            stream,
            meter: TcpMeter::default(),
            early: Mutex::new(early),
            half: Mutex::new(Half {
                heard: Tick::now(),
                write_ended: false,
                read_ended: false,
                refusal: None,
                lost: false,
            }),
            changed: Notify::new(),
            _slot: None,
        }
    }

    /// 由这条连接持有接入名额，直到它关闭。
    pub fn holding(self, slot: Slot) -> Self {
        Self { _slot: Some(slot), ..self }
    }

    pub fn stream(&self) -> &TcpStream {
        &self.stream
    }

    /// 等到首个字节并返回它，不取走。对端没有发送任何数据就结束时返回 `None`。
    pub async fn first(&self) -> Result<Option<u8>> {
        let first = || self.early.lock().expect("预读缓冲锁").first().copied();
        if first().is_none() {
            let received = self.receive().await?;
            self.early.lock().expect("预读缓冲锁").extend_from_slice(&received);
        }
        Ok(first())
    }

    fn half(&self) -> std::sync::MutexGuard<'_, Half> {
        self.half.lock().expect("半关闭状态锁")
    }

    fn update(&self, change: impl FnOnce(&mut Half)) {
        change(&mut self.half());
        self.changed.notify_waiters();
    }

    async fn until(&self, reached: impl Fn(&Half) -> bool) {
        loop {
            let changed = self.changed.notified();
            if reached(&self.half()) {
                return;
            }
            changed.await;
        }
    }

    /// 读取一段数据，对端正常结束后返回 `None`。取消安全。
    pub async fn read(&self) -> Result<Option<Bytes>> {
        let early = std::mem::take(&mut *self.early.lock().expect("预读缓冲锁"));
        let chunk = if early.is_empty() { self.receive().await? } else { early.freeze() };
        if chunk.is_empty() {
            self.update(|half| half.read_ended = true);
            self.meter().end_read();
            return Ok(None);
        }
        self.half().heard = Tick::now();
        self.meter().add_down(chunk.len());
        Ok(Some(chunk))
    }

    async fn receive(&self) -> Result<Bytes> {
        loop {
            self.stream.readable().await?;
            let received = SCRATCH.with_borrow_mut(|scratch| {
                self.stream.try_read(scratch).map(|count| Bytes::copy_from_slice(&scratch[..count]))
            });
            match received {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => {
                    self.half().lost = true;
                    return Err(error.into());
                }
                // 系统只报告一次复位。写入先取走之后，读取会像正常结束一样返回。
                // EPIPE 除外：它表示对端先结束了自己的方向，然后才复位。
                Ok(data) if data.is_empty() => {
                    return match self.refusal() {
                        Some(fault) if !fault.is("EPIPE") => Err(fault),
                        _ => Ok(data),
                    };
                }
                Ok(data) => return Ok(data),
            }
        }
    }

    /// 写入失败的原因。只是写得慢不算。
    pub fn refusal(&self) -> Option<Fault> {
        self.half().refusal.clone()
    }

    /// 等到对端复位。对端正常结束自己的方向之后，复位只说明它不再接收，到写入失败才算。
    pub async fn broken(&self) {
        let reset = async {
            sock::broken(&self.stream).await;
            if self.half().read_ended {
                std::future::pending().await
            }
        };
        tokio::select! {
            () = self.until(|half| half.refusal.is_some()) => {}
            () = reset => {}
        }
    }

    /// 写完整段数据。给出 `stall` 时，期限内没有写出任何字节即失败。
    pub async fn write(&self, data: Bytes, stall: Option<Duration>) -> Result<()> {
        self.write_with_progress(data, stall, || {}).await
    }

    /// 同 `write`，每次向 TCP 写出非空的一段就报告进展，不等整段数据写完。
    pub async fn write_with_progress(
        &self,
        mut data: Bytes,
        stall: Option<Duration>,
        mut progress: impl FnMut(),
    ) -> Result<()> {
        while !data.is_empty() {
            match self.stream.try_write(&data[..data.len().min(WRITE_SIZE)]) {
                Ok(count) => {
                    data.advance(count);
                    self.meter().add_up(count);
                    if count > 0 {
                        progress();
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let writable = self.stream.writable();
                    match stall {
                        Some(limit) => {
                            let ready = within(limit, writable).await;
                            ready.ok_or_else(|| stalled("TCP 写入背压未解除", limit))??;
                        }
                        None => writable.await?,
                    }
                }
                Err(error) => {
                    let fault = Fault::from(error);
                    self.update(|half| half.refusal = half.refusal.take().or_else(|| Some(fault.clone())));
                    return Err(fault);
                }
            }
        }
        Ok(())
    }

    /// 已写出的数据之后发送 FIN，之后仍可读取。
    pub fn finish(&self) -> Result<()> {
        self.update(|half| (half.write_ended, half.heard) = (true, Tick::now()));
        self.meter().end_write();
        match SockRef::from(&self.stream).shutdown(Shutdown::Write) {
            Err(error) if error.kind() != io::ErrorKind::NotConnected => Err(error.into()),
            _ => Ok(()),
        }
    }

    /// 我方发送 FIN 后，对端持续 `stall` 没有数据时返回。对端已结束则不返回。
    pub async fn lagging(&self, stall: Duration) -> Fault {
        self.until(|half| half.write_ended).await;
        let mut timer = Timer::after(stall);
        loop {
            timer.expired().await;
            let (idle, ended) = {
                let half = self.half();
                (half.heard.elapsed(), half.read_ended)
            };
            match stall.checked_sub(idle) {
                _ if ended => std::future::pending().await,
                None | Some(Duration::ZERO) => return stalled("半关闭后无数据进展", stall),
                Some(left) => timer.reset(left),
            }
        }
    }

    /// 等到已经写出的数据送达，最多 `limit`。连接已经失效时没有可以等待的数据。
    pub async fn drained(&self, limit: Duration) {
        let gone = {
            let half = self.half();
            half.lost || half.refusal.is_some()
        };
        if !gone {
            within(limit, sock::drained(&self.stream, limit)).await;
        }
    }

    /// 数据不完整时以 RST 关闭，让对端能分辨截断与正常结束。
    pub fn reset(self) {
        let write_ended = self.half().write_ended;
        sock::reset(self.stream, write_ended);
    }

    /// 写出最后的应答后尽快关闭。
    pub async fn close_with(self, last: &[u8]) {
        sock::finish(self.stream, last).await;
    }

    /// 放回多读到的字节，先于后续数据交付。
    pub fn put_back(&self, bytes: &[u8]) {
        let mut early = self.early.lock().expect("预读缓冲锁");
        let rest = std::mem::take(&mut *early);
        early.extend_from_slice(bytes);
        early.extend_from_slice(&rest);
    }

    pub fn meter(&self) -> &Arc<Meter> {
        &self.meter.0
    }
}

impl Exact for Tcp {
    async fn read_some(&self, limit: usize) -> Result<Bytes> {
        loop {
            {
                let mut early = self.early.lock().expect("预读缓冲锁");
                if !early.is_empty() {
                    let count = limit.min(early.len());
                    return Ok(early.split_to(count).freeze());
                }
            }
            let more = self.receive().await?;
            if more.is_empty() {
                return Err(Fault::plain("连接在读取完成前关闭"));
            }
            self.early.lock().expect("预读缓冲锁").extend_from_slice(&more);
        }
    }
}

fn stalled(reason: &str, limit: Duration) -> Fault {
    Fault::timed_out(format!("{reason}（{}ms）", limit.as_millis()))
}

/// 可独立结束两个方向的一端。
pub enum Channel {
    Tunnel(Tunnel),
    Tcp(Tcp),
}

impl Channel {
    pub async fn read(&self) -> Result<Option<Bytes>> {
        match self {
            Self::Tunnel(tunnel) => tunnel.read().await,
            Self::Tcp(tcp) => tcp.read().await,
        }
    }

    /// 写完整段数据，不设期限。
    pub async fn write(&self, data: Bytes) -> Result<()> {
        self.write_with_progress(data, || {}).await
    }

    /// 向 TCP 每次写入或向隧道一次交出非空数据时报告进展。等待可写不算进展。
    pub async fn write_with_progress(&self, data: Bytes, mut progress: impl FnMut()) -> Result<()> {
        match self {
            Self::Tunnel(tunnel) => {
                let empty = data.is_empty();
                tunnel.write(data).await?;
                if !empty {
                    progress();
                }
                Ok(())
            }
            Self::Tcp(tcp) => tcp.write_with_progress(data, None, progress).await,
        }
    }

    pub fn finish(&self) -> Result<()> {
        match self {
            Self::Tunnel(tunnel) => {
                tunnel.finish();
                Ok(())
            }
            Self::Tcp(tcp) => tcp.finish(),
        }
    }

    /// 不经读写也能得知的失败：隧道已失败，或 TCP 对端已复位。只收到 FIN 不算。
    /// 已经收到的数据和它们的结局仍由读取如实报告。
    pub async fn broken(&self) {
        match self {
            Self::Tunnel(tunnel) => drop(tunnel.failed().await),
            Self::Tcp(tcp) => tcp.broken().await,
        }
    }

    /// 不再接收数据的原因。
    pub fn refusal(&self) -> Option<Fault> {
        match self {
            Self::Tunnel(tunnel) => tunnel.failure(),
            Self::Tcp(tcp) => tcp.refusal(),
        }
    }

    /// 等到不再接收数据。
    pub async fn refused(&self) {
        match self {
            Self::Tunnel(tunnel) => drop(tunnel.failed().await),
            Self::Tcp(tcp) => tcp.until(|half| half.refusal.is_some()).await,
        }
    }

    /// 失败的原因。TCP 连接此后不能再读取。
    pub fn failure(&self) -> Fault {
        self.refusal().unwrap_or_else(|| match self {
            Self::Tunnel(_) => unreachable!("隧道失败时总有原因"),
            Self::Tcp(tcp) => sock::failure(&tcp.stream),
        })
    }

    /// 等到对端正常结束了它的方向，并且数据已经取完。
    pub async fn exhausted(&self) {
        match self {
            Self::Tunnel(tunnel) => tunnel.exhausted().await,
            Self::Tcp(tcp) => tcp.until(|half| half.read_ended).await,
        }
    }

    pub fn meter(&self) -> &Arc<Meter> {
        match self {
            Self::Tunnel(tunnel) => tunnel.meter(),
            Self::Tcp(tcp) => tcp.meter(),
        }
    }

    /// 结束写侧，丢弃剩余数据，等到连接释放。检查等有总预算的调用方也用此期限约束 TLS 收尾。
    pub async fn settle(self, limit: Duration) -> Result<()> {
        self.settle_with(limit, None).await
    }

    /// HTTP 响应已完整。`grace` 仅限制等源站 FIN 或 END 的时间；
    /// 对端已结束时，待写数据仍按进展计时，双向 END 后由驱动的 TLS 关闭期限收尾。
    pub async fn settle_response(self, grace: Duration, stall: Duration) -> Result<()> {
        self.settle_with(grace, Some(stall)).await
    }

    async fn settle_with(self, limit: Duration, response_stall: Option<Duration>) -> Result<()> {
        match self {
            Self::Tunnel(tunnel) => {
                if let Some(stall) = response_stall {
                    tunnel.guard_writes(stall, "隧道排空超时");
                }
                let mut ending = std::pin::pin!(tunnel.drain());
                if let Some(result) = within(limit, &mut ending).await {
                    return result;
                }
                if tunnel.received_end() {
                    if response_stall.is_some() {
                        return ending.await;
                    }
                    tunnel.destroy(stalled("隧道排空超时", limit));
                    return tunnel.closed().await;
                }
                // 只忽略自己发起的取消。驱动可能已经发现了其他错误，关闭时仍以首个原因为准。
                let stopped = Fault::aborted("不再等待对端结束");
                tunnel.destroy(stopped.clone());
                match tunnel.closed().await {
                    Err(fault) if fault == stopped => Ok(()),
                    result => result,
                }
            }
            Self::Tcp(tcp) => {
                let ending = async {
                    tcp.finish()?;
                    while tcp.read().await?.is_some() {}
                    Ok(())
                };
                within(limit, ending).await.unwrap_or(Ok(()))
            }
        }
    }

    /// 异常结束。隧道等到通知发完、连接释放才返回。
    pub async fn abort(self, reason: Fault) {
        match self {
            Self::Tunnel(tunnel) => {
                tunnel.destroy(reason);
                let _ = tunnel.closed().await;
            }
            Self::Tcp(tcp) => tcp.reset(),
        }
    }
}
