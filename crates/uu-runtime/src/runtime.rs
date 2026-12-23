// SPDX-License-Identifier: GPL-3.0-or-later

use crate::{Config, Error, Role, status::State};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    net::TcpListener,
    sync::{mpsc, watch},
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;
use uu_identity::Provider;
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
    provider: Provider,
    turn_ca: Option<Vec<u8>>,
    state: watch::Sender<State>,
    stats: Arc<Stats>,
    stop: CancellationToken,
}

impl Daemon {
    pub fn new(
        role: Role,
        cfg: Config,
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
            provider: cfg.provider(),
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
                if !current.is_ok_and(|s| s.state == uu_identity::State::Authorized) {
                    tokio::select! {
                        _=self.stop.cancelled()=>break,
                        _=sleep(Duration::from_secs(2))=>continue,
                    }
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
        let ticket = tokio::select! {
            _=self.stop.cancelled()=>return Ok(()),
            ticket=self.provider.room(self.role,self.cfg.session.device.as_deref())=>ticket?,
        };
        if self.cfg.session.loopback_only
            && !ticket
                .signaling_server
                .strip_prefix("wss://")
                .and_then(|s| s.split('/').next())
                .and_then(|s| s.parse::<SocketAddr>().ok())
                .is_some_and(|s| s.ip().is_loopback())
        {
            return Err(Error::Config(
                "loopback signaling requires a local IP and port",
            ));
        }
        self.state.send_modify(|s| {
            s.identity = "authorized";
            s.session = "waiting_peer";
            s.signaling = "pairing";
        });
        let config = ticket.ice.clone();
        let mut signal = tokio::select! {
            _=self.stop.cancelled()=>return Ok(()),
            s=Signal::connect(ticket,self.cfg.session.signaling_ca.as_deref())=>s?,
        };
        self.state.send_modify(|s| {
            s.signaling = "online";
            s.session = "negotiating";
        });
        let side = match self.role {
            Role::Client => Side::Client,
            Role::Host => Side::Host,
        };
        let mut peer =
            Peer::new(side, self.cfg.network(), &config, self.turn_ca.as_deref()).await?;
        let result = tokio::select! {
            _=self.stop.cancelled()=>Ok(()),
            result=timeout(SETUP_TIMEOUT,self.negotiate(&mut signal,&mut peer))=>match result {
                Err(_)=>Err(Error::Timeout),
                Ok(Err(e))=>Err(e),
                Ok(Ok(()))=>self.relay(&mut signal,&peer).await,
            }
        };
        self.state.send_modify(|s| {
            s.session = "closing";
            s.listeners.clear();
        });
        let (_, closed) = tokio::join!(signal.close(), peer.close());
        result?;
        closed?;
        Ok(())
    }

    async fn negotiate(&self, signal: &mut Signal, peer: &mut Peer) -> Result<(), Error> {
        let local = peer.gather().await?;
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
        tokio::select! {
            biased;
            result=signal.monitor()=>{result?;Err(uu_signaling::Error::Released.into())}
            route=peer.connect(remote)=>{
                let route=route?;
                self.state.send_modify(|s|s.route(route));
                Ok(())
            }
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
    }
}
