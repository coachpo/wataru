// SPDX-License-Identifier: GPL-3.0-or-later

//! 主控侧一条流的本地连接。主机可以先于本地应用结束，尾部由这里继续交付。
use crate::relay::Socket;
use bytes::{Buf, Bytes};
use std::{
    collections::VecDeque,
    io,
    task::{Context, Poll, ready},
};
use tokio::time::Instant;
use uu_wire::Reason;

/// 一个积压帧除载荷外大致占用的内存。
const OVERHEAD: usize = 64;

/// Only bytes accepted by the host's target socket replenish this window.
/// The legacy protocol has no per-flow acknowledgements at all.
struct Upload {
    window: u64,
    sent: u64,
    written: u64,
    replied: bool,
}

pub(crate) struct Local {
    socket: Socket,
    backlog: VecDeque<Bytes>,
    queued: usize,
    outbound: Option<Bytes>,
    upload: Option<Upload>,
    read_first: bool,
    pub ended: bool,
    pub host_ended: bool,
    /// 有积压时，最近一次有字节被本地接收；否则为任一方向最近一次有数据经过。
    pub progress: Instant,
}

impl Local {
    pub fn new(socket: Socket, window: Option<u64>) -> Self {
        Self {
            socket,
            backlog: VecDeque::new(),
            queued: 0,
            outbound: None,
            upload: window.map(|window| Upload {
                window,
                sent: 0,
                written: 0,
                replied: false,
            }),
            read_first: true,
            ended: false,
            host_ended: false,
            progress: Instant::now(),
        }
    }

    /// 计入接收预算的积压。
    pub fn charge(&self) -> usize {
        self.queued + self.backlog.len() * OVERHEAD
    }

    pub fn waiting(&self) -> bool {
        !self.backlog.is_empty()
    }

    pub fn has_output(&self) -> bool {
        self.outbound.is_some()
    }

    pub fn take_output(&mut self) -> Option<Bytes> {
        let data = self.outbound.take()?;
        if let Some(upload) = &mut self.upload {
            upload.sent += data.len() as u64;
        }
        Some(data)
    }

    pub fn written(&mut self, total: u64) -> Result<(), Reason> {
        let upload = self.upload.as_mut().ok_or(Reason::Protocol)?;
        if self.host_ended || total < upload.written || total > upload.sent {
            return Err(Reason::Protocol);
        }
        upload.written = total;
        Ok(())
    }

    fn touch(&mut self) {
        if self.backlog.is_empty() {
            self.progress = Instant::now();
        }
    }

    pub fn receive(&mut self, data: Bytes) {
        if self.host_ended || data.is_empty() {
            return;
        }
        if let Some(upload) = &mut self.upload {
            upload.replied = true;
        }
        self.touch();
        self.queued += data.len();
        self.backlog.push_back(data);
    }

    /// A response and the end of an upload can cross (including TLS shutdown).
    /// Never discard a target's reply merely to reset late writes. Report any
    /// unconfirmed bytes separately: TCP EOF is not an application receipt.
    pub fn finish(&mut self, result: Option<Result<u64, Reason>>) -> Result<u64, Reason> {
        let unconfirmed = match (&self.upload, result) {
            (None, None) => 0,
            (Some(upload), Some(Ok(n))) if (upload.written..=upload.sent).contains(&n) => {
                if !upload.replied && (n != upload.sent || self.outbound.is_some()) {
                    return Err(Reason::Io);
                }
                upload.sent - n
            }
            (Some(_), Some(Err(error))) => return Err(error),
            _ => return Err(Reason::Protocol),
        };
        self.touch();
        self.host_ended = true;
        self.outbound = None;
        Ok(unconfirmed)
    }

    /// 两侧都已正常结束时返回 true。每次只推进一个方向的一块数据。
    pub fn poll(&mut self, cx: &mut Context<'_>, scratch: &mut [u8]) -> Poll<Result<bool, Reason>> {
        if self.socket.failed(cx) {
            return Poll::Ready(Err(Reason::Cancelled));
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
        if self.ended || self.outbound.is_some() {
            return Poll::Pending;
        }
        let mut size = scratch.len();
        if let Some(upload) = &self.upload
            && !self.host_ended
        {
            let remaining = upload.window - (upload.sent - upload.written);
            if remaining == 0 {
                return Poll::Pending;
            }
            size = remaining.min(size as u64) as usize;
        }
        let stream = &self.socket.stream;
        let n = loop {
            ready!(stream.poll_read_ready(cx)).map_err(|_| Reason::Cancelled)?;
            match stream.try_read(&mut scratch[..size]) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(_) => return Poll::Ready(Err(Reason::Cancelled)),
                Ok(n) => break n,
            }
        };
        self.touch();
        if n == 0 {
            self.ended = true;
        } else if !self.host_ended {
            self.outbound = Some(Bytes::copy_from_slice(&scratch[..n]));
        }
        Poll::Ready(Ok(self.ended && self.socket.finished()))
    }

    fn poll_write(&mut self, cx: &mut Context<'_>) -> Poll<Result<bool, Reason>> {
        let Some(front) = self.backlog.front_mut() else {
            if !self.host_ended || self.socket.finished() {
                return Poll::Pending;
            }
            // 尾部可能还在内核里等应用读取。此时关闭连接，应用再写一个字节就会换来
            // RST 并毁掉尾部；因此只结束写侧，继续读到应用自己关闭为止。
            self.socket.finish().map_err(|_| Reason::Cancelled)?;
            return Poll::Ready(Ok(self.ended));
        };
        let stream = &self.socket.stream;
        let n = loop {
            ready!(stream.poll_write_ready(cx)).map_err(|_| Reason::Cancelled)?;
            match stream.try_write(front) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Ok(0) | Err(_) => return Poll::Ready(Err(Reason::Cancelled)),
                Ok(n) => break n,
            }
        };
        front.advance(n);
        if front.is_empty() {
            self.backlog.pop_front();
        }
        self.queued -= n;
        self.progress = Instant::now();
        Poll::Ready(Ok(false))
    }
}
