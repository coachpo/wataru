// SPDX-License-Identifier: GPL-3.0-or-later

//! Data-only peer sessions over ICE, DTLS and SCTP.
mod channel;
mod ice;
mod link;
#[cfg(test)]
mod nat_tests;
mod progress;
mod sctp;
mod session;
mod viewer;

use link::Link;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use uu_wire::{Frame, Reply, Request};

pub use ice::CandidateSink;
pub use progress::{ChannelReport, Progress, Stage};
pub use session::Description;
pub use viewer::Viewer;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Network {
    /// Suppress non-loopback candidates and reject external ICE servers.
    Loopback,
    System,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Route {
    Unknown,
    Direct,
    Relay,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid ICE server configuration or route policy")]
    Policy,
    #[error("invalid or incompatible data-only session description")]
    Description,
    #[error("ICE negotiation failed")]
    Ice,
    #[error("no usable ICE candidate")]
    NoRoute,
    #[error("DTLS authentication failed")]
    Dtls,
    #[error("SCTP association failed")]
    Sctp,
    #[error("data channel closed or protocol mismatch")]
    Channel,
    #[error("data channel made no progress")]
    Stall,
    #[error(transparent)]
    Wire(#[from] uu_wire::Invalid),
    #[error("mapping closed")]
    Closed,
}

/// The host's side of one generation, owned by exactly one runtime task.
/// Always await close, including when a deadline cancels gathering, exchange
/// or the association handshake.
pub struct Peer {
    remote: Option<session::Remote>,
    link: Link,
    channels: Option<channel::Channels>,
}

impl Peer {
    pub async fn new(
        network: Network,
        config: &serde_json::Value,
        turn_ca: Option<&[u8]>,
    ) -> Result<Self, Error> {
        Ok(Self {
            remote: None,
            link: Link::new(false, network, config, turn_ca).await?,
            channels: None,
        })
    }

    /// Generate a matching data-only answer; peer authentication remains
    /// bound to the fingerprint in this particular offer.
    pub async fn answer(&mut self, sdp: &str) -> Result<Description, Error> {
        let ice = &self.link.ice;
        let offer = session::Offer::parse(sdp, ice.network)?;
        let candidates = ice.gather()?;
        let (ufrag, pwd) = ice.agent.get_local_user_credentials().await;
        let answer = offer.answer(self.link.certificate(), &ufrag, &pwd, candidates);
        self.remote = Some(offer.remote);
        Ok(answer)
    }

    pub fn route(&self) -> watch::Receiver<Route> {
        self.link.ice.route.clone()
    }

    /// Enable remote trickle ICE for this generation before calling `connect`.
    /// With a sink, an offer or answer can arrive before any usable candidates.
    /// Feed it only events for this authorized peer, within the setup deadline.
    pub fn candidate_sink(&self) -> CandidateSink {
        self.link.ice.candidate_sink()
    }

    pub async fn connect(&mut self) -> Result<Route, Error> {
        let remote = self.remote.take().ok_or(Error::Description)?;
        let send_limit = remote.send_limit;
        let (route, association) = self.link.connect(remote).await?;
        self.channels = Some(channel::Channels::accept(association, send_limit).await?);
        Ok(route)
    }

    pub async fn drive(
        &mut self,
        tx: mpsc::Sender<Frame<Request>>,
        rx: mpsc::Receiver<Frame<Reply>>,
        stop: CancellationToken,
    ) -> Result<(), Error> {
        let channels = self.channels.as_mut().ok_or(Error::Closed)?;
        tokio::select! {
            biased;
            _=stop.cancelled()=>Ok(()),
            _=self.link.ice.failed.notified()=>Err(Error::Ice),
            result=channels.drive(tx,rx)=>result,
        }
    }

    pub async fn close(mut self) -> Result<(), Error> {
        self.channels.take();
        self.link.close().await
    }
}
