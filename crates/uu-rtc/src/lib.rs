// SPDX-License-Identifier: GPL-3.0-or-later

//! Data-only peer sessions over ICE, DTLS and SCTP.
mod channel;
mod ice;
#[cfg(test)]
mod nat_tests;
mod session;

use dtls::{
    config::{ClientAuthType, Config as DtlsConfig, ExtendedMasterSecretType},
    conn::DTLSConn,
    crypto::Certificate,
    extension::extension_use_srtp::SrtpProtectionProfile,
};
use rustls::RootCertStore;
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, watch},
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use uu_wire::{Frame, MAX_MESSAGE};
use webrtc_sctp::association::{Association, Config as SctpConfig};
use webrtc_util::Conn;

pub use ice::CandidateSink;
pub use session::Description;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Network {
    /// Suppress non-loopback candidates and reject external ICE servers.
    Loopback,
    System,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Client,
    Host,
}
impl Side {
    fn remote(self) -> Self {
        match self {
            Self::Client => Self::Host,
            Self::Host => Self::Client,
        }
    }

    fn setup(self) -> &'static str {
        match self {
            Self::Client => "actpass",
            Self::Host => "passive",
        }
    }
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

/// One generation, owned by exactly one runtime task. Always await close, including
/// when a deadline cancels gathering, exchange or the association handshake.
pub struct Peer {
    side: Side,
    ice: Arc<ice::Ice>,
    certificate: Certificate,
    dtls: Option<Arc<DTLSConn>>,
    association: Option<Arc<Association>>,
    channels: Option<channel::Channels>,
}

impl Peer {
    pub async fn new(
        side: Side,
        network: Network,
        config: &serde_json::Value,
        turn_ca: Option<&[u8]>,
    ) -> Result<Self, Error> {
        Self::with_network(side, network, config, turn_ca, None).await
    }

    async fn with_network(
        side: Side,
        network: Network,
        config: &serde_json::Value,
        turn_ca: Option<&[u8]>,
        net: Option<Arc<webrtc_util::vnet::net::Net>>,
    ) -> Result<Self, Error> {
        let certificate = Certificate::generate_self_signed_with_alg(
            vec!["peer.uu-transport.invalid".to_owned()],
            &rcgen::PKCS_ECDSA_P256_SHA256,
        )
        .map_err(|_| Error::Dtls)?;
        let ice = ice::Ice::new(side, network, config, turn_ca, net).await?;
        Ok(Self {
            side,
            ice: Arc::new(ice),
            certificate,
            dtls: None,
            association: None,
            channels: None,
        })
    }

    pub async fn gather(&self) -> Result<Description, Error> {
        self.ice.gather().await?;
        let (ufrag, pwd) = self.ice.agent.get_local_user_credentials().await;
        let candidates = self
            .ice
            .agent
            .get_local_candidates()
            .await
            .map_err(|_| Error::Ice)?;
        Description::new(
            self.side,
            &self.certificate.certificate[0],
            &ufrag,
            &pwd,
            candidates,
        )
    }

    pub fn route(&self) -> watch::Receiver<Route> {
        self.ice.route.clone()
    }

    /// Enable remote trickle ICE for this generation before calling `connect`.
    /// With a sink, an offer or answer can arrive before any usable candidates.
    /// Feed it only events for this authorized peer, within the setup deadline.
    pub fn candidate_sink(&self) -> CandidateSink {
        self.ice.candidate_sink()
    }

    pub async fn connect(&mut self, remote: Description) -> Result<Route, Error> {
        let remote = remote.remote(self.side, self.ice.network)?;
        if remote.candidates.is_empty() && !self.ice.trickle_enabled() {
            return Err(Error::NoRoute);
        }
        let mut trust = RootCertStore::empty();
        trust.add(remote.cert.clone()).map_err(|_| Error::Dtls)?;
        let agent = &self.ice.agent;
        for candidate in remote.candidates {
            self.ice.submit(&candidate)?;
        }
        let client = self.side == Side::Client;
        let (_cancel, rx) = mpsc::channel(1);
        let conn: Arc<dyn Conn + Send + Sync> = if client {
            agent
                .dial(rx, remote.ufrag, remote.password)
                .await
                .map_err(|_| Error::Ice)?
        } else {
            agent
                .accept(rx, remote.ufrag, remote.password)
                .await
                .map_err(|_| Error::Ice)?
        };
        let pair = agent.get_selected_candidate_pair().ok_or(Error::NoRoute)?;
        let route = self.ice.selected(&pair)?;
        let dtls_config = DtlsConfig {
            certificates: vec![self.certificate.clone()],
            extended_master_secret: ExtendedMasterSecretType::Require,
            server_name: "peer.uu-transport.invalid".into(),
            client_auth: ClientAuthType::RequireAndVerifyClientCert,
            client_cas: trust.clone(),
            roots_cas: trust,
            ..Default::default()
        };
        let dtls = Arc::new(
            DTLSConn::new(conn, dtls_config, client, None)
                .await
                .map_err(|_| Error::Dtls)?,
        );
        self.dtls = Some(dtls.clone());
        // Trust only the precise ephemeral leaf carried by the authenticated
        // signaling channel, not other certificates the same anchor could sign.
        if dtls
            .connection_state()
            .await
            .peer_certificates
            .first()
            .map(Vec::as_slice)
            != Some(remote.cert.as_ref())
            || dtls.selected_srtpprotection_profile() != SrtpProtectionProfile::Unsupported
        {
            return Err(Error::Dtls);
        }
        let config = SctpConfig {
            net_conn: dtls,
            max_message_size: MAX_MESSAGE as u32,
            max_receive_buffer_size: 4 * 1024 * 1024,
            mtu: 0,
            local_port: 5000,
            remote_port: 5000,
            name: "uu-transport".into(),
        };
        let association = Arc::new(
            if client {
                Association::client(config).await
            } else {
                Association::server(config).await
            }
            .map_err(|_| Error::Sctp)?,
        );
        self.association = Some(association.clone());
        self.channels = Some(channel::Channels::open(&association, self.side).await?);
        Ok(route)
    }

    pub async fn drive(
        &self,
        tx: mpsc::Sender<Frame>,
        rx: mpsc::Receiver<Frame>,
        stop: CancellationToken,
    ) -> Result<(), Error> {
        let channels = self.channels.as_ref().ok_or(Error::Closed)?;
        tokio::select! {
            biased;
            _=stop.cancelled()=>Ok(()),
            _=self.ice.failed.notified()=>Err(Error::Ice),
            result=channels.drive(tx,rx)=>result,
        }
    }

    pub async fn close(mut self) -> Result<(), Error> {
        self.ice.retire();
        let stopped = timeout(Duration::from_secs(3), async {
            self.channels.take();
            if let Some(assoc) = self.association.take() {
                let _ = assoc.close().await;
            }
            if let Some(dtls) = self.dtls.take() {
                let _ = dtls.close().await;
            }
        })
        .await;
        self.ice.agent.close().await.map_err(|_| Error::Ice)?;
        stopped.map_err(|_| Error::Stall)
    }
}
