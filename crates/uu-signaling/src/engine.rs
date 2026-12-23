//! Engine.IO 4 心跳与 Socket.IO 默认命名空间的文本事件。
//! 提供者负责房间配对，信令层只交换本次会话的端点描述。

use super::{Description, Error};
use futures_util::{SinkExt, StreamExt};
use rustls::{ClientConfig, RootCertStore};
use serde::Deserialize;
use serde_json::{Value, json};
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
use uu_identity::Ticket;

const IO_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_MESSAGE: usize = 2 * 1024 * 1024;
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub(super) enum Event {
    Paired(String),
    Description(String, Description),
    Released(String),
}

pub(super) struct Engine {
    ws: Socket,
    ping_window: Duration,
    deadline: Instant,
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

async fn socket(ticket: Ticket, ca_file: Option<&Path>) -> Result<Socket, Error> {
    let mut request = ticket
        .signaling_server
        .into_client_request()
        .map_err(|_| Error::InvalidTicket)?;
    if request.uri().scheme_str() != Some("wss")
        || request
            .uri()
            .authority()
            .is_none_or(|a| a.as_str().contains('@'))
        || ticket.token.is_empty()
    {
        return Err(Error::InvalidTicket);
    }
    let mut auth = HeaderValue::from_str(&format!("Bearer {}", ticket.token))
        .map_err(|_| Error::InvalidTicket)?;
    auth.set_sensitive(true);
    request.headers_mut().insert(AUTHORIZATION, auth);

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
    .map_err(transport_error)?;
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
    pub(super) async fn open(ticket: Ticket, ca_file: Option<&Path>) -> Result<Self, Error> {
        timeout(IO_TIMEOUT, async {
            let mut ws = socket(ticket, ca_file).await?;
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
                if engine.handle(message).await?.is_some() {
                    return Err(Error::Protocol);
                }
            }
        })
        .await
        .map_err(|_| Error::Timeout)?
    }

    pub(super) async fn wait_pair(&mut self) -> Result<String, Error> {
        loop {
            let message = self.read().await?;
            match self.handle(message).await? {
                Some(Event::Paired(session)) => return Ok(session),
                None => {}
                _ => return Err(Error::Protocol),
            }
        }
    }

    async fn text(&mut self, data: String) -> Result<(), Error> {
        if data.len() > MAX_MESSAGE {
            return Err(Error::Protocol);
        }
        timeout_at(
            self.deadline.min(Instant::now() + IO_TIMEOUT),
            self.ws.send(Message::Text(data.into())),
        )
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(transport_error)
    }

    pub(super) async fn send(
        &mut self,
        session: &str,
        description: Description,
    ) -> Result<(), Error> {
        let value = json!(["soac", {"session":session, "data":description}]);
        self.text(format!("42{value}")).await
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

    pub(super) async fn handle(&mut self, message: Message) -> Result<Option<Event>, Error> {
        let text = match message {
            Message::Text(t) => t,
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
        if text.starts_with("44") {
            return Err(Error::Denied);
        }
        let (name, mut body): (String, Value) =
            serde_json::from_str(text.strip_prefix("42").ok_or(Error::Protocol)?)
                .map_err(|_| Error::Protocol)?;
        if name == "expired" {
            return Err(Error::LoginRequired);
        }
        let session = body["session"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(Error::Protocol)?
            .to_owned();
        let event = match name.as_str() {
            "paired" => Event::Paired(session),
            "released" | "left" | "leave" => Event::Released(session),
            "soac" => Event::Description(
                session,
                serde_json::from_value(body["data"].take()).map_err(|_| Error::Protocol)?,
            ),
            _ => return Err(Error::Protocol),
        };
        Ok(Some(event))
    }

    pub(super) async fn close(&mut self) {
        let _ = self.text("41".into()).await;
        let _ = self.ws.close(None).await;
    }
}
