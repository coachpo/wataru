// SPDX-License-Identifier: GPL-3.0-or-later

use serde::Serialize;
use std::io;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid configuration: {0}")]
    Config(&'static str),
    #[error("another client already runs with this state directory")]
    Running,
    #[error("local I/O: {0}")]
    Io(#[from] io::Error),
    #[error("nobody confirmed the sign-in in time")]
    LoginTimeout,
    #[error("the selected device is offline")]
    DeviceOffline,
    #[error("the selected device is not available to this account")]
    DeviceMissing,
    #[error("the selected device is online but refused a session (code {0})")]
    DeviceRefused(i64),
    #[error("the selected device did not answer; it may be serving another client")]
    DeviceSilent,
    #[error(transparent)]
    Identity(#[from] uu_identity::Error),
    #[error(transparent)]
    Signal(#[from] uu_signaling::Error),
    #[error("data session: {0}")]
    Rtc(#[from] uu_rtc::Error),
    #[error("data session: invalid remote trickle ICE candidate")]
    InvalidTrickle,
    #[error("data session establishment timed out")]
    SetupTimeout,
    #[error("data session ended: {0}")]
    Lost(Box<Error>),
    #[error("the host no longer accepts connections in this session")]
    Quiesced,
    #[error("another login took over")]
    Replaced,
}

/// Stable names for programs. The message is for people and logs.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Code {
    // Only from a command, or before exiting
    InvalidConfig,
    AlreadyRunning,
    Application,
    Storage,
    Io,
    Cancelled,
    LoginBusy,
    LoginTimeout,
    // Also as the reason why there is no session
    LoginRequired,
    ServiceUnreachable,
    ServiceRejected,
    DeviceOffline,
    DeviceMissing,
    DeviceUnavailable,
    NegotiationFailed,
    SessionLost,
}

impl Error {
    pub fn code(&self) -> Code {
        use uu_identity::Error as Identity;
        use uu_signaling::Error as Signal;
        match self {
            Self::Config(_) => Code::InvalidConfig,
            Self::Running => Code::AlreadyRunning,
            Self::Io(_) => Code::Io,
            Self::LoginTimeout => Code::LoginTimeout,
            Self::DeviceOffline => Code::DeviceOffline,
            Self::DeviceMissing => Code::DeviceMissing,
            Self::DeviceRefused(_) | Self::DeviceSilent => Code::DeviceUnavailable,
            Self::Identity(error) => match error {
                Identity::TestApplication | Identity::MissingKey | Identity::InvalidConfig => {
                    Code::Application
                }
                Identity::Storage => Code::Storage,
                Identity::Busy => Code::LoginBusy,
                Identity::Cancelled => Code::Cancelled,
                Identity::LoginRequired => Code::LoginRequired,
                Identity::Unavailable | Identity::Timeout => Code::ServiceUnreachable,
                Identity::Api(_)
                | Identity::Denied
                | Identity::InvalidResponse
                | Identity::InvalidRequest => Code::ServiceRejected,
            },
            Self::Signal(error) => match error {
                Signal::LoginRequired => Code::LoginRequired,
                Signal::Disconnected | Signal::Timeout | Signal::Tls => Code::ServiceUnreachable,
                Signal::Released | Signal::Rejected(_) => Code::DeviceUnavailable,
                Signal::InvalidTicket | Signal::RoomExpired | Signal::Denied | Signal::Protocol => {
                    Code::ServiceRejected
                }
            },
            Self::Rtc(_) | Self::InvalidTrickle | Self::SetupTimeout => Code::NegotiationFailed,
            Self::Lost(error) => match error.code() {
                Code::LoginRequired => Code::LoginRequired,
                _ => Code::SessionLost,
            },
            Self::Quiesced | Self::Replaced => Code::SessionLost,
        }
    }

    pub fn requires_login(&self) -> bool {
        self.code() == Code::LoginRequired
    }

    /// Nothing the next attempt could change.
    pub fn fatal(&self) -> bool {
        matches!(self.code(), Code::Application | Code::Storage | Code::Io)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lost_session_keeps_only_the_cause_the_user_must_act_on() {
        let lost = |error: Error| Error::Lost(Box::new(error)).code();
        assert_eq!(lost(uu_rtc::Error::Ice.into()), Code::SessionLost);
        assert_eq!(
            lost(uu_signaling::Error::Released.into()),
            Code::SessionLost
        );
        assert_eq!(
            lost(uu_signaling::Error::LoginRequired.into()),
            Code::LoginRequired
        );
        assert_eq!(
            Error::from(uu_rtc::Error::Ice).code(),
            Code::NegotiationFailed
        );
    }
}
