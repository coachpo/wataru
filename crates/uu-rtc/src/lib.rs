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
use sha2::{Digest, Sha256};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, watch},
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use uu_wire::{Frame, Reply, Request};
use webrtc_sctp::association::{Association, Config as SctpConfig};
use webrtc_util::Conn;

pub use ice::CandidateSink;
pub use session::Answer;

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

/// One generation, owned by exactly one runtime task. Always await close, including
/// when a deadline cancels gathering, exchange or the association handshake.
pub struct Peer {
    offer: Option<session::Offer>,
    ice: Arc<ice::Ice>,
    certificate: Certificate,
    dtls: Option<Arc<DTLSConn>>,
    association: Option<Arc<Association>>,
    channels: Option<channel::Channels>,
}

impl Peer {
    pub async fn new(
        network: Network,
        config: &serde_json::Value,
        turn_ca: Option<&[u8]>,
    ) -> Result<Self, Error> {
        let certificate = Certificate::generate_self_signed_with_alg(
            vec!["peer.uu-transport.invalid".to_owned()],
            &rcgen::PKCS_ECDSA_P256_SHA256,
        )
        .map_err(|_| Error::Dtls)?;
        let ice = ice::Ice::new(false, network, config, turn_ca, None).await?;
        Ok(Self {
            offer: None,
            ice: Arc::new(ice),
            certificate,
            dtls: None,
            association: None,
            channels: None,
        })
    }

    /// Generate a matching data-only answer; peer authentication remains
    /// bound to the fingerprint in this particular offer.
    pub async fn answer(&mut self, sdp: &str) -> Result<Answer, Error> {
        let offer = session::Offer::parse(sdp, self.ice.network)?;
        let candidates = self.ice.gather()?;
        let (ufrag, pwd) = self.ice.agent.get_local_user_credentials().await;
        let answer = offer.answer(&self.certificate.certificate[0], &ufrag, &pwd, candidates);
        self.offer = Some(offer);
        Ok(answer)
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

    pub async fn connect(&mut self) -> Result<Route, Error> {
        let remote = self.offer.take().ok_or(Error::Description)?;
        if remote.candidates.is_empty() && !self.ice.trickle_enabled() {
            return Err(Error::NoRoute);
        }
        let agent = &self.ice.agent;
        for candidate in remote.candidates {
            self.ice.submit(&candidate)?;
        }
        let (_cancel, rx) = mpsc::channel(1);
        let conn: Arc<dyn Conn + Send + Sync> = agent
            .accept(rx, remote.ufrag, remote.password)
            .await
            .map_err(|_| Error::Ice)?;
        let pair = agent.get_selected_candidate_pair().ok_or(Error::NoRoute)?;
        let route = self.ice.selected(&pair)?;
        // WebRTC peers use self-signed certificates. Verify possession in
        // DTLS, then bind the presented leaf to this room's authenticated SDP.
        use SrtpProtectionProfile::*;
        let expected = remote.fingerprint;
        let dtls_config = DtlsConfig {
            certificates: vec![self.certificate.clone()],
            extended_master_secret: ExtendedMasterSecretType::Require,
            client_auth: ClientAuthType::RequireAnyClientCert,
            verify_peer_certificate: Some(Arc::new(move |chain, _| {
                let leaf = chain.first().ok_or(dtls::Error::ErrInvalidCertificate)?;
                if Sha256::digest(leaf)[..] != expected {
                    return Err(dtls::Error::ErrInvalidCertificate);
                }
                Ok(())
            })),
            // libwebrtc can send use_srtp even for an application-only
            // transport. Negotiate the DTLS extension; never create RTP tracks.
            srtp_protection_profiles: vec![
                Srtp_Aead_Aes_128_Gcm,
                Srtp_Aead_Aes_256_Gcm,
                Srtp_Aes128_Cm_Hmac_Sha1_80,
            ],
            ..Default::default()
        };
        let dtls = Arc::new(
            DTLSConn::new(conn, dtls_config, false, None)
                .await
                .map_err(|_| Error::Dtls)?,
        );
        self.dtls = Some(dtls.clone());
        let config = SctpConfig {
            net_conn: dtls,
            max_message_size: remote.send_limit as u32,
            max_receive_buffer_size: 4 * 1024 * 1024,
            mtu: 0,
            local_port: 5000,
            remote_port: remote.port,
            name: "uu-transport".into(),
        };
        // Both WebRTC endpoints initiate SCTP independently of DTLS roles.
        let association = Arc::new(Association::client(config).await.map_err(|_| Error::Sctp)?);
        self.association = Some(association.clone());
        self.channels = Some(channel::Channels::open(association, remote.send_limit).await?);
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
