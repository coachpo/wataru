//! 使用本地入口的应用。

use crate::{HOST, soon};
use std::io;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

/// 目标的主机名与端口。名称由出口解析。
pub type Site<'a> = (&'a str, u16);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Proxy {
    Socks5,
    Connect,
}

impl Proxy {
    /// 建立隧道所需的全部字节。
    pub fn opening(self, (host, port): Site<'_>) -> Vec<u8> {
        match self {
            Self::Socks5 => {
                let length = u8::try_from(host.len()).expect("名称很短");
                [&[5, 1, 0, 5, 1, 0, 3, length][..], host.as_bytes(), &port.to_be_bytes()].concat()
            }
            Self::Connect => format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n\r\n").into_bytes(),
        }
    }

    pub fn accepted(self) -> &'static [u8] {
        match self {
            Self::Socks5 => &[5, 0, 5, 0, 0, 1, 0, 0, 0, 0, 0, 0],
            Self::Connect => b"HTTP/1.1 200 Connection Established\r\n\r\n",
        }
    }
}

pub async fn connect(entry: u16) -> io::Result<TcpStream> {
    let stream = TcpStream::connect((HOST, entry)).await?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

/// 已接通目标的应用连接。
pub struct App {
    pub stream: TcpStream,
}

impl App {
    /// 目标被拒绝时返回错误，附上入口的应答。
    pub async fn open(entry: u16, proxy: Proxy, target: Site<'_>) -> io::Result<Self> {
        let mut stream = connect(entry).await?;
        stream.write_all(&proxy.opening(target)).await?;
        let mut reply = vec![0; proxy.accepted().len()];
        stream.read_exact(&mut reply).await?;
        if reply != proxy.accepted() {
            return Err(io::Error::other(format!("{proxy:?}: {}", reply.escape_ascii())));
        }
        Ok(Self { stream })
    }

    /// 发送并核对回声。收发同时进行，数据可以大于途中的全部缓冲。
    pub async fn exchange(&mut self, data: &[u8]) -> io::Result<()> {
        let mut back = vec![0; data.len()];
        let (mut read, mut write) = self.stream.split();
        tokio::try_join!(write.write_all(data), read.read_exact(&mut back))?;
        assert!(back == data, "回传数据错误");
        Ok(())
    }

    /// 发出尾块和 FIN，随后核对回声和正常结束。
    pub async fn finish_with_echo(mut self, data: &[u8]) {
        self.stream.write_all(data).await.expect("发送尾块");
        self.stream.shutdown().await.expect("应用半关闭");
        let mut rest = Vec::new();
        soon(self.stream.read_to_end(&mut rest)).await.expect("正常结束，而不是复位");
        assert!(rest == data, "半关闭后回声错误：预期 {} 字节，收到 {} 字节", data.len(), rest.len());
    }

    /// 结束发送，随后必须读到没有多余字节的正常结束。
    pub async fn finish(self) {
        self.finish_with_echo(&[]).await;
    }
}

pub async fn round_trip(entry: u16, proxy: Proxy, target: Site<'_>, data: &[u8]) {
    let mut app = soon(App::open(entry, proxy, target)).await.expect("建立隧道");
    soon(app.exchange(data)).await.expect("往返");
    app.finish().await;
}

/// 普通 HTTP 代理请求，返回状态码和正文。连接随响应关闭。
pub async fn post(entry: u16, (host, port): Site<'_>, body: &[u8]) -> io::Result<(u16, Vec<u8>)> {
    let mut stream = connect(entry).await?;
    let length = body.len();
    let head = format!(
        "POST http://{host}:{port}/upload HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
    );
    let mut reply = Vec::new();
    {
        let (mut read, mut write) = stream.split();
        let send = async {
            write.write_all(head.as_bytes()).await?;
            write.write_all(body).await
        };
        // 入口可以在读完正文之前拒绝，以应答为准。
        let (_, received) = tokio::join!(send, read.read_to_end(&mut reply));
        received?;
    }
    let end = reply.windows(4).position(|window| window == b"\r\n\r\n").ok_or(io::ErrorKind::UnexpectedEof)?;
    let status = String::from_utf8_lossy(&reply[9..12]).parse().map_err(io::Error::other)?;
    Ok((status, reply.split_off(end + 4)))
}
