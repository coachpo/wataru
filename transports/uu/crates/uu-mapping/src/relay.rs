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
use uu_wire::{Reason, Reply};

/// 未走完正常结束流程时，不能把数据前缀作为完整 TCP 流交付给本地应用。
pub(crate) struct Socket {
    pub stream: Arc<TcpStream>,
    error: Pin<Box<dyn Future<Output = ()> + Send>>,
    shutdown: bool,
}

impl Socket {
    pub fn new(stream: TcpStream) -> Self {
        // 读侧停在 SYN_ACK 或输出队列 上时，已有字节会令 peek 一直成功，即使后面来了 RST。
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

    /// 只在已交付全部字节后调用；此后丢弃该连接不再复位对端。
    pub fn finish(&mut self) -> Result<(), Reason> {
        SockRef::from(self.stream.as_ref())
            .shutdown(Shutdown::Write)
            .map_err(|_| Reason::Io)?;
        self.shutdown = true;
        Ok(())
    }

    pub fn finished(&self) -> bool {
        self.shutdown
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

/// Target writes, not SCTP delivery, free upload capacity. A cumulative count
/// lets us coalesce progress even when the FILE send queue is temporarily full.
#[derive(Default)]
struct Progress {
    written: u64,
    announced: u64,
    last_was_credit: bool,
}

pub(crate) struct Relay {
    socket: Socket,
    buffer: VecDeque<u8>,
    outbound: Option<Bytes>,
    read_first: bool,
    pub viewer_fin: bool,
    target_eof: bool,
    pub deadline: Option<Instant>,
    stall: Duration,
    capacity: usize,
    credit: Option<Progress>,
}

impl Relay {
    pub fn new(socket: Socket, limits: crate::Limits, credit: bool) -> Self {
        Self {
            socket,
            buffer: VecDeque::new(),
            outbound: None,
            read_first: true,
            viewer_fin: false,
            target_eof: false,
            deadline: None,
            stall: limits.stall_timeout,
            capacity: limits.buffer_bytes,
            credit: credit.then(Progress::default),
        }
    }

    pub fn draining(&self) -> bool {
        self.viewer_fin || self.target_eof
    }

    pub fn receive(&mut self, data: Bytes) -> Result<(), Reason> {
        if self.draining() || data.is_empty() {
            return Ok(());
        }
        if data.len() > self.capacity - self.buffer.len() {
            return Err(Reason::Overflow);
        }
        if let Some(progress) = &self.credit
            && progress.written - progress.announced
                > (self.capacity - self.buffer.len() - data.len()) as u64
        {
            return Err(Reason::Protocol);
        }
        // A single incoming frame can exceed the preferred outbound chunk
        // many times over. Don't build up a backlog on a writable target.
        let mut written = 0;
        if self.buffer.is_empty() {
            match self.socket.stream.try_write(&data) {
                Ok(0) => return Err(Reason::Io),
                Ok(n) => written = n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => return Err(Reason::Io),
            }
            if let Some(progress) = &mut self.credit {
                progress.written += written as u64;
            }
            if written == data.len() {
                return Ok(());
            }
            self.deadline = Some(Instant::now() + self.stall);
        }
        self.buffer.extend(&data[written..]);
        Ok(())
    }

    pub fn finish(&mut self) {
        // FIN closes both directions in this dialect. Flush already accepted
        // bytes to the target, but send no more responses to the closed stream.
        self.viewer_fin = true;
        self.outbound = None;
    }

    pub fn end(&self, failure: Option<Reason>) -> Reply {
        match &self.credit {
            None => Reply::Fin,
            Some(p) => Reply::End(failure.map_or(Ok(p.written), Err)),
        }
    }

    fn credit_due(&self) -> bool {
        !self.draining()
            && self
                .credit
                .as_ref()
                .is_some_and(|p| p.written - p.announced >= self.capacity.div_ceil(2) as u64)
    }

    pub fn has_output(&self) -> bool {
        self.outbound.is_some() || self.credit_due()
    }

    pub fn take_output(&mut self) -> Option<Reply> {
        if self.credit_due()
            && (self.outbound.is_none() || !self.credit.as_ref().unwrap().last_was_credit)
        {
            let progress = self.credit.as_mut().unwrap();
            progress.announced = progress.written;
            progress.last_was_credit = true;
            return Some(Reply::Written(progress.written));
        }
        let data = self.outbound.take()?;
        if let Some(progress) = &mut self.credit {
            progress.last_was_credit = false;
        }
        Some(Reply::Data(data))
    }

    /// True on normal close. Alternate directions and touch one chunk per
    /// poll so a busy download cannot starve the same stream's upload.
    pub fn poll(&mut self, cx: &mut Context<'_>, scratch: &mut [u8]) -> Poll<Result<bool, Reason>> {
        if self.socket.failed(cx) {
            return Poll::Ready(Err(Reason::Io));
        }
        for reading in [self.read_first, !self.read_first] {
            let progress = if reading {
                self.poll_read(cx, scratch)
            } else {
                self.poll_write(cx)
            };
            if progress.is_ready() {
                self.read_first = !reading;
                return progress;
            }
        }
        Poll::Pending
    }

    fn poll_read(
        &mut self,
        cx: &mut Context<'_>,
        scratch: &mut [u8],
    ) -> Poll<Result<bool, Reason>> {
        if self.draining() || self.outbound.is_some() {
            return Poll::Pending;
        }
        let stream = &self.socket.stream;
        loop {
            ready!(stream.poll_read_ready(cx)).map_err(|_| Reason::Io)?;
            match stream.try_read(scratch) {
                Ok(0) => {
                    // An EOF on the read half can race queued uploads. Drain
                    // bytes already accepted before replying with FIN.
                    self.target_eof = true;
                }
                Ok(n) => self.outbound = Some(Bytes::copy_from_slice(&scratch[..n])),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(_) => return Poll::Ready(Err(Reason::Io)),
            }
            return Poll::Ready(Ok(false));
        }
    }

    fn poll_write(&mut self, cx: &mut Context<'_>) -> Poll<Result<bool, Reason>> {
        if self.buffer.is_empty() {
            if !self.draining() {
                return Poll::Pending;
            }
            self.socket.finish()?;
            return Poll::Ready(Ok(true));
        }
        let stream = &self.socket.stream;
        let (front, _) = self.buffer.as_slices();
        let n = loop {
            ready!(stream.poll_write_ready(cx)).map_err(|_| Reason::Io)?;
            match stream.try_write(&front[..front.len().min(uu_wire::MAX_MESSAGE)]) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Ok(0) | Err(_) => return Poll::Ready(Err(Reason::Io)),
                Ok(n) => break n,
            }
        };
        self.buffer.drain(..n);
        if let Some(progress) = &mut self.credit {
            progress.written += n as u64;
        }
        self.deadline = (!self.buffer.is_empty()).then(|| Instant::now() + self.stall);
        Poll::Ready(Ok(false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::poll_fn;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        time::timeout,
    };
    use uu_wire::CHUNK;

    #[tokio::test]
    async fn target_eof_cannot_truncate_an_already_queued_upload() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let mut target = listener.accept().await.unwrap().0;
        target.shutdown().await.unwrap();
        stream.readable().await.unwrap();
        let mut relay = Relay::new(Socket::new(stream), crate::Limits::default(), false);
        let upload = Bytes::from(vec![37; CHUNK * 3 + 13]);
        relay.buffer.extend(upload.as_ref());
        let mut scratch = vec![0; CHUNK];
        let mut actual = Vec::new();
        timeout(Duration::from_secs(5), async {
            tokio::join!(
                async { while !poll_fn(|cx| relay.poll(cx, &mut scratch)).await.unwrap() {} },
                async {
                    target.read_to_end(&mut actual).await.unwrap();
                }
            );
        })
        .await
        .unwrap();
        assert_eq!(actual[..], upload[..]);
        assert!(!relay.viewer_fin);
    }
}
