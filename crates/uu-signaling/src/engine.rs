//! 两条信令路径共享的 WSS、Engine.IO 4 和默认命名空间。
//! 握手、信任和失活期限不能因房间来源而改变。

use super::{
    Error,
    packet::{Decoder, Packet},
};
use futures_util::{SinkExt, StreamExt};
use rustls::{ClientConfig, RootCertStore};
use serde::Deserialize;
use serde_json::Value;
use std::{path::Path, sync::Arc, time::Duration};
use tokio::{
    net::TcpStream,
    time::{Instant, timeout, timeout_at},
};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config,
    tungstenite::{
        Error as WsError, Message,
        client::IntoClientRequest,
        http::header::{AUTHORIZATION, HeaderValue, SEC_WEBSOCKET_EXTENSIONS},
        protocol::{WebSocketConfig, frame::coding::CloseCode},
    },
};

const IO_TIMEOUT: Duration = Duration::from_secs(15);
pub(super) const MAX_MESSAGE: usize = 2 * 1024 * 1024;
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub(super) enum Authorization<'a> {
    Provider(&'a str),
    Room(&'a str),
}

pub(super) struct Engine {
    ws: Socket,
    ping_window: Duration,
    deadline: Instant,
    // The local provider contract never accepts ack or binary envelopes.
    room_decoder: Option<Decoder>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Open {
    ping_interval: u32,
    ping_timeout: u32,
}

fn transport_error(e: WsError) -> Error {
    match e {
        WsError::Http(response) if response.status() == 401 => Error::LoginRequired,
        WsError::Http(response) if response.status() == 403 => Error::Denied,
        WsError::Tls(_) => Error::Tls,
        WsError::Io(e) if e.kind() == std::io::ErrorKind::InvalidData => Error::Tls,
        WsError::Io(_) | WsError::ConnectionClosed | WsError::AlreadyClosed => Error::Disconnected,
        WsError::Protocol(
            tokio_tungstenite::tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
        ) => Error::Disconnected,
        _ => Error::Protocol,
    }
}

async fn socket(
    url: &str,
    auth: Authorization<'_>,
    ca_file: Option<&Path>,
) -> Result<Socket, Error> {
    let mut request = url
        .into_client_request()
        .map_err(|_| Error::InvalidTicket)?;
    if request.uri().scheme_str() != Some("wss")
        || request
            .uri()
            .authority()
            .is_none_or(|a| a.as_str().contains('@'))
    {
        return Err(Error::InvalidTicket);
    }
    let mut header = match auth {
        Authorization::Provider("") | Authorization::Room("") => return Err(Error::InvalidTicket),
        Authorization::Provider(token) => HeaderValue::from_str(&format!("Bearer {token}")),
        Authorization::Room(token) => HeaderValue::from_str(token),
    }
    .map_err(|_| Error::InvalidTicket)?;
    header.set_sensitive(true);
    match auth {
        Authorization::Provider(_) => request.headers_mut().insert(AUTHORIZATION, header),
        Authorization::Room(_) => request.headers_mut().insert("X-NRD-AUTH", header),
    };

    let mut roots = RootCertStore::empty();
    if let Some(path) = ca_file {
        let bytes = tokio::fs::read(path).await.map_err(|_| Error::Tls)?;
        for der in rustls_pemfile::certs(&mut &bytes[..]) {
            roots
                .add(der.map_err(|_| Error::Tls)?)
                .map_err(|_| Error::Tls)?;
        }
        if roots.is_empty() {
            return Err(Error::Tls);
        }
    } else {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        for path in [
            "/etc/ssl/certs/ca-certificates.crt",
            "/etc/pki/tls/certs/ca-bundle.crt",
            "/etc/ssl/cert.pem",
        ] {
            if let Ok(bytes) = tokio::fs::read(path).await {
                for cert in rustls_pemfile::certs(&mut &bytes[..]).flatten() {
                    let _ = roots.add(cert);
                }
            }
        }
    }
    let tls = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|_| Error::Tls)?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE));
    let (ws, response) = connect_async_tls_with_config(
        request,
        Some(config),
        true,
        Some(Connector::Rustls(Arc::new(tls))),
    )
    .await
    .map_err(|error| match (transport_error(error), auth) {
        // A rejected room ticket is not evidence that the underlying
        // account authorization has expired.
        (Error::LoginRequired, Authorization::Room(_)) => Error::RoomExpired,
        (other, _) => other,
    })?;
    // tungstenite 验证状态码、Upgrade 和 Accept，但不处理未请求的扩展。
    if response.headers().contains_key(SEC_WEBSOCKET_EXTENSIONS) {
        return Err(Error::Protocol);
    }
    Ok(ws)
}

async fn read(ws: &mut Socket) -> Result<Message, Error> {
    ws.next()
        .await
        .ok_or(Error::Disconnected)?
        .map_err(transport_error)
}

impl Engine {
    pub(super) async fn open(
        url: &str,
        auth: Authorization<'_>,
        ca_file: Option<&Path>,
        limit: Option<Duration>,
    ) -> Result<Self, Error> {
        timeout(limit.unwrap_or(IO_TIMEOUT), async {
            let room_decoder = matches!(auth, Authorization::Room(_)).then(Decoder::default);
            let mut ws = socket(url, auth, ca_file).await?;
            let Message::Text(open) = read(&mut ws).await? else {
                return Err(Error::Protocol);
            };
            let open: Open = serde_json::from_str(open.strip_prefix('0').ok_or(Error::Protocol)?)
                .map_err(|_| Error::Protocol)?;
            if open.ping_interval == 0 || open.ping_timeout == 0 {
                return Err(Error::Protocol);
            }
            let ping_window =
                Duration::from_millis(u64::from(open.ping_interval) + u64::from(open.ping_timeout));
            let mut engine = Self {
                ws,
                ping_window,
                deadline: Instant::now() + ping_window,
                room_decoder,
            };
            engine.text("40".into()).await?;
            loop {
                let message = engine.read().await?;
                if let Message::Text(t) = &message
                    && let Some(data) = t.strip_prefix("40")
                {
                    if data.is_empty()
                        || serde_json::from_str::<Value>(data).is_ok_and(|v| v["sid"].is_string())
                    {
                        return Ok(engine);
                    }
                    return Err(Error::Protocol);
                }
                if let Some(packet) = engine.handle(message).await? {
                    packet.check()?;
                    return Err(Error::Protocol);
                }
            }
        })
        .await
        .map_err(|_| Error::Timeout)?
    }

    pub(super) async fn write(&mut self, msg: Message) -> Result<(), Error> {
        if msg.len() > MAX_MESSAGE {
            return Err(Error::Protocol);
        }
        timeout_at(
            self.deadline.min(Instant::now() + IO_TIMEOUT),
            self.ws.send(msg),
        )
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(transport_error)
    }

    pub(super) async fn text(&mut self, text: String) -> Result<(), Error> {
        self.write(Message::text(text)).await
    }

    // read 只获取一个完整帧，选中分支后才执行心跳应答等不能取消的写操作。
    pub(super) async fn read(&mut self) -> Result<Message, Error> {
        if Instant::now() >= self.deadline {
            return Err(Error::Timeout);
        }
        timeout_at(self.deadline, read(&mut self.ws))
            .await
            .map_err(|_| Error::Timeout)?
    }

    pub(super) async fn next_packet(&mut self) -> Result<Packet, Error> {
        loop {
            let message = self.read().await?;
            if let Some(packet) = self.handle(message).await? {
                return Ok(packet);
            }
        }
    }

    pub(super) async fn handle(&mut self, message: Message) -> Result<Option<Packet>, Error> {
        let text = match message {
            Message::Text(t) => t,
            binary @ Message::Binary(_) => {
                return self
                    .room_decoder
                    .as_mut()
                    .ok_or(Error::Protocol)?
                    .push(binary);
            }
            Message::Ping(_) => {
                // tungstenite 已排队 WebSocket Pong。它不能刷新 Engine.IO 心跳期限。
                timeout_at(
                    self.deadline.min(Instant::now() + IO_TIMEOUT),
                    self.ws.flush(),
                )
                .await
                .map_err(|_| Error::Timeout)?
                .map_err(transport_error)?;
                return Ok(None);
            }
            Message::Pong(_) => return Ok(None),
            // 只有明确的传输故障才允许上层考虑保留已有 RTC。策略撤销和主动
            // 离开不能归类为可忽略的控制面中断，也不回显服务端的 reason。
            Message::Close(frame) => {
                return Err(match frame.map(|f| f.code) {
                    Some(CloseCode::Policy) => Error::Denied,
                    Some(
                        CloseCode::Away | CloseCode::Error | CloseCode::Restart | CloseCode::Again,
                    ) => Error::Disconnected,
                    _ => Error::Released,
                });
            }
            _ => return Err(Error::Protocol),
        };
        if let Some(payload) = text.strip_prefix('2') {
            self.deadline = Instant::now() + self.ping_window;
            self.text(format!("3{payload}")).await?;
            return Ok(None);
        }
        if matches!(text.as_str(), "41" | "1") {
            return Err(Error::Released);
        }
        if let Some(reason) = text.strip_prefix("44") {
            if self.room_decoder.is_some()
                && serde_json::from_str::<Value>(reason).is_ok_and(|v| v["code"] == 1120)
            {
                return Err(Error::LoginRequired);
            }
            return Err(Error::Denied);
        }
        match &mut self.room_decoder {
            Some(decoder) => decoder.push(Message::Text(text)),
            None => Packet::provider(&text).map(Some),
        }
    }

    pub(super) async fn close(&mut self) {
        let _ = self.text("41".into()).await;
        let _ = self.ws.close(None).await;
    }
}
