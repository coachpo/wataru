// SPDX-License-Identifier: GPL-3.0-or-later

use crate::account::Account;
use crate::{Config, Error, Role, status::State};
use std::{sync::Arc, time::Duration};
use tokio::{
    net::TcpListener,
    sync::{mpsc, watch},
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;
use uu_mapping::{Pipe, Stats};
use uu_rtc::{Peer, Side};
use uu_signaling::Signal;

const SETUP_TIMEOUT: Duration = Duration::from_secs(45);
const PIPE_SLOTS: usize = 64;

impl Error {
    fn terminal(&self) -> bool {
        // A bind/configuration error cannot be fixed by allocating more rooms.
        // A stalled or interrupted mapping is scoped to the current session.
        matches!(
            self,
            Self::Config(_)
                | Self::Io(_)
                | Self::Identity(
                    uu_identity::Error::Denied
                        | uu_identity::Error::InvalidRequest
                        | uu_identity::Error::InvalidResponse
                        | uu_identity::Error::InvalidConfig
                        | uu_identity::Error::Storage
                        | uu_identity::Error::MissingKey
                )
                | Self::Signal(
                    uu_signaling::Error::Denied
                        | uu_signaling::Error::Tls
                        | uu_signaling::Error::InvalidTicket
                )
                | Self::Rtc(uu_rtc::Error::Policy)
        )
    }
}

pub struct Daemon {
    role: Role,
    cfg: Config,
    provider: Account,
    turn_ca: Option<Vec<u8>>,
    state: watch::Sender<State>,
    stats: Arc<Stats>,
    stop: CancellationToken,
}

impl Daemon {
    pub fn new(
        role: Role,
        cfg: Config,
        provider: Account,
        state: watch::Sender<State>,
        stats: Arc<Stats>,
        stop: CancellationToken,
    ) -> Result<Self, Error> {
        let turn_ca = cfg
            .session
            .turn_ca
            .as_ref()
            .map(std::fs::read)
            .transpose()?;
        Ok(Self {
            role,
            provider,
            cfg,
            state,
            stats,
            stop,
            turn_ca,
        })
    }

    pub async fn serve(&self) -> Result<(), Error> {
        let mut backoff = 1;
        let mut needs_login = false;
        while !self.stop.is_cancelled() {
            if needs_login {
                // An invalid ticket must not trigger an unattended login attempt.
                let current = tokio::select! {
                    _=self.stop.cancelled()=>break,
                    current=self.provider.status()=>current,
                };
                match current {
                    Ok(s) if s.state == uu_identity::State::Authorized => {}
                    Err(error) if error.terminal() => return Err(error),
                    _ => tokio::select! {
                        _=self.stop.cancelled()=>break,
                        _=sleep(Duration::from_secs(2))=>continue,
                    },
                }
            }
            self.state.send_modify(|s| {
                s.generation += 1;
                s.session = "authorizing";
                s.signaling = "offline";
                s.identity = "unknown";
            });
            let started = tokio::time::Instant::now();
            let result = self.generation().await;
            if self.stop.is_cancelled() {
                break;
            }
            let error = result
                .err()
                .unwrap_or(Error::Signal(uu_signaling::Error::Released));
            needs_login = match &error {
                Error::Identity(e) => e.requires_login(),
                Error::Signal(e) => e.requires_login(),
                _ => false,
            };
            self.state.send_modify(|s| {
                s.error = Some(error.to_string());
                s.session = if needs_login {
                    "waiting_login"
                } else {
                    "reconnecting"
                };
                if needs_login {
                    s.identity = "login_required";
                }
                s.listeners.clear();
                s.route = "unknown";
                s.signaling = "offline";
            });
            if error.terminal() {
                return Err(error);
            }
            if started.elapsed() >= Duration::from_secs(30) || needs_login {
                backoff = 1;
            }
            eprintln!("session ended: {error}; checking again in {backoff}s");
            tokio::select! {
                _=self.stop.cancelled()=>break,
                _=sleep(Duration::from_secs(backoff))=>{}
            }
            backoff = (backoff * 2).min(30);
        }
        Ok(())
    }

    async fn generation(&self) -> Result<(), Error> {
        let (ticket, lease) = tokio::select! {
            _=self.stop.cancelled()=>return Ok(()),
            ticket=self.provider.room(self.role,self.cfg.session.device.as_deref())=>ticket?,
        };
        self.state.send_modify(|s| {
            s.identity = "authorized";
            s.session = "waiting_peer";
            s.signaling = "pairing";
        });
        // Existing installations may never need to scan again. Retry missing
        // cards alongside pairing, without delaying it or outliving this room.
        let session = self.paired(ticket, lease.as_ref());
        tokio::pin!(session);
        let result = tokio::select! {
            result=&mut session=>result,
            _=self.provider.sync_host_card(self.role)=>session.await,
        };
        if let (Err(Error::Signal(uu_signaling::Error::LoginRequired)), Some(lease)) =
            (&result, lease.as_ref())
        {
            lease.expire()?;
        }
        result
    }

    async fn paired(
        &self,
        ticket: crate::account::Grant,
        lease: Option<&uu_identity::LoginLease<'_>>,
    ) -> Result<(), Error> {
        // A separate login/devices command can revoke the current account
        // while we wait for a peer or relay a long-lived stream.
        let watch_login = async {
            if let Some(lease) = lease {
                loop {
                    sleep(Duration::from_secs(1)).await;
                    lease.check()?;
                }
            }
            std::future::pending::<Result<(), Error>>().await
        };
        tokio::pin!(watch_login);
        let published = || {
            self.state.send_modify(|s| {
                s.signaling = "online";
                s.error = None;
            })
        };
        let mut signal = tokio::select! {
            _=self.stop.cancelled()=>return Ok(()),
            result=&mut watch_login=>return result,
            s=ticket.pair(self.cfg.session.signaling_ca.as_deref(),self.cfg.session.loopback_only,published)=>s?,
        };
        self.state.send_modify(|s| {
            s.signaling = "online";
            s.session = "negotiating";
        });
        let side = match self.role {
            Role::Client => Side::Client,
            Role::Host => Side::Host,
        };
        // A room is not a peer. Do not initialize ICE until a mapping request
        // has been acknowledged for this pair.
        let mut peer = match Peer::new(
            side,
            self.cfg.network(),
            signal.ice(),
            self.turn_ca.as_deref(),
        )
        .await
        {
            Ok(peer) => peer,
            Err(error) => {
                Self::close_signal(&mut signal).await?;
                return Err(error.into());
            }
        };
        let session = async {
            timeout(SETUP_TIMEOUT, self.negotiate(&mut signal, &mut peer))
                .await
                .map_err(|_| Error::Timeout)??;
            if let Some(lease) = lease {
                lease.check()?;
            }
            self.relay(&mut signal, &peer).await
        };
        let result = tokio::select! {
            biased;
            _=self.stop.cancelled()=>Ok(()),
            result=&mut watch_login=>result,
            result=session=>result,
        };
        self.state.send_modify(|s| {
            s.session = "closing";
            s.listeners.clear();
        });
        let (signaling, closed) = tokio::join!(Self::close_signal(&mut signal), peer.close());
        signaling?;
        result?;
        closed?;
        Ok(())
    }

    async fn close_signal(signal: &mut Signal) -> Result<(), Error> {
        signal.close().await;
        // A setup failure or deadline can win the race with a room rejection.
        // Once closed, monitor returns the already settled outcome immediately.
        if let Err(uu_signaling::Error::LoginRequired) = signal.monitor().await {
            return Err(uu_signaling::Error::LoginRequired.into());
        }
        Ok(())
    }

    async fn negotiate(&self, signal: &mut Signal, peer: &mut Peer) -> Result<(), Error> {
        let local = tokio::select! {
            biased;
            result=signal.monitor()=>{result?;return Err(uu_signaling::Error::Released.into())}
            local=peer.gather()=>local?,
        };
        let description = uu_signaling::Description {
            sdp: local.sdp,
            certificate: local.certificate,
        };
        let remote = match self.role {
            Role::Client => {
                signal.send_description(description).await?;
                signal.recv_description().await?
            }
            Role::Host => {
                let remote = signal.recv_description().await?;
                signal.send_description(description).await?;
                remote
            }
        };
        let remote = uu_rtc::Description {
            sdp: remote.sdp,
            certificate: remote.certificate,
        };
        let candidates = signal
            .take_candidates()
            .map(|incoming| (peer.candidate_sink(), incoming));
        let feed = async move {
            if let Some((sink, mut incoming)) = candidates {
                while let Some(line) = incoming.recv().await {
                    sink.add(&line)?;
                }
            }
            // Only monitor() can distinguish revocation from network loss.
            std::future::pending::<Result<(), Error>>().await
        };
        tokio::select! {
            biased;
            result=signal.monitor()=>{result?;Err(uu_signaling::Error::Released.into())}
            route=peer.connect(remote)=>{
                let route=route?;
                self.state.send_modify(|s|s.route(route));
                Ok(())
            }
            result=feed=>result,
        }
    }

    async fn relay(&self, signal: &mut Signal, peer: &Peer) -> Result<(), Error> {
        let mut listeners = Vec::new();
        let mut addresses = Vec::new();
        for m in &self.cfg.mapping {
            let socket = TcpListener::bind(m.listen).await?;
            addresses.push(socket.local_addr()?);
            listeners.push((Arc::new(socket), m.service.clone()));
        }
        let services = self
            .cfg
            .services
            .iter()
            .map(|(name, s)| (name.clone(), s.target))
            .collect();
        let mut route = peer.route();
        let (to_peer, rx) = mpsc::channel(PIPE_SLOTS);
        let (tx, from_peer) = mpsc::channel(PIPE_SLOTS);
        let quiesce = CancellationToken::new();
        let pipe = Pipe {
            incoming: from_peer,
            outgoing: to_peer,
            quiesce: quiesce.clone(),
        };
        let stop = self.stop.child_token();
        let limits = self.cfg.limits();
        let relay = async {
            let stats = self.stats.clone();
            match self.role {
                Role::Client => {
                    uu_mapping::client(listeners, pipe, limits, stats, stop.clone()).await
                }
                Role::Host => uu_mapping::host(services, pipe, limits, stats, stop.clone()).await,
            }
        };
        let transport = peer.drive(tx, rx, stop.clone());
        tokio::pin!(relay, transport);
        self.state.send_modify(|s| {
            s.session = "connected";
            s.listeners = addresses;
            s.error = None;
        });
        eprintln!("session connected: {}", self.state.borrow().route);
        let drain = sleep(limits.stall_timeout);
        tokio::pin!(drain);
        loop {
            tokio::select! {
                biased;
                _=self.stop.cancelled()=>{
                    stop.cancel();
                    let _=relay.await;
                    return Ok(());
                }
                event=signal.monitor(),if !quiesce.is_cancelled()=>{
                    match event {
                        Err(e) if e.disconnected()=>{
                            // An idle TCP or tunnel heartbeat must not prevent
                            // re-pairing indefinitely after the room goes away.
                            self.state.send_modify(|s|{
                                s.signaling="offline";
                                s.session="draining";
                                s.listeners.clear();
                            });
                            drain.as_mut().reset(tokio::time::Instant::now() + limits.stall_timeout);
                            quiesce.cancel();
                        }
                        released=>{
                            stop.cancel();
                            let _=relay.await;
                            return Err(released.err().unwrap_or(uu_signaling::Error::Released).into());
                        }
                    }
                }
                _=&mut drain, if quiesce.is_cancelled()=>{
                    stop.cancel();
                    let _=relay.await;
                    return Err(Error::DrainTimeout);
                }
                changed=route.changed()=>{
                    changed.map_err(|_|uu_rtc::Error::Ice)?;
                    self.state.send_modify(|s|s.route(*route.borrow_and_update()));
                }
                result=&mut relay=>{
                    result.map_err(Error::Mapping)?;
                    // A normal quiesce hands off the tail of the queue, not its delivery.
                    tokio::select! {
                        _=&mut drain, if quiesce.is_cancelled()=>return Err(Error::DrainTimeout),
                        result=transport=>result?,
                    }
                    return Ok(());
                }
                result=&mut transport=>{
                    stop.cancel();
                    let _=relay.await;
                    result?;
                    return Ok(());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;

    #[test]
    fn transient_mapping_errors_restart_the_generation_but_a_bind_conflict_does_not() {
        for kind in [
            ErrorKind::TimedOut,
            ErrorKind::BrokenPipe,
            ErrorKind::InvalidData,
        ] {
            assert!(!Error::Mapping(kind.into()).terminal());
        }
        assert!(Error::Io(ErrorKind::AddrInUse.into()).terminal());
        // Transient account API refusals (for example a target host that is
        // still offline) must let the daemon retry with backoff.
        assert!(!Error::Identity(uu_identity::Error::Api(2002)).terminal());
    }
}
