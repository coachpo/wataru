//! Direct 在本机完成设备登记和扫码登录；Provider 通过 Unix socket 委托身份管理。

mod api;
mod application;
mod enrollment;
mod registration;
mod store;
pub use api::{Direct, LoginLease};
pub use application::DirectConfig;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{path::PathBuf, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    time::timeout,
};

const RPC_TIMEOUT: Duration = Duration::from_secs(15);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_REPLY: u64 = 1024 * 1024;
const LOGIN_EXPIRED: i32 = 1120;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Client,
    Host,
}

impl Role {
    /// Name of the local device profile used when no configuration is supplied.
    pub fn default_profile(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Client => "client",
        }
    }
}

/// Show these events only on the controlling terminal. The rendered QR
/// encodes a login challenge and must not be logged or persisted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoginEvent<'a> {
    /// Rendered Unicode QR code for the current login challenge.
    Qr(&'a str),
    /// Fixed progress text with no account material.
    Notice(&'a str),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Authorized,
    LoginRequired,
    Expired,
}

/// 只包含可公开展示的状态，不向调用方返回设备登记材料。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub state: State,
}

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    pub online: bool,
}

/// 一次 WSS 握手使用的短期票据。不可作为状态序列化或打印（ICE 也可含凭据）。
#[derive(Deserialize)]
pub struct Ticket {
    pub signaling_server: String,
    pub token: String,
    pub ice: Value,
}

/// 账号房间的短期授权。ICE 不在房间里，配对成功后才由控制信令交付。
pub struct Room {
    pub role: Role,
    pub signaling_list: Vec<String>,
    pub token: String,
    pub ws_connect_timeout_ms: u64,
    pub client_id: String,
    pub device_id: String,
    pub controller_platform: u32,
    pub client_version: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum Error {
    #[error(
        "this build bundles a loopback test application, not an account service; use --config with an isolated test endpoint"
    )]
    TestApplication,
    #[error("no application signing key available for this issuer")]
    MissingKey,
    #[error("account API rejected request (code {0})")]
    Api(i64),
    #[error("invalid direct identity configuration")]
    InvalidConfig,
    #[error("identity state could not be opened or saved")]
    Storage,
    #[error("another device login is already in progress")]
    Busy,
    #[error("interactive login cancelled or no controlling terminal")]
    Cancelled,
    #[error("login required or expired")]
    LoginRequired,
    #[error("identity service unavailable")]
    Unavailable,
    #[error("identity service timed out")]
    Timeout,
    #[error("identity request denied")]
    Denied,
    #[error("invalid identity provider response")]
    InvalidResponse,
    #[error("invalid identity profile or target device")]
    InvalidRequest,
}

impl Error {
    pub fn requires_login(&self) -> bool {
        *self == Self::LoginRequired
    }
}

#[derive(Serialize)]
struct Request<'a> {
    action: &'static str,
    profile: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<Role>,
    #[serde(skip_serializing_if = "Option::is_none")]
    device: Option<&'a str>,
}

#[derive(Deserialize)]
struct Reply {
    code: i32,
    data: Option<Value>,
}

/// 每次操作使用新的 Unix 连接。中断后不自动重放登录或建房请求。
#[derive(Clone)]
pub struct Provider {
    socket: PathBuf,
    profile: String,
}

impl Provider {
    pub fn new(socket: PathBuf, profile: String) -> Self {
        Self { socket, profile }
    }

    /// 首次授权或重新授权。交互由提供者完成，仅当前显式命令可以发起。
    pub async fn login(&self) -> Result<Status, Error> {
        let status: Status = self.call("login", None, None, LOGIN_TIMEOUT).await?;
        if status.state != State::Authorized {
            return Err(Error::LoginRequired);
        }
        Ok(status)
    }

    pub async fn status(&self) -> Result<Status, Error> {
        self.call("status", None, None, RPC_TIMEOUT).await
    }

    pub async fn devices(&self) -> Result<Vec<Device>, Error> {
        self.call("devices", None, None, RPC_TIMEOUT).await
    }

    /// 客户端明确选择一个设备；服务端只接收提供者授权的配对。
    pub async fn room(&self, role: Role, device: Option<&str>) -> Result<Ticket, Error> {
        if !matches!((role, device), (Role::Host, None) | (Role::Client, Some(_)))
            || device.is_some_and(|id| id.trim().is_empty())
        {
            return Err(Error::InvalidRequest);
        }
        let ticket: Ticket = self.call("room", Some(role), device, RPC_TIMEOUT).await?;
        if ticket.token.is_empty() || ticket.signaling_server.is_empty() || !ticket.ice.is_object()
        {
            return Err(Error::InvalidResponse);
        }
        Ok(ticket)
    }

    async fn call<T: DeserializeOwned>(
        &self,
        action: &'static str,
        role: Option<Role>,
        device: Option<&str>,
        limit: Duration,
    ) -> Result<T, Error> {
        if self.profile.trim().is_empty() {
            return Err(Error::InvalidRequest);
        }
        let request = Request {
            action,
            profile: &self.profile,
            role,
            device,
        };
        let mut bytes = serde_json::to_vec(&request).map_err(|_| Error::InvalidRequest)?;
        bytes.push(b'\n');
        let reply = timeout(limit, async {
            let mut socket = UnixStream::connect(&self.socket).await?;
            socket.write_all(&bytes).await?;
            let mut buffer = Vec::new();
            BufReader::new(socket.take(MAX_REPLY))
                .read_until(b'\n', &mut buffer)
                .await?;
            Ok::<_, std::io::Error>(buffer)
        })
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(|_| Error::Unavailable)?;

        if reply.last() != Some(&b'\n') {
            return Err(Error::InvalidResponse);
        }
        // 先按状态码分类，避免把拒绝时返回的空对象当作成功响应解析。
        let reply: Reply = serde_json::from_slice(&reply).map_err(|_| Error::InvalidResponse)?;
        match reply.code {
            0 => serde_json::from_value(reply.data.ok_or(Error::InvalidResponse)?)
                .map_err(|_| Error::InvalidResponse),
            LOGIN_EXPIRED => Err(Error::LoginRequired),
            _ => Err(Error::Denied),
        }
    }
}
