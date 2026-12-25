// SPDX-License-Identifier: GPL-3.0-or-later

//! Session lifecycle. One device, one session at a time, reconnected here
//! and nowhere else. The local listener stays the same throughout.

use crate::{
    error::{Code, Error},
    state::{Fault, Session, State, Target, unix_ms},
};
use std::{collections::BTreeSet, net::IpAddr, sync::Arc, time::Duration};
use tokio::{
    net::TcpListener,
    sync::{mpsc, watch},
    time::{Instant, sleep, timeout},
};
use tokio_util::sync::CancellationToken;
use uu_identity::{Controller, Direct, LoginLease, Room, State as Identity};
use uu_mapping::{Link, Stats, ViewerLimits};
use uu_rtc::{Route, Viewer};
use uu_runtime::status::route_name;
use uu_signaling::Signal;
use uu_wire::{Command, Frame, Reply};

/// From the host's grant to an open port mapping tool. The host allows more.
const SETUP_TIMEOUT: Duration = Duration::from_secs(25);
/// A host that takes the request answers within a second or two. One that
/// serves another client stays silent.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(12);
/// How long connections may wait for a session after a loss, the start or a
/// login. A host needs a moment to open its room again.
const GRACE: Duration = Duration::from_secs(15);
/// A host that is not told that its client has left waits for a failed
/// negotiation up to this much longer. It turns every request down until it
/// has opened its room again.
const AFTERMATH: Duration = Duration::from_secs(35);
/// For the host to end the session it was told to end.
const PARTING: Duration = Duration::from_secs(1);
const LOGIN_POLL: Duration = Duration::from_secs(1);
const PIPE_SLOTS: usize = 16;

pub struct Settings {
    pub device: String,
    pub target: uu_wire::Target,
    pub half_closed: Duration,
    pub session: uu_runtime::Session,
}

pub struct Daemon {
    settings: Settings,
    turn_ca: Option<Vec<u8>>,
    account: Direct,
    state: watch::Sender<State>,
    stats: Arc<Stats>,
    stop: CancellationToken,
}

/// The time without a session.
struct Outage {
    since: Instant,
    /// There was a session before.
    lost: bool,
    failures: u32,
    /// The latest failure to negotiate a session.
    negotiated: Option<Instant>,
    /// The last attempt found the device offline.
    offline: bool,
}

impl Outage {
    fn new(lost: bool) -> Self {
        Self {
            since: Instant::now(),
            lost,
            failures: 0,
            negotiated: None,
            offline: false,
        }
    }

    /// Count a failed attempt. True if the host only turned this client down
    /// because of an earlier negotiation, whose failure is then still what the
    /// user has to know.
    fn failed(&mut self, code: Code) -> bool {
        let turned_down = match code {
            Code::DeviceUnavailable | Code::ServiceRejected => true,
            // Between two rooms the host is offline, but not twice in a row.
            Code::DeviceOffline => !self.offline,
            _ => false,
        };
        let aftermath = turned_down && self.negotiated.is_some_and(|at| at.elapsed() < AFTERMATH);
        self.failures += 1;
        self.offline = code == Code::DeviceOffline;
        if code == Code::NegotiationFailed {
            self.negotiated = Some(Instant::now());
        }
        aftermath
    }

    fn delay(&self) -> Duration {
        Duration::from_secs((1 << self.failures.saturating_sub(1).min(5)).min(30))
    }

    /// Until when local connections wait. They fail at once if no session is
    /// expected soon. A client that was just restarted finds the device offline
    /// as well, until the host has opened its room again.
    fn hold(&self, code: Code) -> Instant {
        let expected = match code {
            Code::LoginRequired | Code::DeviceMissing => false,
            Code::DeviceOffline => self.lost || self.failures < 3,
            _ => true,
        };
        if expected {
            self.since + GRACE
        } else {
            Instant::now()
        }
    }
}

impl Daemon {
    pub fn new(
        settings: Settings,
        account: Direct,
        state: watch::Sender<State>,
        stats: Arc<Stats>,
        stop: CancellationToken,
    ) -> Result<Self, Error> {
        let turn_ca = settings
            .session
            .turn_ca
            .as_ref()
            .map(std::fs::read)
            .transpose()?;
        Ok(Self {
            settings,
            turn_ca,
            account,
            state,
            stats,
            stop,
        })
    }

    /// Run until stopped. Only a failure of the local listener or of the
    /// saved login ends it early.
    pub async fn serve(&self, listener: TcpListener) -> Result<(), Error> {
        let (links, changes) = mpsc::channel(1);
        let answered = |answer| {
            let answer = Target::from(answer);
            self.state
                .send_if_modified(|s| std::mem::replace(&mut s.target_state, answer) != answer);
        };
        let limits = ViewerLimits {
            half_closed: self.settings.half_closed,
            ..Default::default()
        };
        let mapping = uu_mapping::viewer(
            listener,
            self.settings.target.clone(),
            limits,
            changes,
            self.stats.clone(),
            &answered,
            self.stop.clone(),
        );
        let sessions = self.sessions(links);
        tokio::pin!(mapping, sessions);
        // Local connections end first, then the session in an orderly way.
        tokio::select! {
            result=&mut mapping=>{
                self.stop.cancel();
                result.map_err(Error::from).and(sessions.await)
            }
            result=&mut sessions=>{
                self.stop.cancel();
                let _ = mapping.await;
                result
            }
        }
    }

    async fn sessions(&self, links: mpsc::Sender<Link>) -> Result<(), Error> {
        let down = async |hold| {
            let _ = links.send(Link::Down { hold }).await;
        };
        let mut outage = Outage::new(false);
        while !self.stop.is_cancelled() {
            let identity = self.account.status()?.state;
            if identity != Identity::Authorized {
                down(Instant::now()).await;
                self.wait_for_login(identity).await?;
                outage = Outage::new(false);
                continue;
            }
            self.state.send_if_modified(|s| {
                std::mem::replace(&mut s.identity, Identity::Authorized) != Identity::Authorized
            });
            if outage.failures == 0 {
                self.state
                    .send_if_modified(|s| s.error.take().is_some() | s.retry_at.take().is_some());
                down(outage.since + GRACE).await;
            }
            let generation = self.state.borrow().generation;
            let Err(error) = self.session(&links).await else {
                break;
            };
            if error.fatal() {
                return Err(error);
            }
            if self.state.borrow().generation != generation {
                outage = Outage::new(true);
            }
            if error.requires_login() {
                // Signed out, or replaced by another login, which deserves a
                // fresh start. The next round finds out.
                outage = Outage::new(outage.lost);
                continue;
            }
            let code = error.code();
            let aftermath = outage.failed(code);
            down(outage.hold(code)).await;
            let delay = outage.delay();
            eprintln!("{error}; next attempt in {}s", delay.as_secs());
            self.state.send_modify(|s| {
                s.route = "unknown";
                if outage.lost {
                    s.session = Session::Reconnecting;
                }
                s.failed(Fault::from(&error), aftermath);
                s.retry_at = Some(unix_ms(delay));
            });
            let changed = async {
                match self.account.lease() {
                    Ok(lease) => replaced(&lease).await,
                    Err(error) => error.into(),
                }
            };
            tokio::select! {
                _=self.stop.cancelled()=>break,
                _=sleep(delay)=>{}
                _=changed=>outage = Outage::new(outage.lost),
            }
            self.state.send_modify(|s| s.retry_at = None);
        }
        Ok(())
    }

    /// Signing in is always a separate, explicit action.
    async fn wait_for_login(&self, identity: Identity) -> Result<(), Error> {
        eprintln!("sign in with 'uu-client login' to continue");
        self.state.send_modify(|s| {
            s.identity = identity;
            s.session = Session::WaitingLogin;
            s.error = Some(Fault::from(&uu_identity::Error::LoginRequired.into()));
            s.retry_at = None;
        });
        while self.account.status()?.state != Identity::Authorized {
            tokio::select! {
                _=self.stop.cancelled()=>return Ok(()),
                _=sleep(LOGIN_POLL)=>{}
            }
        }
        self.state.send_modify(|s| {
            s.identity = Identity::Authorized;
            s.session = Session::Connecting;
            s.error = None;
        });
        Ok(())
    }

    /// Join the host's room once and keep the data session until it ends.
    /// Returns without an error only when stopped.
    async fn session(&self, links: &mpsc::Sender<Link>) -> Result<(), Error> {
        self.state.send_modify(|s| {
            s.channels = uu_rtc::Progress::default();
            s.target_state = Target::Unknown;
        });
        let (room, controller, lease) = tokio::select! {
            _=self.stop.cancelled()=>return Ok(()),
            joined=self.join()=>joined?,
        };
        self.state.send_modify(|s| {
            s.admitted();
            s.channels.stage(uu_rtc::Stage::Room);
            s.outside.extend(Signal::bootstrap(&room));
        });
        let result = self.admitted(room, &controller, &lease, links).await;
        self.state.send_modify(|s| {
            s.outside.retain(|host| host == self.account.issuer_host());
        });
        if result.as_ref().is_err_and(Error::requires_login) {
            lease.expire()?;
        }
        result
    }

    async fn join(&self) -> Result<(Room, Controller, LoginLease<'_>), Error> {
        let device = &self.settings.device;
        match self.account.join(device).await {
            // The service refuses with a bare code. Its device list tells an
            // offline device from one this account can no longer use.
            Err(uu_identity::Error::Api(code)) => {
                let devices = self.account.devices().await?;
                let online = devices.iter().find(|d| d.id == *device).map(|d| d.online);
                self.state.send_modify(|s| s.device_online = online);
                Err(match online {
                    None => Error::DeviceMissing,
                    Some(false) => Error::DeviceOffline,
                    Some(true) => Error::DeviceRefused(code),
                })
            }
            result => Ok(result?),
        }
    }

    async fn admitted(
        &self,
        room: Room,
        controller: &Controller,
        lease: &LoginLease<'_>,
        links: &mpsc::Sender<Link>,
    ) -> Result<(), Error> {
        let revoked = replaced(lease);
        tokio::pin!(revoked);
        let trust = &self.settings.session;
        let mut signal = tokio::select! {
            _=self.stop.cancelled()=>return Ok(()),
            error=&mut revoked=>return Err(error),
            signal=Signal::control_room(
                room,
                controller,
                trust.signaling_ca.as_deref(),
                trust.loopback_only,
            )=>signal?,
        };
        self.state
            .borrow()
            .channels
            .stage(uu_rtc::Stage::ToolGranted);
        let viewer = Viewer::new(trust.network(), signal.ice(), self.turn_ca.as_deref()).await;
        let mut viewer = match viewer {
            Ok(viewer) => viewer,
            Err(error) => {
                signal.close().await;
                return Err(error.into());
            }
        };
        self.state.send_modify(|s| s.channels = viewer.progress());
        let result = tokio::select! {
            biased;
            _=self.stop.cancelled()=>Ok(()),
            error=&mut revoked=>Err(error),
            result=self.converse(&mut signal, &mut viewer, links)=>result,
        };
        if let Err(error) = &result {
            self.lost(error, lease);
        }
        // A host that sees its viewer leave opens the room again at once. One
        // whose data session breaks off first takes that for a failure and
        // waits longer each time.
        signal.close().await;
        let _ = timeout(PARTING, viewer.ended()).await;
        if let Err(error) = viewer.close().await {
            eprintln!("session cleanup: {error}");
        }
        // A rejected login can lose the race against the failure it caused.
        if signal.monitor().await == Err(uu_signaling::Error::LoginRequired) {
            return Err(uu_signaling::Error::LoginRequired.into());
        }
        result
    }

    /// The local connections of an ended session are reset as soon as this
    /// task yields. Whoever then asks for the state must find the reason.
    fn lost(&self, error: &Error, lease: &LoginLease<'_>) {
        if error.requires_login() {
            let _ = lease.expire();
        }
        let identity = self.account.status().map(|status| status.state);
        // Whoever signed in again has nothing left to do.
        let superseded = error.requires_login() && identity == Ok(Identity::Authorized);
        let error = if superseded { &Error::Replaced } else { error };
        self.state.send_if_modified(|s| {
            let connected = s.session == Session::Connected;
            if connected {
                s.session = Session::Reconnecting;
                s.identity = identity.unwrap_or(s.identity);
                s.route = "unknown";
                s.error = Some(Fault::from(error));
            }
            connected
        });
    }

    fn outside(&self, peer: Option<IpAddr>, ice: &[String]) -> BTreeSet<String> {
        std::iter::once(self.account.issuer_host().to_owned())
            .chain(peer.map(|ip| ip.to_string()))
            .chain(ice.iter().cloned())
            .collect()
    }

    async fn converse(
        &self,
        signal: &mut Signal,
        viewer: &mut Viewer,
        links: &mpsc::Sender<Link>,
    ) -> Result<(), Error> {
        let outside = viewer.outside();
        self.state
            .send_modify(|s| s.outside = self.outside(signal.peer_ip(), &outside.borrow()));
        let route = timeout(SETUP_TIMEOUT, negotiate(signal, viewer))
            .await
            .map_err(|_| Error::SetupTimeout)??;
        eprintln!("session connected: {}", route_name(route));
        let (outgoing, commands) = mpsc::channel(PIPE_SLOTS);
        let (replies, incoming) = mpsc::channel(PIPE_SLOTS);
        self.state.send_modify(|s| {
            s.session = Session::Connected;
            s.generation += 1;
            s.route = route_name(route);
            s.outside = self.outside(signal.peer_ip(), &outside.borrow());
            s.target_state = Target::Unknown;
            s.error = None;
        });
        let refused = CancellationToken::new();
        let _ = links
            .send(Link::Up {
                incoming,
                outgoing,
                refused: refused.clone(),
            })
            .await;
        let error = tokio::select! {
            error=self.relay(signal, viewer, replies, commands)=>error,
            _=refused.cancelled()=>Error::Quiesced,
        };
        Err(Error::Lost(Box::new(error)))
    }

    async fn relay(
        &self,
        signal: &mut Signal,
        viewer: &mut Viewer,
        replies: mpsc::Sender<Frame<Reply>>,
        commands: mpsc::Receiver<Frame<Command>>,
    ) -> Error {
        let mut route = viewer.route();
        let mut outside = viewer.outside();
        let mut peer = signal.peer_ip();
        let transport = viewer.drive(replies, commands, self.stop.clone());
        tokio::pin!(transport);
        let mut signaling = true;
        loop {
            tokio::select! {
                event=signal.monitor(),if signaling=>{
                    let error = event.err().unwrap_or(uu_signaling::Error::Released);
                    if !error.disconnected() {
                        return error.into();
                    }
                    // The data session does not depend on the room any more.
                    // The host ends it if the service tells it to.
                    eprintln!("signaling lost; the data session continues");
                    signaling = false;
                    peer = None;
                    self.state.send_modify(|s| s.outside = self.outside(peer, &outside.borrow()));
                }
                Ok(())=outside.changed()=>{
                    let hosts = self.outside(peer, &outside.borrow_and_update());
                    self.state.send_modify(|s| s.outside = hosts);
                }
                Ok(())=route.changed()=>{
                    let current = route_name(*route.borrow_and_update());
                    self.state.send_modify(|s| s.route = current);
                }
                result=&mut transport=>return match result {
                    Ok(()) => Error::Quiesced,
                    Err(error) => error.into(),
                },
            }
        }
    }
}

/// Another process can sign out or replace the login at any time.
async fn replaced(lease: &LoginLease<'_>) -> Error {
    loop {
        sleep(LOGIN_POLL).await;
        if let Err(error) = lease.check() {
            return error.into();
        }
    }
}

async fn negotiate(signal: &mut Signal, viewer: &mut Viewer) -> Result<Route, Error> {
    let uu_rtc::Description {
        sdp,
        mid,
        index,
        candidates,
    } = viewer.offer().await?;
    signal
        .send_description(uu_signaling::Description {
            sdp,
            mid,
            index,
            candidates,
        })
        .await?;
    let answer = timeout(ANSWER_TIMEOUT, signal.recv_description())
        .await
        .map_err(|_| Error::DeviceSilent)??;
    let sink = viewer.candidate_sink();
    let incoming = signal.take_candidates();
    let feed = async {
        if let Some(mut incoming) = incoming {
            while let Some(line) = incoming.recv().await {
                // A malformed trickle event and a rejected SDP answer need
                // different diagnoses. Never include the candidate itself.
                sink.add(&line).map_err(|error| match error {
                    uu_rtc::Error::Description => Error::InvalidTrickle,
                    other => Error::Rtc(other),
                })?;
            }
        }
        // Only monitor() can tell a revocation from a lost connection.
        std::future::pending::<Result<Route, Error>>().await
    };
    tokio::select! {
        biased;
        result=signal.monitor()=>Err(result.err().unwrap_or(uu_signaling::Error::Released).into()),
        route=viewer.connect(&answer)=>Ok(route?),
        result=feed=>result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connections_wait_only_while_a_session_is_expected_soon() {
        let mut outage = Outage::new(false);
        let soon = |outage: &Outage, code| outage.hold(code) > Instant::now();
        assert!(soon(&outage, Code::ServiceUnreachable));
        assert!(!soon(&outage, Code::LoginRequired));
        // Offline twice may be the end of this client's previous session.
        outage.failures = 2;
        assert!(soon(&outage, Code::DeviceOffline));
        outage.failures = 3;
        assert!(!soon(&outage, Code::DeviceOffline));
        // The host is about to open its room again.
        outage.lost = true;
        assert!(soon(&outage, Code::DeviceOffline));
        assert!(!soon(&outage, Code::DeviceMissing));
        outage.since -= GRACE;
        assert!(!soon(&outage, Code::DeviceOffline));
        assert!(!soon(&outage, Code::NegotiationFailed));
        let delays: Vec<_> = (1..9)
            .map(|failures| {
                outage.failures = failures;
                outage.delay().as_secs()
            })
            .collect();
        assert_eq!(delays, [1, 2, 4, 8, 16, 30, 30, 30]);
    }

    #[test]
    fn a_host_still_busy_with_a_failed_negotiation_is_not_a_new_reason() {
        let mut outage = Outage::new(false);
        assert!(!outage.failed(Code::DeviceUnavailable));
        assert!(!outage.failed(Code::NegotiationFailed));
        assert!(outage.failed(Code::DeviceUnavailable));
        assert!(outage.failed(Code::ServiceRejected));
        assert!(!outage.failed(Code::ServiceUnreachable));
        // The host opens its room again. A device that stays offline is news.
        assert!(outage.failed(Code::DeviceOffline));
        assert!(!outage.failed(Code::DeviceOffline));
        assert_eq!(outage.failures, 7);
        outage.negotiated = Some(Instant::now() - AFTERMATH);
        assert!(!outage.failed(Code::DeviceUnavailable));
    }
}
