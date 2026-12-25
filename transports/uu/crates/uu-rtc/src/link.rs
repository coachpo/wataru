// SPDX-License-Identifier: GPL-3.0-or-later

//! ICE, DTLS and SCTP below the data channels. Both roles authenticate the
//! peer by the fingerprint in its description and close in the same order.
use crate::{
    Error, Network, Progress, Route, Stage,
    ice::Ice,
    sctp::{LegacyUpload, Tuned},
    session::Remote,
};
use async_trait::async_trait;
use dtls::{
    config::{ClientAuthType, Config as DtlsConfig, ExtendedMasterSecretType},
    conn::DTLSConn,
    crypto::Certificate,
    extension::extension_use_srtp::SrtpProtectionProfile,
};
use sha2::{Digest, Sha256};
use std::{any::Any, net::SocketAddr, sync::Arc, time::Duration};
use tokio::{sync::mpsc, time::timeout};
use webrtc_sctp::association::{Association, Config as SctpConfig};
use webrtc_util::{Conn, Result as Io};

pub(crate) type Transport = Arc<dyn Conn + Send + Sync>;

const CLOSE_TIMEOUT: Duration = Duration::from_secs(3);

/// A viewer's machine may roam, sleep or briefly have no route. SCTP ends the
/// association on the first send error, so report those as sent and let it
/// retransmit. ICE decides when the peer is gone.
struct Lossy(Transport);

#[async_trait]
impl Conn for Lossy {
    async fn connect(&self, addr: SocketAddr) -> Io<()> {
        self.0.connect(addr).await
    }
    async fn recv(&self, buf: &mut [u8]) -> Io<usize> {
        self.0.recv(buf).await
    }
    async fn recv_from(&self, buf: &mut [u8]) -> Io<(usize, SocketAddr)> {
        self.0.recv_from(buf).await
    }
    async fn send(&self, buf: &[u8]) -> Io<usize> {
        Ok(self.0.send(buf).await.unwrap_or(buf.len()))
    }
    async fn send_to(&self, buf: &[u8], target: SocketAddr) -> Io<usize> {
        self.0.send_to(buf, target).await
    }
    fn local_addr(&self) -> Io<SocketAddr> {
        self.0.local_addr()
    }
    fn remote_addr(&self) -> Option<SocketAddr> {
        self.0.remote_addr()
    }
    async fn close(&self) -> Io<()> {
        self.0.close().await
    }
    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }
}

pub(crate) struct Link {
    pub ice: Arc<Ice>,
    pub progress: Progress,
    pub legacy: Option<LegacyUpload>,
    certificate: Certificate,
    controlling: bool,
    dtls: Option<Arc<DTLSConn>>,
    association: Option<Arc<Association>>,
}

impl Link {
    /// The viewer controls ICE. DTLS roles are negotiated separately.
    pub async fn new(
        controlling: bool,
        network: Network,
        config: &serde_json::Value,
        turn_ca: Option<&[u8]>,
    ) -> Result<Self, Error> {
        let certificate = Certificate::generate_self_signed_with_alg(
            vec!["peer.uu-transport.invalid".to_owned()],
            &rcgen::PKCS_ECDSA_P256_SHA256,
        )
        .map_err(|_| Error::Dtls)?;
        let ice = Ice::new(controlling, network, config, turn_ca, None).await?;
        Ok(Self {
            ice: Arc::new(ice),
            progress: Progress::default(),
            legacy: None,
            certificate,
            controlling,
            dtls: None,
            association: None,
        })
    }

    pub fn certificate(&self) -> &[u8] {
        &self.certificate.certificate[0]
    }

    pub async fn connect(&mut self, remote: Remote) -> Result<(Route, Arc<Association>), Error> {
        if remote.candidates.is_empty() && !self.ice.trickle_enabled() {
            return Err(Error::NoRoute);
        }
        let agent = &self.ice.agent;
        for candidate in remote.candidates {
            self.ice.submit(&candidate)?;
        }
        let (_cancel, rx) = mpsc::channel(1);
        let conn: Transport = if self.controlling {
            // The agent does not end a dial that has failed.
            let conn = tokio::select! {
                conn=agent.dial(rx, remote.ufrag, remote.password)=>conn.map_err(|_| Error::Ice)?,
                _=self.ice.failed.notified()=>return Err(Error::NoRoute),
            };
            Arc::new(Lossy(conn))
        } else {
            agent
                .accept(rx, remote.ufrag, remote.password)
                .await
                .map_err(|_| Error::Ice)?
        };
        let pair = agent.get_selected_candidate_pair().ok_or(Error::NoRoute)?;
        let route = self.ice.selected(&pair)?;
        self.progress.stage(Stage::Dtls);
        // WebRTC peers use self-signed certificates. Verify possession in
        // DTLS, then bind the presented leaf to this room's authenticated SDP.
        // No certificate chain can stand in for that fingerprint.
        use SrtpProtectionProfile::*;
        let dtls_client = remote.local_dtls == crate::session::DtlsRole::Client;
        let expected = remote.fingerprint;
        let dtls_config = DtlsConfig {
            certificates: vec![self.certificate.clone()],
            extended_master_secret: ExtendedMasterSecretType::Require,
            client_auth: ClientAuthType::RequireAnyClientCert,
            insecure_skip_verify: dtls_client,
            verify_peer_certificate: Some(Arc::new(move |chain, _| {
                let leaf = chain.first().ok_or(dtls::Error::ErrInvalidCertificate)?;
                if Sha256::digest(leaf)[..] != expected {
                    return Err(dtls::Error::ErrInvalidCertificate);
                }
                Ok(())
            })),
            // libwebrtc can send use_srtp even for an application-only
            // transport. Negotiate the DTLS extension; never create RTP tracks.
            srtp_protection_profiles: if dtls_client {
                Vec::new()
            } else {
                vec![
                    Srtp_Aead_Aes_128_Gcm,
                    Srtp_Aead_Aes_256_Gcm,
                    Srtp_Aes128_Cm_Hmac_Sha1_80,
                ]
            },
            ..Default::default()
        };
        let dtls = Arc::new(
            DTLSConn::new(conn, dtls_config, dtls_client, None)
                .await
                .map_err(|_| Error::Dtls)?,
        );
        self.dtls = Some(dtls.clone());
        self.progress.stage(Stage::Sctp);
        let config = SctpConfig {
            net_conn: if self.controlling {
                let (tuned, legacy) = Tuned::with_upload_queue(dtls);
                self.legacy = Some(legacy);
                Arc::new(tuned)
            } else {
                dtls
            },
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
        Ok((route, association))
    }

    /// Drop the data channels first; their tasks hold the association.
    pub async fn close(mut self) -> Result<(), Error> {
        self.ice.retire();
        let stopped = timeout(CLOSE_TIMEOUT, async {
            if let Some(assoc) = self.association.take() {
                let _ = assoc.close().await;
            }
            if let Some(dtls) = self.dtls.take() {
                let _ = dtls.close().await;
            }
        })
        .await;
        // A relay over TCP can be stuck in a write until the system gives up
        // on that connection. The next session does not wait for it.
        let ice = self.ice.clone();
        let agent = tokio::spawn(async move { ice.agent.close().await });
        match timeout(CLOSE_TIMEOUT, agent).await {
            Ok(Ok(closed)) => closed.map_err(|_| Error::Ice)?,
            _ => return Err(Error::Stall),
        }
        stopped.map_err(|_| Error::Stall)
    }
}
