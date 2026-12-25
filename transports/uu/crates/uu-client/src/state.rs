// SPDX-License-Identifier: GPL-3.0-or-later

use crate::error::{Code, Error};
use serde::Serialize;
use std::{
    collections::BTreeSet,
    net::SocketAddr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uu_identity::State as Identity;
use uu_wire::Reason;

/// Raised for incompatible changes to the options, events or their fields.
pub const CONTROL: u32 = 1;
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Session {
    WaitingLogin,
    /// No data session yet since the start or since waiting for a login.
    Connecting,
    /// Both channels opened and the host spoke on CONTROL. Only a matched
    /// positive mapping reply can confirm a connection to the target.
    Connected,
    /// The last data session was lost.
    Reconnecting,
}

/// The host's latest answer to a request for the target in this session.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    Unknown,
    /// A TCP connection, not a check of what runs there.
    Accepted,
    Refused,
    Timeout,
    /// The host has no room for another stream.
    Busy,
    Failed,
}

impl From<Result<(), Reason>> for Target {
    fn from(answer: Result<(), Reason>) -> Self {
        match answer {
            Ok(()) => Self::Accepted,
            Err(Reason::Refused) => Self::Refused,
            Err(Reason::Timeout) => Self::Timeout,
            Err(Reason::Busy) => Self::Busy,
            Err(_) => Self::Failed,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Fault {
    pub code: Code,
    pub message: String,
}

impl From<&Error> for Fault {
    fn from(error: &Error) -> Self {
        Self {
            code: error.code(),
            message: error.to_string(),
        }
    }
}

/// Safe to show and store: no account data, tickets, descriptions or codes
/// for signing in.
#[derive(Clone, Debug, Serialize)]
pub struct State {
    #[serde(skip)]
    pub channels: uu_rtc::Progress,
    role: &'static str,
    version: &'static str,
    control: u32,
    pub listen: SocketAddr,
    pub identity: Identity,
    pub device: String,
    /// As last reported by the account service.
    pub device_online: Option<bool>,
    pub session: Session,
    /// Counts data sessions since the start.
    pub generation: u64,
    /// From the selected ICE candidates: p2p, relay or unknown.
    pub route: &'static str,
    /// Only the supervising process needs outer routing hints. In particular
    /// never publish these via the ordinary status socket.
    #[serde(skip)]
    pub outside: BTreeSet<String>,
    pub target: String,
    pub target_state: Target,
    /// Why there is no data session.
    pub error: Option<Fault>,
    /// Unix milliseconds of the next attempt, while waiting for it.
    pub retry_at: Option<u64>,
}

impl State {
    pub fn new(listen: SocketAddr, identity: Identity, device: String, target: String) -> Self {
        Self {
            role: "client",
            channels: uu_rtc::Progress::default(),
            version: VERSION,
            control: CONTROL,
            listen,
            identity,
            device,
            device_online: None,
            session: Session::Connecting,
            generation: 0,
            route: "unknown",
            outside: BTreeSet::new(),
            target,
            target_state: Target::Unknown,
            error: None,
            retry_at: None,
        }
    }

    /// The account service just let this client join the device, so it is no
    /// longer offline or missing. Any other reason stays until there is a session.
    pub fn admitted(&mut self) {
        self.device_online = Some(true);
        self.error
            .take_if(|fault| matches!(fault.code, Code::DeviceOffline | Code::DeviceMissing));
    }

    /// Report the latest failure. The aftermath of a failed negotiation leaves
    /// that failure in place, but not what has replaced it since.
    pub fn failed(&mut self, fault: Fault, aftermath: bool) {
        let negotiation = |shown: &Fault| shown.code == Code::NegotiationFailed;
        if !aftermath || !self.error.as_ref().is_some_and(negotiation) {
            self.error = Some(fault);
        }
    }
}

pub fn unix_ms(delay: Duration) -> u64 {
    let at = SystemTime::now() + delay;
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |t| t.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joining_a_device_ends_only_what_contradicts_it() {
        let listen = "127.0.0.1:1".parse().unwrap();
        let mut state = State::new(listen, Identity::Authorized, "id".into(), "target".into());
        for (error, kept) in [
            (Error::DeviceOffline, false),
            (Error::DeviceMissing, false),
            (Error::DeviceSilent, true),
            (Error::SetupTimeout, true),
        ] {
            state.device_online = Some(false);
            state.error = Some(Fault::from(&error));
            state.admitted();
            assert_eq!(state.device_online, Some(true));
            assert_eq!(state.error.is_some(), kept, "{error}");
        }
    }

    #[test]
    fn only_a_failed_negotiation_outlasts_its_aftermath() {
        let listen = "127.0.0.1:1".parse().unwrap();
        let mut state = State::new(listen, Identity::Authorized, "id".into(), "target".into());
        let refused = || Fault::from(&Error::DeviceSilent);
        for (error, aftermath, shown) in [
            (Error::SetupTimeout, true, Code::NegotiationFailed),
            (Error::SetupTimeout, false, Code::DeviceUnavailable),
            (Error::DeviceOffline, true, Code::DeviceUnavailable),
        ] {
            state.failed(Fault::from(&error), false);
            state.failed(refused(), aftermath);
            assert_eq!(state.error.as_ref().unwrap().code, shown, "{error}");
        }
    }
}
