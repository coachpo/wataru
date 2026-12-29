//! TLS 的底层 TCP 通道。TLS 接受整条记录不等于套接字已经写出；反过来，一次 flush
//! 返回 Pending 之前也可能已经写出部分密文。排空计时以底层实际写入为准。

use std::{
    io::{self, IoSlice},
    pin::Pin,
    task::{Context, Poll},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
};

#[derive(Debug)]
pub struct Transport {
    tcp: TcpStream,
    wrote: bool,
}

impl From<TcpStream> for Transport {
    fn from(tcp: TcpStream) -> Self {
        Self { tcp, wrote: false }
    }
}

impl Transport {
    pub fn tcp(&self) -> &TcpStream {
        &self.tcp
    }

    pub fn into_tcp(self) -> TcpStream {
        self.tcp
    }

    /// 自上次取走标记以来是否向套接字成功交付过非空数据。
    pub fn take_progress(&mut self) -> bool {
        std::mem::take(&mut self.wrote)
    }

    fn record(&mut self, result: Poll<io::Result<usize>>) -> Poll<io::Result<usize>> {
        self.wrote |= matches!(result, Poll::Ready(Ok(n)) if n > 0);
        result
    }
}

impl AsyncRead for Transport {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_read(cx, buf)
    }
}

impl AsyncWrite for Transport {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.tcp).poll_write(cx, buf);
        self.record(result)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.tcp).poll_write_vectored(cx, bufs);
        self.record(result)
    }

    fn is_write_vectored(&self) -> bool {
        self.tcp.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_shutdown(cx)
    }
}
