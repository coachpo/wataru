//! 业务目标。

use crate::{HOST, app::Site};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    task::JoinHandle,
};

/// 指向本机的名称，由实验容器的 hosts 文件给出。分流规则不把它当作回环目标。
pub const NAME: &str = "only-at-exit.test";

/// TCP 目标，丢弃时停止接入。
pub struct Tcp {
    pub port: u16,
    /// 接受过的连接数。
    pub accepted: Arc<AtomicUsize>,
    /// 当前未结束的连接数。
    pub open: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl Tcp {
    pub async fn start<F: Future<Output = ()> + Send>(serve: impl Fn(TcpStream) -> F + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind((HOST, 0)).await.expect("监听目标");
        let port = listener.local_addr().expect("已监听").port();
        let (accepted, open) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (total, live, serve) = (accepted.clone(), open.clone(), Arc::new(serve));
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let _ = stream.set_nodelay(true);
                total.fetch_add(1, Relaxed);
                live.fetch_add(1, Relaxed);
                let (live, serve) = (live.clone(), serve.clone());
                tokio::spawn(async move {
                    serve(stream).await;
                    live.fetch_sub(1, Relaxed);
                });
            }
        });
        Self { port, accepted, open, task }
    }

    /// 原样回传，对端结束后随之结束。
    pub async fn echo() -> Self {
        Self::start(|mut stream| async move {
            let (mut read, mut write) = stream.split();
            if tokio::io::copy_buf(&mut tokio::io::BufReader::with_capacity(64 * 1024, &mut read), &mut write)
                .await
                .is_ok()
            {
                let _ = write.shutdown().await;
            }
        })
        .await
    }

    /// 只认带 `Content-Length` 的请求，把正文原样作为应答，随后关闭连接。
    pub async fn http_echo() -> Self {
        Self::start(|mut stream| async move {
            let mut received = Vec::new();
            let (head, length) = loop {
                if let Some(end) = received.windows(4).position(|window| window == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&received[..end]).to_ascii_lowercase();
                    let length = head.lines().find_map(|line| line.strip_prefix("content-length:"));
                    break (end + 4, length.map_or(0, |value| value.trim().parse().expect("长度是整数")));
                }
                if !matches!(stream.read_buf(&mut received).await, Ok(count) if count > 0) {
                    return;
                }
            };
            while received.len() < head + length {
                if !matches!(stream.read_buf(&mut received).await, Ok(count) if count > 0) {
                    return;
                }
            }
            let reply = format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n");
            let _ = stream.write_all(&[reply.as_bytes(), &received[head..]].concat()).await;
            let _ = stream.shutdown().await;
        })
        .await
    }

    pub fn site(&self) -> Site<'static> {
        (NAME, self.port)
    }

    pub fn open(&self) -> usize {
        self.open.load(Relaxed)
    }

    pub fn accepted(&self) -> usize {
        self.accepted.load(Relaxed)
    }
}

impl Drop for Tcp {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// UDP 回声。按数据报开头的 32 位序号计数，重放和丢失都能分辨。
pub struct Udp {
    pub address: SocketAddr,
    seen: Arc<Mutex<HashMap<u32, usize>>>,
    task: JoinHandle<()>,
}

impl Udp {
    pub async fn echo(host: IpAddr) -> Self {
        let socket = UdpSocket::bind((host, 0)).await.expect("监听 UDP 目标");
        let address = socket.local_addr().expect("已监听");
        let seen: Arc<Mutex<HashMap<u32, usize>>> = Arc::default();
        let counts = seen.clone();
        let task = tokio::spawn(async move {
            let mut packet = vec![0; 65_536];
            while let Ok((length, peer)) = socket.recv_from(&mut packet).await {
                let number = packet[..length].first_chunk().map_or(u32::MAX, |bytes| u32::from_be_bytes(*bytes));
                *counts.lock().expect("计数锁").entry(number).or_default() += 1;
                let _ = socket.send_to(&packet[..length], peer).await;
            }
        });
        Self { address, seen, task }
    }

    /// 某个序号到达目标的次数。
    pub fn count(&self, number: u32) -> usize {
        self.seen.lock().expect("计数锁").get(&number).copied().unwrap_or_default()
    }

    /// 取走全部计数。
    pub fn take(&self) -> HashMap<u32, usize> {
        std::mem::take(&mut *self.seen.lock().expect("计数锁"))
    }
}

impl Drop for Udp {
    fn drop(&mut self) {
        self.task.abort();
    }
}
