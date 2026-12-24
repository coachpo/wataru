//! Device enrollment, interactive sign-in and account room admission.

mod api;
mod application;
mod enrollment;
mod registration;
mod store;
pub use api::{Direct, LoginLease};
pub use application::{DirectConfig, serves_accounts};
pub use enrollment::Qr;

use serde::{Deserialize, Serialize};
use std::time::Duration;

const RPC_TIMEOUT: Duration = Duration::from_secs(15);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_REPLY: u64 = 1024 * 1024;
const LOGIN_EXPIRED: i32 = 1120;

/// What an interactive login shows to the operator who started it.
#[derive(Clone, Copy)]
pub enum LoginEvent<'a> {
    /// The current challenge. Never log or persist it.
    Qr(&'a Qr),
    Progress(Progress),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Progress {
    /// Back to waiting for a scan of the same code.
    Waiting,
    Scanned,
    /// A new code follows.
    Expired,
    /// The status check failed without an answer. A new code follows.
    Interrupted,
    Confirmed,
}

impl Progress {
    /// Fixed text with no account material.
    pub fn notice(self) -> &'static str {
        match self {
            Self::Waiting => "Waiting for scan...",
            Self::Scanned => "Scanned. Confirm on your phone.",
            Self::Expired => "QR code expired; generating a new one",
            Self::Interrupted => "QR status check interrupted; refreshing the QR code",
            Self::Confirmed => "Confirmed. Completing sign-in...",
        }
    }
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

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    /// Chosen by whoever registered or shared the device. Display it only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub online: bool,
}

/// 账号房间的短期授权。ICE 不在房间里，配对成功后才由控制信令交付。
pub struct Room {
    pub signaling_list: Vec<String>,
    pub token: String,
    pub ws_connect_timeout_ms: u64,
}

/// How a viewer introduces itself in the tool request of a joined room.
pub struct Controller {
    pub device_id: String,
    pub version: String,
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
    #[error("invalid account service response")]
    InvalidResponse,
    #[error("invalid account request")]
    InvalidRequest,
}

impl Error {
    pub fn requires_login(&self) -> bool {
        *self == Self::LoginRequired
    }
}
