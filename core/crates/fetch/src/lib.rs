//! 直接连接的 HTTPS GET，供规则更新使用。
//!
//! 只信任内置的公共 CA，不读取系统、环境或本应用的代理设置：更新规则不能依赖正在被更新的规则。

use bytes::BytesMut;
use std::{
    sync::{Mutex, atomic::AtomicBool},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use tokio_rustls::client::TlsStream;
use twinferry_base::{Abort, Fault, Result, Target, clock::within, dial::Dial, fault::RESET, resolve::Resolver};
use twinferry_http1::{Body, BodyReader, Framing, HeadReader, ResponseHead, Version};
use twinferry_policy::{Fetch, Reply};
use twinferry_tls::{Trust, WebTls, received};
use url::{Position, Url};

/// 从发起请求到收到完整响应头的期限。
const HEAD_LIMIT: Duration = Duration::from_secs(10);
const MAX_HEAD: usize = 64 * 1024;
const MAX_REDIRECTS: usize = 5;

/// 分块下载会向同一主机发起几十个请求，空闲连接留作复用。
pub struct Https {
    web: WebTls,
    resolver: Resolver,
    idle: Mutex<Vec<(Target, Connection)>>,
}

struct Connection {
    stream: TlsStream<TcpStream>,
    input: BytesMut,
}

impl Default for Https {
    fn default() -> Self {
        Self::with_trust(&Trust::bundled())
    }
}

impl Fetch for Https {
    async fn get(&self, url: &str, headers: &[(&str, &str)], signal: &Abort) -> Result<Reply> {
        signal.attempt(Box::pin(self.follow(url, headers, signal))).await
    }
}

impl Https {
    pub fn with_trust(trust: &Trust) -> Self {
        Self { web: WebTls::new(trust), resolver: Resolver::new(Duration::ZERO), idle: Mutex::default() }
    }

    async fn follow(&self, url: &str, headers: &[(&str, &str)], signal: &Abort) -> Result<Reply> {
        let refused = || Fault::plain("规则下载重定向无效");
        let mut url = Url::parse(url).map_err(|_| refused())?;
        for _ in 0..=MAX_REDIRECTS {
            let (head, connection, target) = within(HEAD_LIMIT, self.request(&url, headers, signal))
                .await
                .unwrap_or_else(|| Err(Fault::timed_out("等待规则响应超时")))?;
            let location = head.headers.get("location").filter(|_| matches!(head.status, 301 | 302 | 303 | 307 | 308));
            if let Some(location) = location {
                let next = std::str::from_utf8(location).ok().and_then(|location| url.join(location).ok());
                url = next
                    .filter(|next| next.scheme() == "https" && next.username().is_empty() && next.password().is_none())
                    .ok_or_else(refused)?;
                continue;
            }
            let body = self.receive(&head, connection, target).await?;
            let content_range = head.headers.get("content-range").map(|value| String::from_utf8_lossy(value).into());
            return Ok(Reply { status: head.status, content_range, final_url: url.into(), body });
        }
        Err(refused())
    }

    /// 发出请求并读到响应头。
    async fn request(
        &self,
        url: &Url,
        headers: &[(&str, &str)],
        signal: &Abort,
    ) -> Result<(ResponseHead, Connection, Target)> {
        let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
        let target = Target::new(host, url.port_or_known_default().unwrap_or(443));
        let mut request = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: TwinFerry\r\n",
            &url[Position::BeforePath..Position::AfterQuery],
            &url[Position::BeforeHost..Position::AfterPort],
        );
        for (name, value) in headers {
            request += &format!("{name}: {value}\r\n");
        }
        request += "\r\n";
        // 空闲连接可能刚被对端关闭。GET 可以安全重发，换新连接再试一次。
        if let Some(idle) = self.reuse(&target)
            && let Ok((head, connection)) = idle.exchange(&request).await
        {
            return Ok((head, connection, target));
        }
        let dial = Dial { target: &target, timeout: HEAD_LIMIT, resolver: &self.resolver, avoid: None, signal };
        let stream = dial.open(&AtomicBool::new(false)).await?;
        let connection = Connection { stream: self.web.connect(stream, host).await?, input: BytesMut::new() };
        let (head, connection) = connection.exchange(&request).await?;
        Ok((head, connection, target))
    }

    /// 收全正文，连接还能使用时留作复用。
    async fn receive(&self, head: &ResponseHead, mut connection: Connection, target: Target) -> Result<Vec<u8>> {
        let mut reader = BodyReader::new(head.framing, None);
        let mut body = Vec::new();
        loop {
            let part = match reader.next(&mut connection.input)? {
                Some(part) => part,
                None if connection.fill().await? => continue,
                // 只有靠关闭定界的正文可以在这里结束。
                None => reader.finish().map_err(|_| cut_short())?,
            };
            let Body::Data(data) = part else { break };
            body.extend_from_slice(&data);
        }
        let reusable = head.version == Version::Http11
            && head.framing != Framing::Close
            && !head.headers.has_token("connection", "close")
            && connection.input.is_empty();
        if reusable {
            self.idle.lock().expect("空闲连接锁").push((target, connection));
        }
        Ok(body)
    }

    fn reuse(&self, target: &Target) -> Option<Connection> {
        let mut idle = self.idle.lock().expect("空闲连接锁");
        let index = idle.iter().position(|(known, _)| known == target)?;
        Some(idle.swap_remove(index).1)
    }
}

impl Connection {
    async fn exchange(mut self, request: &str) -> Result<(ResponseHead, Self)> {
        self.stream.write_all(request.as_bytes()).await?;
        self.stream.flush().await?;
        let mut reader = HeadReader::new(Some(MAX_HEAD));
        loop {
            if let Some(head) = reader.response(&mut self.input, "GET")? {
                return Ok((head, self));
            }
            if !self.fill().await? {
                return Err(cut_short());
            }
        }
    }

    /// 继续读取，对端已关闭时返回 false。
    async fn fill(&mut self) -> Result<bool> {
        Ok(received(self.stream.read_buf(&mut self.input).await)? > 0)
    }
}

fn cut_short() -> Fault {
    Fault::new(RESET, "连接在响应完成前关闭")
}
