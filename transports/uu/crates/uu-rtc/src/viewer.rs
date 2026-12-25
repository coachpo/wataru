// SPDX-License-Identifier: GPL-3.0-or-later

use crate::{
    CandidateSink, Description, Error, Network, Progress, Route, Stage, channel::Channels,
    link::Link, session,
};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use uu_wire::{Command, Frame, Reply};

/// The controlling side of one generation: a single data section, without
/// media even as an inactive transport anchor. Always await close, including
/// when a deadline cancels an exchange or handshake.
pub struct Viewer {
    link: Link,
    channels: Option<Channels>,
}

impl Viewer {
    pub async fn new(
        network: Network,
        config: &serde_json::Value,
        turn_ca: Option<&[u8]>,
    ) -> Result<Self, Error> {
        Ok(Self {
            link: Link::new(true, network, config, turn_ca).await?,
            channels: None,
        })
    }

    /// Start gathering. Candidates follow the offer as they are found.
    pub async fn offer(&self) -> Result<Description, Error> {
        self.link.progress.stage(Stage::Offer);
        let ice = &self.link.ice;
        let candidates = ice.gather()?;
        let (ufrag, pwd) = ice.agent.get_local_user_credentials().await;
        Ok(session::offer(
            self.link.certificate(),
            &ufrag,
            &pwd,
            candidates,
        ))
    }

    pub fn route(&self) -> watch::Receiver<Route> {
        self.link.ice.route.clone()
    }

    pub fn progress(&self) -> Progress {
        self.link.progress.clone()
    }

    /// Effective STUN/TURN server hosts (possibly DNS names), plus the remote
    /// IP of the currently selected ICE pair. Never contains signaling data
    /// or unused candidates. A path change replaces the previous remote IP.
    pub fn outside(&self) -> watch::Receiver<Vec<String>> {
        self.link.ice.outside.clone()
    }

    /// Enable remote trickle ICE before calling `connect`.
    pub fn candidate_sink(&self) -> CandidateSink {
        self.link.ice.candidate_sink()
    }

    /// Connect to the peer whose certificate this answer names, and return
    /// once the host has spoken on the control channel.
    pub async fn connect(&mut self, answer: &str) -> Result<Route, Error> {
        self.link.progress.stage(Stage::Answer);
        let remote = session::answered(answer, self.link.ice.network)?;
        let role = remote.local_dtls;
        let send_limit = remote.send_limit;
        self.link.progress.stage(Stage::Ice);
        let (route, association) = self.link.connect(remote).await?;
        self.link.progress.stage(Stage::OpeningChannels);
        self.channels = Some(
            Channels::dial(
                association,
                send_limit,
                self.link.legacy.take(),
                role,
                self.progress(),
            )
            .await?,
        );
        self.link.progress.stage(Stage::Ready);
        Ok(route)
    }

    pub async fn drive(
        &mut self,
        tx: mpsc::Sender<Frame<Reply>>,
        rx: mpsc::Receiver<Frame<Command>>,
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

    /// Wait for the host to end the session, after it was asked to by other
    /// means. A host that is cut off instead treats that as a failure.
    pub async fn ended(&mut self) {
        if let Some(channels) = &self.channels {
            tokio::select! {
                _=self.link.ice.failed.notified()=>{}
                _=channels.ended()=>{}
            }
        }
    }

    pub async fn close(mut self) -> Result<(), Error> {
        self.channels.take();
        self.link.close().await
    }
}
