//! 已认证的隧道连接。
//!
//! 每条 TLS 连接由一个驱动任务独占：读、写、心跳和关闭互不等待，上层停读或停写都不影响
//! 对端判断存活。上层只通过 [`Tunnel`] 交换应用字节，看不到控制帧。
//!
//! 只有双向 END 都完成，TLS 结束才算正常关闭；其余任何提前结束都是截断，必须报错，
//! 不能让应用把不完整的数据当作完整内容。

use crate::{
    frame::{CANCEL_FRAME, CANCELLED, Decoder, END_FRAME, HEARTBEAT_FRAME, SEND_PAYLOAD, data_header},
    meter::Meter,
    proto::Exact,
};
use bytes::{Buf, Bytes, BytesMut};
use std::{
    any::Any,
    collections::VecDeque,
    future::poll_fn,
    net::SocketAddr,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
    task::{Context, Poll, Waker},
    time::Duration,
};
use tokio::net::TcpStream;
use tokio::{
    io::{AsyncBufRead, AsyncWrite},
    sync::Notify,
};
use wataru_base::{
    Abort, Fault, Result,
    clock::{Tick, Timer, within},
    sock::LINGER,
    tasks,
};
use wataru_tls::{Protocol, TlsStream, received};

/// 已解密但上层尚未取走的字节超过高水位时停读，降到低水位后恢复。
const INBOUND_HIGH: usize = 256 * 1024;
const INBOUND_LOW: usize = 64 * 1024;
/// 上层已交付但尚未交给 TLS 的字节上限。
const OUTBOUND_LIMIT: usize = 64 * 1024;
/// 已交给 TLS 但尚未写入系统的字节上限。帧只能整帧交付，写满后等全部排空再继续。
const RECORD_LIMIT: usize = 64 * 1024;

/// 双方各自声明的存活期限。
#[derive(Clone, Copy)]
pub struct Lifetime {
    pub own: Duration,
    pub peer: Duration,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Framing {
    /// DATA / END 分帧，应用可以单独结束一个方向。
    Frames,
    /// TLS 明文即应用字节，以 close_notify 结束。只用于本机桥上的数据报。
    Raw,
}

/// 隧道的应用侧。同一方向同时只能有一处等待。
///
/// 丢弃时若双向 END 尚未完成，按取消处理：通知对端释放资源，绝不补发 END。
pub struct Tunnel {
    shared: Arc<Shared>,
}

struct Shared {
    state: Mutex<State>,
    protocol: Protocol,
    /// 对端结束、失败或关闭。
    changed: Notify,
    meter: Arc<Meter>,
    peer: SocketAddr,
}

#[derive(Clone, Copy)]
enum Cancellation {
    Ordinary,
    /// 转发另一端失效，已送达前缀的交付期限包含 TLS 发送队列。
    Tail(Tick),
}

#[derive(Default)]
struct State {
    inbound: BytesMut,
    /// 仅协商阶段要求组成 OPEN / RESULT 的帧完整；流转发可以逐段交付。
    fragment: Option<(usize, Tick)>,
    paused: bool,
    received_end: bool,
    /// 上层已经读到对端的正常结束。
    exhausted: bool,
    outbound: VecDeque<Bytes>,
    queued: usize,
    local_end: bool,
    /// DATA 或 END 已入队但尚未交给底层套接字。
    draining: bool,
    /// 扩展和数据报设备没有另一侧的 TCP 读写任务替它们判断消费是否停滞。
    write_limit: Option<(Duration, &'static str)>,
    monitoring: bool,
    /// 出口正在解析、拨号或等待设备。建链任务可能晚于驱动和解析线程恢复轮询。
    opening: Option<Abort>,
    /// 已交接数据报会话只随调用方撤销，不再受临时拨号信号约束。
    packet_lifetime: Option<Abort>,
    /// 上层主动取消。
    cancellation: Option<Cancellation>,
    /// 上层已完成双向交接并离开，驱动不能再依赖上层的排空计时器。
    abandoned: bool,
    failure: Option<Fault>,
    /// 对端完整结束自己的方向之后关闭了 TLS。失败只影响我方未发完的数据，已收到的仍可读取。
    cut: bool,
    closed: bool,
    /// 随连接关闭释放。
    held: Vec<Box<dyn Any + Send>>,
    reader: Option<Waker>,
    writer: Option<Waker>,
    driver: Option<Waker>,
}

impl State {
    fn wait(slot: &mut Option<Waker>, cx: &Context<'_>) {
        match slot {
            Some(waker) => waker.clone_from(cx.waker()),
            None => *slot = Some(cx.waker().clone()),
        }
    }

    fn wake(slot: &mut Option<Waker>) {
        if let Some(waker) = slot.take() {
            waker.wake();
        }
    }

    fn check(&self) -> Result<()> {
        self.failure.clone().map_or(Ok(()), Err)
    }

    fn packet_active(&self) -> bool {
        !self.local_end && !self.received_end && self.failure.is_none() && !self.closed
    }

    /// 首个原因为准，之后的失败多半只是它的后果。
    fn fail(&mut self, fault: Fault) {
        self.cancel_opening();
        self.failure.get_or_insert(fault);
        Self::wake(&mut self.reader);
        Self::wake(&mut self.writer);
    }

    fn cancel_opening(&mut self) {
        if let Some(signal) = self.opening.take() {
            signal.abort(Fault::aborted("客户端已离开，取消目标连接"));
        }
    }
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        let mut state = self.state.lock().expect("隧道状态锁");
        // 后台监听负责唤醒空闲隧道；连续的读写和 END 不能等它得到调度才观察到撤销。
        if !state.closed
            && state.failure.is_none()
            && let Some(reason) = state.packet_lifetime.as_ref().and_then(Abort::reason)
        {
            self.cancel(&mut state, reason, Cancellation::Ordinary);
        }
        state
    }

    fn destroy(&self, reason: Fault, cancellation: Cancellation) {
        let mut state = self.state();
        if !state.closed && state.failure.is_none() {
            self.cancel(&mut state, reason, cancellation);
        }
    }

    fn cancel(&self, state: &mut State, reason: Fault, cancellation: Cancellation) {
        state.cancellation = Some(cancellation);
        state.fail(reason);
        State::wake(&mut state.driver);
        self.changed.notify_waiters();
    }

    async fn settled<T>(&self, pick: impl Fn(&State) -> Option<T>) -> T {
        loop {
            let changed = self.changed.notified();
            if let Some(value) = pick(&self.state()) {
                return value;
            }
            changed.await;
        }
    }

    fn publish_end(&self, state: &mut State) {
        if self.protocol == Protocol::Packet {
            state.cancel_opening();
        }
        self.meter.end_read();
        State::wake(&mut state.reader);
        self.changed.notify_waiters();
    }
}

impl Tunnel {
    /// 接管一条已完成认证的 TLS 连接。`early` 是认证阶段多读到的明文。
    pub fn start(tls: TlsStream, early: &[u8], framing: Framing, lifetime: Lifetime) -> Result<Self> {
        let (tcp, session) = tls.get_ref();
        let protocol = session.alpn_protocol().and_then(Protocol::from_alpn).expect("交付前已核对应用协议");
        let shared = Arc::new(Shared {
            state: Mutex::default(),
            protocol,
            changed: Notify::new(),
            meter: Arc::default(),
            peer: tcp.tcp().peer_addr()?,
        });
        let mut driver = Driver {
            tls,
            shared: shared.clone(),
            decoder: (framing == Framing::Frames).then(|| Decoder::new(protocol == Protocol::Packet)),
            own: lifetime.own,
            interval: (lifetime.own.min(lifetime.peer) / 3).max(Duration::from_millis(1)),
            heartbeat: None,
            silence: None,
            heard: Tick::now(),
            paused: false,
            batch: Vec::new(),
            unflushed: 0,
            control_pending: false,
            end: End::Open,
            eof: false,
            blocked: None,
            closing: None,
            shut: false,
        };
        driver.accept(early)?;
        tasks::attend(driver.run());
        Ok(Self { shared })
    }

    /// 出口建链期间使用的撤销信号。隧道失败时同步取消，数据报收到 END 也取消；
    /// TCP 的单向结束仍允许目标先发送数据。交接后不再使用此信号。
    pub fn target_signal(&self) -> Abort {
        let mut state = self.shared.state();
        let signal = state.opening.get_or_insert_with(Abort::new).clone();
        if state.failure.is_some() || (self.shared.protocol == Protocol::Packet && state.received_end) {
            state.cancel_opening();
        }
        signal
    }

    /// 目标接通后启动双向存活检测。TCP 保活只到达本地转发器，不能代替对端的 TLS 流量。
    pub fn monitor(&self) {
        let mut state = self.shared.state();
        state.opening = None;
        state.monitoring = true;
        State::wake(&mut state.driver);
    }

    pub(crate) fn guard_packet(&self, lifetime: Abort, stall: Duration) {
        self.shared.state().packet_lifetime = Some(lifetime.clone());
        let session = self.observer();
        tasks::spawn(async move {
            if let Err(fault) = lifetime.run(session.packet_closed(stall)).await {
                session.destroy(fault);
            }
        });
    }

    /// 由这条连接持有名额、线路租约等资源，直到它关闭。
    pub fn hold(&self, held: impl Any + Send) {
        let mut state = self.shared.state();
        if !state.closed {
            state.held.push(Box::new(held));
        }
    }

    /// 读取一段应用数据，对端正常结束后返回 `None`。取消安全。
    pub async fn read(&self) -> Result<Option<Bytes>> {
        let chunk = self.take(usize::MAX).await?;
        if let Some(chunk) = &chunk {
            self.shared.meter.add_down(chunk.len());
        }
        Ok(chunk)
    }

    fn poll_take(&self, cx: &Context<'_>, limit: usize, negotiating: bool) -> Poll<Result<Option<Bytes>>> {
        let mut state = self.shared.state();
        let suffix = if negotiating { state.fragment.map_or(0, |(len, _)| len) } else { 0 };
        let available = state.inbound.len().saturating_sub(suffix);
        // 失败之前已经收到的数据仍然有效，先交付再报告失败。主动取消则不再交付。
        if available == 0 || state.cancellation.is_some() {
            if !state.cut {
                state.check()?;
            }
            if state.received_end {
                state.exhausted = true;
                self.shared.changed.notify_waiters();
                return Poll::Ready(Ok(None));
            }
            State::wait(&mut state.reader, cx);
            return Poll::Pending;
        }
        // 全部取走时连同缓冲一起交出，空闲隧道不占着突发时扩大的缓冲。
        let limit = limit.min(available);
        let chunk = if state.inbound.len() <= limit {
            std::mem::take(&mut state.inbound)
        } else {
            state.inbound.split_to(limit)
        };
        if state.paused && state.inbound.len() <= INBOUND_LOW {
            state.paused = false;
            State::wake(&mut state.driver);
        }
        Poll::Ready(Ok(Some(chunk.freeze())))
    }

    /// 取走至多 `limit` 字节，不计入应用流量。取消安全。
    pub async fn take(&self, limit: usize) -> Result<Option<Bytes>> {
        poll_fn(|cx| self.poll_take(cx, limit, false)).await
    }

    /// 仅在有应用数据或 END 积压时约束写入静默期，不影响空闲连接与心跳。
    pub(crate) fn guard_writes(&self, limit: Duration, message: &'static str) {
        let mut state = self.shared.state();
        state.write_limit = Some((limit, message));
        State::wake(&mut state.driver);
    }

    /// 等到发送队列有余量。取消安全。
    pub async fn writable(&self) -> Result<()> {
        poll_fn(|cx| {
            let mut state = self.shared.state();
            state.check()?;
            if state.queued < OUTBOUND_LIMIT {
                return Poll::Ready(Ok(()));
            }
            State::wait(&mut state.writer, cx);
            Poll::Pending
        })
        .await
    }

    /// 发送队列已满。不能反压来源的数据报据此丢弃整包。
    pub fn congested(&self) -> bool {
        self.shared.state().queued >= OUTBOUND_LIMIT
    }

    /// 等待本方向已提交的内容写入底层套接字（不代表对端已经读到）。与 write 共用等待者。
    pub async fn flush(&self) -> Result<()> {
        poll_fn(|cx| {
            let mut state = self.shared.state();
            state.check()?;
            if !state.draining {
                return Poll::Ready(Ok(()));
            }
            State::wait(&mut state.writer, cx);
            Poll::Pending
        })
        .await
    }

    /// 交出一段应用数据，返回后由驱动任务发送。等待余量期间取消不会发送这一段。
    pub async fn write(&self, data: impl Into<Bytes>) -> Result<()> {
        self.writable().await?;
        self.push(data.into())
    }

    /// 不等待余量直接排队，只用于长度有限的协商数据和已检查过余量的数据报。
    pub fn push(&self, data: impl Into<Bytes>) -> Result<()> {
        let data = data.into();
        let mut state = self.shared.state();
        state.check()?;
        debug_assert!(!state.local_end, "END 之后不能再写");
        if !data.is_empty() {
            state.draining = true;
            state.queued += data.len();
            state.outbound.push_back(data);
            State::wake(&mut state.driver);
        }
        Ok(())
    }

    /// 已排队的数据之后发送 END，之后仍可读取。
    pub fn finish(&self) {
        let mut state = self.shared.state();
        if state.local_end || state.cancellation.is_some() {
            return;
        }
        state.local_end = true;
        state.draining = true;
        self.shared.meter.end_write();
        State::wake(&mut state.driver);
        drop(state);
        self.shared.changed.notify_waiters();
    }

    /// 主动取消。已关闭或已失败时不起作用。
    pub fn destroy(&self, reason: Fault) {
        self.shared.destroy(reason, Cancellation::Ordinary);
    }

    /// 一侧可能已经失败并结束，另一侧仍在等待 TLS 关闭。桥接会话到两端都释放才算结束。
    pub(crate) async fn cancel_pair(&self, other: &Self, fault: &Fault) {
        self.destroy(fault.clone());
        other.destroy(fault.clone());
        let _ = tokio::join!(self.closed(), other.closed());
    }

    /// 在转发剩余的尾部期限内送出排队的数据，等待驱动实际释放连接。
    pub(crate) async fn release(self, reason: Fault, deadline: Tick) {
        self.shared.destroy(reason, Cancellation::Tail(deadline));
        let _ = self.closed().await;
    }

    pub fn failure(&self) -> Option<Fault> {
        self.shared.state().failure.clone()
    }

    /// 对端已正常结束它的方向。可能仍有未取走的数据。
    pub fn received_end(&self) -> bool {
        self.shared.state().received_end
    }

    /// 等到对端正常结束它的方向。
    pub async fn ended(&self) {
        self.shared.settled(|state| state.received_end.then_some(())).await;
    }

    /// 等到对端正常结束了它的方向，并且上层已经读到这个结束。
    pub async fn exhausted(&self) {
        self.shared.settled(|state| state.exhausted.then_some(())).await;
    }

    /// 等到隧道失败，正常关闭时不返回。失败之前收到的数据仍可读取。
    pub async fn failed(&self) -> Fault {
        self.shared.settled(|state| state.failure.clone()).await
    }

    /// 等到 TLS 连接释放。正常关闭以外都返回原因。
    pub async fn closed(&self) -> Result<()> {
        self.shared.settled(|state| state.closed.then(|| state.check())).await
    }

    /// 结束写侧并丢弃剩余数据，到期改为取消；两种情况都等到驱动释放连接。
    pub async fn settle(self, limit: Duration) {
        if within(limit, self.drain()).await.is_none() {
            self.destroy(Fault::plain("已取消隧道关闭等待"));
            let _ = self.closed().await;
        }
    }

    /// 排空到实际关闭。上层需要同时等待两端时，用同一个期限约束。
    pub(crate) async fn drain(&self) -> Result<()> {
        self.finish();
        while let Ok(Some(_)) = self.read().await {}
        self.closed().await
    }

    pub fn meter(&self) -> &Arc<Meter> {
        &self.shared.meter
    }

    /// 供转发以外的任务观察和取消这条隧道。它不延长隧道的寿命，丢弃时也没有副作用。
    pub fn observer(&self) -> Observer {
        Observer(self.shared.clone())
    }

    /// 外层 TCP 的对端地址。经本机转发器时是回环地址。
    pub fn peer(&self) -> SocketAddr {
        self.shared.peer
    }
}

/// 隧道的旁观者。
#[derive(Clone)]
pub struct Observer(Arc<Shared>);

impl Observer {
    /// 同 [`Tunnel::destroy`]。
    pub fn destroy(&self, reason: Fault) {
        self.0.destroy(reason, Cancellation::Ordinary);
    }

    /// 等到隧道关闭，不论是否正常。
    pub async fn closed(&self) {
        self.0.settled(|state| state.closed.then_some(())).await;
    }

    /// 数据报会话仍可交接。任一方 END 或会话失败后就不可交接，不必等到 TLS 释放。
    pub fn packet_active(&self) -> bool {
        self.0.state().packet_active()
    }

    /// 等到数据报会话开始排空或中断。已接收的在途报文仍由转发者处理。
    pub async fn packet_stopped(&self) {
        self.0.settled(|state| (!state.packet_active()).then_some(())).await;
    }

    /// 数据报没有独立半关闭。任一方结束后只给在途报文一次排空机会。
    async fn packet_closed(&self, stall: Duration) {
        self.packet_stopped().await;
        if within(stall, self.closed()).await.is_none() {
            self.destroy(Fault::timed_out("等待数据报会话结束超时"));
        }
    }

    pub fn is_closed(&self) -> bool {
        self.0.state().closed
    }
}

impl Exact for Tunnel {
    fn last_fragment(&self) -> Option<Tick> {
        self.shared.state().fragment.map(|(_, at)| at)
    }

    async fn read_some(&self, limit: usize) -> Result<Bytes> {
        let bytes = poll_fn(|cx| self.poll_take(cx, limit, true)).await?;
        bytes.ok_or_else(|| Fault::plain("隧道在读取完成前关闭"))
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        let mut state = self.shared.state();
        if state.local_end && state.received_end {
            // 双向都已结束，剩余的发送和 TLS 收尾由驱动任务在期限内自行完成。
            state.abandoned = true;
            State::wake(&mut state.driver);
        } else {
            drop(state);
            self.destroy(Fault::plain("隧道已关闭"));
        }
    }
}

/// END 一经编码便不能再发 CANCEL，但只有刷出后才能认可对端的 TLS EOF。
#[derive(Clone, Copy, PartialEq, Eq)]
enum End {
    Open,
    Encoded,
    Flushed,
}

struct Driver {
    tls: TlsStream,
    shared: Arc<Shared>,
    /// 明文直通时没有分帧。
    decoder: Option<Decoder>,
    own: Duration,
    interval: Duration,
    heartbeat: Option<Timer>,
    silence: Option<Timer>,
    /// 最近一次收到对端任意明文的时间。
    heard: Tick,
    paused: bool,
    batch: Vec<u8>,
    unflushed: usize,
    control_pending: bool,
    end: End,
    eof: bool,
    blocked: Option<Timer>,
    closing: Option<Timer>,
    shut: bool,
}

impl Driver {
    async fn run(mut self) {
        if let Err(fault) = poll_fn(|cx| self.poll_session(cx)).await {
            self.leave(fault).await;
        }
        let Self { tls, shared, .. } = self;
        drop(tls);
        shared.meter.close();
        let held = {
            let mut state = shared.state();
            state.closed = true;
            state.draining = false;
            State::wake(&mut state.writer);
            State::wake(&mut state.reader);
            std::mem::take(&mut state.held)
        };
        // 释放时可能回头查询这条隧道，不能仍持有状态锁。
        drop(held);
        shared.changed.notify_waiters();
    }

    fn poll_session(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        loop {
            self.follow(cx)?;
            let sent = self.poll_send(cx).inspect_err(|fault| self.receive_tail(cx, fault))?;
            // 静默检查排在读取之后：进程或系统停顿恢复时，已经到达的数据优先于过期的计时。
            let progress = sent | self.poll_receive(cx)? | self.poll_close(cx)?;
            if self.shut && self.eof {
                return Poll::Ready(Ok(()));
            }
            self.poll_limits(cx)?;
            // 每轮推进都消耗 tokio 的协作预算，不会长期占住线程。
            if !progress {
                return Poll::Pending;
            }
        }
    }

    /// 登记唤醒并跟进上层的状态变化。
    fn follow(&mut self, cx: &Context<'_>) -> Result<()> {
        let mut state = self.shared.state();
        if state.cancellation.is_some() {
            return state.check();
        }
        State::wait(&mut state.driver, cx);
        let flushed = self.unflushed == 0 && (!state.local_end || self.end == End::Flushed);
        if state.draining && state.queued == 0 && flushed {
            state.draining = false;
            State::wake(&mut state.writer);
        }
        if self.paused && !state.paused {
            // 停读期间收不到对端数据，恢复后重新计时。
            self.heard = Tick::now();
        }
        self.paused = state.paused;
        if state.abandoned && self.closing.is_none() {
            self.closing = Some(Timer::after(self.own));
        }
        if state.monitoring && self.heartbeat.is_none() && self.closing.is_none() {
            self.heard = Tick::now();
            self.heartbeat = Some(Timer::after(self.interval));
            self.silence = Some(Timer::after(self.own));
        }
        Ok(())
    }

    fn poll_send(&mut self, cx: &mut Context<'_>) -> Result<bool> {
        let mut progress = false;
        if self.unflushed < RECORD_LIMIT {
            self.fill();
        }
        if self.heartbeat_due(cx) && !self.control_pending {
            self.control_pending = true;
            self.batch.extend(HEARTBEAT_FRAME);
        }
        if !self.batch.is_empty() {
            // TLS 发送缓冲不设上限，整批帧总能一次接收，不会留下半帧。
            let Poll::Ready(written) = Pin::new(&mut self.tls).poll_write(cx, &self.batch) else {
                unreachable!("发送缓冲不设上限");
            };
            debug_assert_eq!(written.as_ref().map_or(self.batch.len(), |count| *count), self.batch.len());
            self.unflushed += written?;
            self.batch = Vec::new();
            progress = true;
        }
        if self.unflushed > 0 && Pin::new(&mut self.tls).poll_flush(cx)?.is_ready() {
            self.unflushed = 0;
            self.control_pending = false;
            progress = true;
        }
        if self.end == End::Encoded && self.unflushed == 0 {
            self.end = End::Flushed;
            progress = true;
        }
        Ok(progress)
    }

    /// 从上层队列取出数据，编码成一批完整的帧。
    fn fill(&mut self) {
        let mut state = self.shared.state();
        let frames = self.decoder.is_some();
        let queued = state.queued;
        while state.queued > 0 && self.unflushed + self.batch.len() < RECORD_LIMIT {
            let mut left = state.queued.min(SEND_PAYLOAD);
            state.queued -= left;
            if frames {
                self.batch.extend(data_header(left));
            }
            while left > 0 {
                let front = state.outbound.front_mut().expect("计数与队列一致");
                let count = front.len().min(left);
                self.batch.extend_from_slice(&front[..count]);
                front.advance(count);
                if front.is_empty() {
                    state.outbound.pop_front();
                }
                left -= count;
            }
        }
        if state.queued < queued {
            self.shared.meter.add_up(queued - state.queued);
            State::wake(&mut state.writer);
        }
        // DATA 先刷出，END 才能交给不可撤回的 TLS 队列。否则另一端在半关闭后中断时，
        // 既不能重发这一批，也不能只交付其中仍可排空的数据。
        let flushed = state.queued == 0 && self.batch.is_empty() && self.unflushed == 0;
        if flushed && state.local_end && state.failure.is_none() && self.end == End::Open {
            self.end = End::Encoded;
            if frames {
                self.batch.extend(END_FRAME);
            }
        }
    }

    fn heartbeat_due(&mut self, cx: &mut Context<'_>) -> bool {
        let mut due = false;
        if let Some(timer) = &mut self.heartbeat {
            while timer.poll_expired(cx).is_ready() {
                timer.reset(self.interval);
                due = true;
            }
        }
        due
    }

    fn poll_receive(&mut self, cx: &mut Context<'_>) -> Result<bool> {
        if self.eof || self.paused {
            return Ok(false);
        }
        let chunk = match Pin::new(&mut self.tls).poll_fill_buf(cx) {
            Poll::Pending => return Ok(false),
            Poll::Ready(Ok(chunk)) => chunk,
            Poll::Ready(Err(error)) => {
                received(Err(error))?;
                &[]
            }
        };
        let count = chunk.len();
        if count == 0 {
            self.eof = true;
            self.finish_input()?;
        } else {
            self.heard = Tick::now();
            let mut state = self.shared.state();
            let accepted = deliver(&self.shared, &mut state, &mut self.decoder, chunk);
            Pin::new(&mut self.tls).consume(count);
            self.paused = accepted?;
        }
        Ok(true)
    }

    /// 写入先观察到复位时，反向仍可能有多条已到达的 TLS 记录。只取当前可读的前缀，
    /// 与写入失败一起公布，避免读者提前交接 RESULT 或在最后一段到达前就读到错误。
    fn receive_tail(&mut self, cx: &mut Context<'_>, fault: &Fault) {
        let mut state = self.shared.state();
        if self.eof || state.cancellation.is_some() {
            return;
        }
        state.fail(fault.clone());
        let mut tls = Pin::new(&mut self.tls);
        while !state.paused
            && let Poll::Ready(Ok(chunk)) = tls.as_mut().poll_fill_buf(cx)
            && !chunk.is_empty()
        {
            let count = chunk.len();
            let accepted = deliver(&self.shared, &mut state, &mut self.decoder, chunk);
            tls.as_mut().consume(count);
            if accepted.is_err() {
                break;
            }
        }
    }

    fn accept(&mut self, early: &[u8]) -> Result<()> {
        let mut state = self.shared.state();
        self.paused = deliver(&self.shared, &mut state, &mut self.decoder, early)?;
        Ok(())
    }

    fn finish_input(&mut self) -> Result<()> {
        let mut state = self.shared.state();
        if let Some(decoder) = &self.decoder {
            let whole = decoder.ended() && decoder.is_complete();
            if !(whole && self.end == End::Flushed) {
                state.cut = whole;
                return Err(Fault::plain("隧道被截断：双向应用 END 完成前 TLS 已结束"));
            }
        }
        state.received_end = true;
        self.shared.publish_end(&mut state);
        Ok(())
    }

    /// 双向 END 都完成后才结束 TLS，此前保持可写，取消仍能表达为提前的 TLS 结束。
    fn poll_close(&mut self, cx: &mut Context<'_>) -> Result<bool> {
        let ready = self.end == End::Flushed && self.decoder.as_ref().is_none_or(Decoder::ended);
        if !ready || self.shut {
            return Ok(false);
        }
        (self.heartbeat, self.silence) = (None, None);
        self.closing.get_or_insert_with(|| Timer::after(self.own));
        self.shut = Pin::new(&mut self.tls).poll_shutdown(cx)?.is_ready();
        Ok(self.shut)
    }

    fn poll_limits(&mut self, cx: &mut Context<'_>) -> Result<()> {
        if self.unflushed == 0 {
            self.blocked = None;
        } else {
            let state = self.shared.state();
            if state.draining
                && let Some((limit, message)) = state.write_limit
            {
                let timer = self.blocked.get_or_insert_with(|| Timer::after(limit));
                // TLS 的 flush 可能只排空部分记录。只有实际交付给套接字才续期，
                // 不能用继续入队、反向流量或收到的心跳替代。
                if self.tls.get_mut().0.take_progress() {
                    timer.reset(limit);
                }
                if timer.poll_expired(cx).is_ready() {
                    return Err(Fault::timed_out(message));
                }
            }
        }
        let limit = self.own.as_millis();
        if let Some(timer) = &mut self.closing
            && timer.poll_expired(cx).is_ready()
        {
            return Err(Fault::timed_out(format!("等待 TLS 关闭超时（{limit}ms）")));
        }
        // 主动停读期间由转发方的无进展期限负责。
        if !self.paused
            && let Some(timer) = &mut self.silence
        {
            while timer.poll_expired(cx).is_ready() {
                let left = self.own.saturating_sub(self.heard.elapsed());
                if left.is_zero() {
                    return Err(Fault::timed_out(format!("隧道未收到对端数据（{limit}ms）")));
                }
                timer.reset(left);
            }
        }
        Ok(())
    }

    /// 异常结束。先让上层看到原因，再在期限内通知对端。
    ///
    /// 主动取消之前已经排队的数据照常送出：来源发完数据随即复位很常见，对端应当先收到完整的前缀，
    /// 再看到中断。转发按剩余期限交付，独立取消遇到积压已满则不再等待。
    async fn leave(&mut self, fault: Fault) {
        let mut limit = self.own.min(LINGER);
        let deliver = {
            let mut state = self.shared.state();
            state.fail(fault.clone());
            let deliver = match state.cancellation {
                Some(Cancellation::Tail(deadline)) if self.shared.protocol != Protocol::Packet => {
                    // 满一批并不说明对端已停读。只用原期限内的余量，不因部分刷出续期。
                    limit = limit.min(deadline.saturating_since(Tick::now()));
                    !limit.is_zero()
                }
                Some(_) => self.unflushed < RECORD_LIMIT,
                None => false,
            };
            if !deliver {
                state.outbound.clear();
                state.queued = 0;
            }
            deliver
        };
        self.shared.changed.notify_waiters();
        if self.eof || self.shut || self.end == End::Encoded {
            return;
        }
        // 外层端口映射不一定传播 TCP 的关闭，需要在 TLS 内告诉对端。TCP 隧道用提前的 close_notify，
        // 数据报隧道有专用的取消帧。两者都不代表对端已经清理，也都不会补发 END。
        let mut notice = match self.shared.protocol {
            Protocol::Packet if self.decoder.is_some() && self.end == End::Open && !fault.is(CANCELLED) => {
                Notice::Frame
            }
            _ if !deliver => return,
            Protocol::Tcp => Notice::Close,
            Protocol::Packet | Protocol::Bridge => Notice::Nothing,
        };
        self.heartbeat = None;
        within(limit, poll_fn(|cx| self.poll_notice(cx, &mut notice))).await;
        drain(self.tls.get_ref().0.tcp());
    }

    /// 送出排队的数据和通知。同时丢弃仍在到达的数据，避免双方都停读时通知卡在发送缓冲里。
    fn poll_notice(&mut self, cx: &mut Context<'_>, notice: &mut Notice) -> Poll<()> {
        loop {
            match self.poll_send(cx) {
                // 连接已不可用，没有可以通知的对端。
                Err(_) => return Poll::Ready(()),
                Ok(true) => continue,
                Ok(false) if self.unflushed > 0 => break,
                Ok(false) => {}
            }
            match notice {
                Notice::Frame => {
                    self.batch.extend(CANCEL_FRAME);
                    *notice = Notice::Nothing;
                }
                Notice::Close if Pin::new(&mut self.tls).poll_shutdown(cx).is_pending() => break,
                Notice::Close | Notice::Nothing => return Poll::Ready(()),
            }
        }
        let mut tls = Pin::new(&mut self.tls);
        while let Poll::Ready(chunk) = tls.as_mut().poll_fill_buf(cx) {
            match chunk.map_or(0, <[u8]>::len) {
                0 => return Poll::Ready(()),
                count => tls.as_mut().consume(count),
            }
        }
        Poll::Pending
    }
}

/// 主动取消时，排队的数据送完之后怎样告诉对端。
enum Notice {
    /// 提前结束 TLS。
    Close,
    /// 数据报隧道的取消帧。
    Frame,
    /// 直接断开。
    Nothing,
}

/// 解析一批明文并交给上层，返回是否应当停读。
fn deliver(shared: &Shared, state: &mut State, decoder: &mut Option<Decoder>, input: &[u8]) -> Result<bool> {
    let received = state.inbound.len();
    let ended = match decoder {
        Some(decoder) => {
            let result = decoder.feed(input, |payload| state.inbound.extend_from_slice(payload));
            state.fragment = (!decoder.is_complete()).then(|| (decoder.unfinished_bytes(), Tick::now()));
            if let Err(fault) = result {
                // 与数据同一把锁：同批里的成功状态不能在失败公布之前被读走。
                state.fail(fault.clone());
                return Err(fault);
            }
            decoder.ended()
        }
        None => {
            state.inbound.extend_from_slice(input);
            false
        }
    };
    if state.inbound.len() > received {
        State::wake(&mut state.reader);
    }
    // 整批合法之后才公布 END，同批 END 后的非法字节不能先变成正常结束。
    if ended && !state.received_end {
        state.received_end = true;
        shared.publish_end(state);
    }
    // 对端结束后只剩控制帧，滞留的数据不能挡住 TLS 关闭。
    state.paused = !ended && state.inbound.len() > INBOUND_HIGH;
    Ok(state.paused)
}

/// 读空已经到达的数据再释放：接收缓冲非空时关闭会发送 RST，中间的转发器可能因此丢掉刚写出的通知。
fn drain(tcp: &TcpStream) {
    let mut scratch = [0; 16 * 1024];
    for _ in 0..64 {
        if !matches!(tcp.try_read(&mut scratch), Ok(count) if count > 0) {
            return;
        }
    }
}
