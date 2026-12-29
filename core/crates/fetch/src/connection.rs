//! 一条已核对网站身份的 HTTP/1.1 连接。

use bytes::BytesMut;
use std::io::ErrorKind;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use tokio_rustls::client::TlsStream;
use url::{Position, Url};
use wataru_base::{Fault, Result, fault::RESET};
use wataru_http1::{Body, BodyReader, Framing, HeadReader, ResponseHead, Version};
use wataru_tls::{WebTls, received};

/// 一次只处理一个请求，正文收全之后才能发下一个。
pub struct Connection {
    stream: TlsStream<TcpStream>,
    input: BytesMut,
    /// 最近一次请求给出的上限，响应头和正文之后的尾部各自适用。
    limit: usize,
}

impl Connection {
    /// 在已接通的连接内握手，核对证书属于 `host`。不设期限。
    pub async fn open(web: &WebTls, stream: TcpStream, host: &str) -> Result<Self> {
        Ok(Self { stream: web.connect(stream, host).await?, input: BytesMut::new(), limit: 0 })
    }

    /// 请求 `url`，读到响应头为止。`fields` 是 `Host` 之外的全部请求字段，`limit` 限制响应头的字节数，
    /// 正文之后的尾部同样适用。
    pub async fn get(mut self, url: &Url, fields: &[(&str, &str)], limit: usize) -> Result<(ResponseHead, Self)> {
        let mut request = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\n",
            &url[Position::BeforePath..Position::AfterQuery],
            &url[Position::BeforeHost..Position::AfterPort],
        );
        for (name, value) in fields {
            request += &format!("{name}: {value}\r\n");
        }
        request += "\r\n";
        self.stream.write_all(request.as_bytes()).await?;
        self.stream.flush().await?;
        self.limit = limit;
        let mut reader = HeadReader::new(Some(limit));
        loop {
            if let Some(head) = reader.response(&mut self.input, "GET")? {
                return Ok((head, self));
            }
            if !self.fill().await? {
                return Err(cut_short());
            }
        }
    }

    /// 收全 `head` 之后的正文。每收到一段，先把长度交给 `admit`，它返回错误时放弃。
    pub async fn body<E: From<Fault>>(
        &mut self,
        head: &ResponseHead,
        mut admit: impl FnMut(usize) -> Result<(), E>,
    ) -> Result<Vec<u8>, E> {
        let mut reader = BodyReader::new(head.framing, Some(self.limit));
        let mut body = Vec::new();
        loop {
            let part = match reader.next(&mut self.input)? {
                Some(part) => part,
                None if self.fill().await? => continue,
                // 只有靠关闭定界的正文可以在这里结束。
                None => reader.finish().map_err(|_| cut_short())?,
            };
            let Body::Data(data) = part else { return Ok(body) };
            admit(data.len())?;
            body.extend_from_slice(&data);
        }
    }

    /// 正文收全之后，能否用于下一个请求。
    pub(crate) fn is_reusable(&self, head: &ResponseHead) -> bool {
        head.version == Version::Http11
            && head.framing != Framing::Close
            && !head.headers.has_token("connection", "close")
            && self.input.is_empty()
    }

    /// 只有收到 TLS close_notify 才能用关闭定界。按长度或分块收全的正文不再调用这里。
    async fn fill(&mut self) -> Result<bool> {
        match self.stream.read_buf(&mut self.input).await {
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => Err(cut_short()),
            result => Ok(received(result)? > 0),
        }
    }
}

fn cut_short() -> Fault {
    Fault::new(RESET, "连接在响应完成前关闭")
}
