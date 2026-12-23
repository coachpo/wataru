// SPDX-License-Identifier: GPL-3.0-or-later
use bytes::Bytes;
use socket2::SockRef;
use std::collections::VecDeque;
use std::io;
use std::net::Shutdown;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Duration;
use tokio::io::Interest;
use tokio::net::TcpStream;
use tokio::time::Instant;
use uu_wire::{CHUNK, Kind, Reason};

/// 未走完正常结束流程时，不能把数据前缀作为完整 TCP 流交付给本地应用。
pub(crate) struct Socket {
    pub stream: Arc<TcpStream>,
    error: Pin<Box<dyn Future<Output = ()> + Send>>,
    shutdown: bool,
}

impl Socket {
    pub fn new(stream: TcpStream) -> Self {
        // 读侧停在 Ready 或 credit 上时，已有字节会令 peek 一直成功，即使后面来了 RST。
        // 只等错误事件，不消耗早到数据，也不把合法的单向 FIN 当成连接取消。
        let stream = Arc::new(stream);
        let watch = stream.clone();
        let error = Box::pin(async move {
            let _: io::Result<()> = watch
                .async_io(Interest::ERROR, || {
                    match SockRef::from(watch.as_ref()).take_error()? {
                        Some(error) => Err(error),
                        None => Err(io::Error::from(io::ErrorKind::WouldBlock)),
                    }
                })
                .await;
        });
        Self {
            stream,
            error,
            shutdown: false,
        }
    }

    pub fn failed(&mut self, cx: &mut Context<'_>) -> bool {
        self.error.as_mut().poll(cx).is_ready()
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        if !self.shutdown {
            // SO_LINGER(0) 只适用于尚未开始 shutdown 的普通 TCP。
            let _ = SockRef::from(self.stream.as_ref()).set_linger(Some(Duration::ZERO));
        }
    }
}

enum Source {
    Reading,
    Buffered(Bytes),
    PendingFin,
    AwaitingAck,
    Completed,
}

#[derive(PartialEq, Eq)]
enum Sink {
    Writing,
    FinReceived,
    PendingAck,
    Completed,
}

pub(crate) struct Relay {
    socket: Socket,
    source: Source,
    tx_window: u32,
    tx_credit: u32,
    sink: Sink,
    rx_window: u32,
    buffer: VecDeque<u8>,
    credit_due: u32,
    read_first: bool,
    credit_first: bool,
    stall: Duration,
    waiting_credit: Option<Instant>,
    waiting_write: Option<Instant>,
    half_closed: Option<Instant>,
}

impl Relay {
    pub fn new(socket: Socket, peer_window: u32, limits: crate::Limits) -> Self {
        Self {
            socket,
            source: Source::Reading,
            tx_window: peer_window,
            tx_credit: peer_window,
            sink: Sink::Writing,
            rx_window: limits.window,
            buffer: VecDeque::new(),
            credit_due: 0,
            read_first: true,
            credit_first: true,
            stall: limits.stall_timeout,
            waiting_credit: None,
            waiting_write: None,
            half_closed: None,
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        [self.waiting_credit, self.waiting_write, self.half_closed]
            .into_iter()
            .flatten()
            .min()
    }

    pub fn draining(&self) -> bool {
        self.half_closed.is_some()
    }

    pub fn complete(&self) -> bool {
        self.sink == Sink::Completed && matches!(self.source, Source::Completed)
    }

    fn note_progress(&mut self) {
        // 单向结束后，尾部持续归还 credit 和确认 FIN 也属于对端进展。
        // 单独的等待授信、阻塞写入期限仍然各自计时，不能由反向流量刷新。
        if self.half_closed.is_some() {
            self.half_closed = Some(Instant::now() + self.stall);
        }
    }

    pub fn receive(&mut self, kind: Kind) -> Result<(), Reason> {
        match kind {
            Kind::Data(data) if self.sink == Sink::Writing => {
                // 不使用逐帧队列：短读产生的许多小帧也只占字节窗口，而非逐帧分配。
                let available = (self.rx_window - self.credit_due) as usize - self.buffer.len();
                if data.is_empty() || data.len() > CHUNK || data.len() > available {
                    return Err(Reason::Protocol);
                }
                if self.buffer.is_empty() {
                    self.waiting_write = Some(Instant::now() + self.stall);
                }
                self.buffer.extend(data.as_ref());
            }
            Kind::Credit(n) if n != 0 && n <= self.tx_window - self.tx_credit => {
                self.tx_credit += n;
                let outstanding =
                    self.tx_credit < self.tx_window || matches!(self.source, Source::AwaitingAck);
                self.waiting_credit = outstanding.then(|| Instant::now() + self.stall);
            }
            Kind::Fin if self.sink == Sink::Writing => {
                self.sink = Sink::FinReceived;
                self.half_closed
                    .get_or_insert_with(|| Instant::now() + self.stall);
            }
            Kind::FinAck
                if matches!(self.source, Source::AwaitingAck)
                    && self.tx_credit == self.tx_window =>
            {
                self.source = Source::Completed;
                self.waiting_credit = None;
            }
            _ => return Err(Reason::Protocol),
        }
        self.note_progress();
        Ok(())
    }

    pub fn has_output(&self) -> bool {
        self.credit_due != 0
            || self.sink == Sink::PendingAck
            || matches!(self.source, Source::Buffered(_) | Source::PendingFin)
    }

    /// 仅在管道成功预留槽位后调用。两个方向轮流发送，防止连续数据或连续授信饥饿。
    pub fn take_output(&mut self) -> Option<Kind> {
        let data_ready = matches!(self.source, Source::Buffered(_) | Source::PendingFin);
        if self.credit_due != 0 && (self.credit_first || !data_ready) {
            self.credit_first = false;
            return Some(Kind::Credit(std::mem::take(&mut self.credit_due)));
        }
        if self.sink == Sink::PendingAck && self.credit_due == 0 {
            self.sink = Sink::Completed;
            return Some(Kind::FinAck);
        }
        let kind = match self.source {
            Source::Buffered(ref mut data) => {
                self.tx_credit -= data.len() as u32;
                let data = std::mem::take(data);
                self.source = Source::Reading;
                Kind::Data(data)
            }
            Source::PendingFin => {
                self.source = Source::AwaitingAck;
                Kind::Fin
            }
            _ => return None,
        };
        // 继续发送不能证明对端已排空。仅对端归还额度或确认 FIN 能刷新该期限。
        self.waiting_credit
            .get_or_insert_with(|| Instant::now() + self.stall);
        self.credit_first = true;
        Some(kind)
    }

    /// 一次只做一个方向的一次非阻塞操作，避免慢写挡住反向读或其他连接。
    pub fn poll(&mut self, cx: &mut Context<'_>, scratch: &mut [u8]) -> Poll<Result<(), Reason>> {
        if self.socket.failed(cx) {
            return Poll::Ready(Err(Reason::Io));
        }
        for reading in [self.read_first, !self.read_first] {
            let progress = if reading {
                self.poll_read(cx, scratch)
            } else {
                self.poll_write(cx)
            };
            if let Poll::Ready(result) = progress {
                self.read_first = !reading;
                self.note_progress();
                return Poll::Ready(result);
            }
        }
        Poll::Pending
    }

    fn poll_read(&mut self, cx: &mut Context<'_>, scratch: &mut [u8]) -> Poll<Result<(), Reason>> {
        if self.tx_credit == 0 || !matches!(self.source, Source::Reading) {
            return Poll::Pending;
        }
        let size = CHUNK.min(self.tx_credit as usize);
        loop {
            ready!(self.socket.stream.poll_read_ready(cx)).map_err(|_| Reason::Io)?;
            match self.socket.stream.try_read(&mut scratch[..size]) {
                Ok(0) => {
                    self.half_closed
                        .get_or_insert_with(|| Instant::now() + self.stall);
                    self.source = Source::PendingFin;
                }
                Ok(n) => self.source = Source::Buffered(Bytes::copy_from_slice(&scratch[..n])),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(_) => return Poll::Ready(Err(Reason::Io)),
            }
            return Poll::Ready(Ok(()));
        }
    }

    fn poll_write(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Reason>> {
        let writer = &self.socket.stream;
        if !self.buffer.is_empty() {
            let (front, _) = self.buffer.as_slices();
            let n = loop {
                ready!(writer.poll_write_ready(cx)).map_err(|_| Reason::Io)?;
                match writer.try_write(&front[..front.len().min(CHUNK)]) {
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                    Ok(0) | Err(_) => return Poll::Ready(Err(Reason::Io)),
                    Ok(n) => break n,
                }
            };
            self.buffer.drain(..n);
            self.credit_due += n as u32;
            self.waiting_write = (!self.buffer.is_empty()).then(|| Instant::now() + self.stall);
            return Poll::Ready(Ok(()));
        }
        if self.sink == Sink::FinReceived {
            self.socket.shutdown = true;
            SockRef::from(writer.as_ref())
                .shutdown(Shutdown::Write)
                .map_err(|_| Reason::Io)?;
            self.sink = Sink::PendingAck;
            return Poll::Ready(Ok(()));
        }
        Poll::Pending
    }
}
