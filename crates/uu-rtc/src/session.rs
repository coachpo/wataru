//! The paired endpoints exchange only one application section. The peer's public
//! certificate travels in the authenticated signaling exchange, never in the mapping.
use super::{Error, Network, Side};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use rustls::pki_types::CertificateDer;
use sha2::{Digest, Sha256};
use std::net::IpAddr;
use std::sync::Arc;
use webrtc_ice::candidate::{Candidate, candidate_base::unmarshal_candidate};

pub struct Description {
    pub sdp: String,
    pub certificate: String,
}

pub(crate) type IceCandidate = Arc<dyn Candidate + Send + Sync>;

/// Embedded and separately signaled candidates have the same address policy.
/// Only the single bundled UDP component is used, including for TURN over TCP.
pub(crate) fn parse_candidate(line: &str, scope: Network) -> Result<IceCandidate, Error> {
    if line.contains(['\r', '\n']) || line.split_whitespace().nth(1) != Some("1") {
        return Err(Error::Description);
    }
    let c = unmarshal_candidate(line).map_err(|_| Error::Description)?;
    if !c.network_type().is_udp() || c.port() == 0 {
        return Err(Error::Description);
    }
    let ip = c
        .address()
        .parse::<IpAddr>()
        .map_err(|_| Error::Description)?;
    if scope == Network::Loopback && !ip.is_loopback() {
        return Err(Error::Policy);
    }
    Ok(Arc::new(c))
}

pub(crate) struct Remote {
    pub cert: CertificateDer<'static>,
    pub ufrag: String,
    pub password: String,
    pub candidates: Vec<IceCandidate>,
}

fn fingerprint(cert: &[u8]) -> String {
    Sha256::digest(cert)
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

impl Description {
    pub(crate) fn new(
        side: Side,
        cert: &[u8],
        ufrag: &str,
        password: &str,
        candidates: Vec<IceCandidate>,
    ) -> Result<Self, Error> {
        if candidates.is_empty() {
            return Err(Error::NoRoute);
        }
        let setup = side.setup();
        let fingerprint = fingerprint(cert);
        let id = u64::from_be_bytes(Sha256::digest(cert)[..8].try_into().unwrap()) >> 1;
        let mut sdp = format!(
            "v=0\r\no=- {id} 1 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\na=group:BUNDLE data\r\n\
            m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\nc=IN IP4 0.0.0.0\r\na=mid:data\r\n\
            a=ice-ufrag:{ufrag}\r\na=ice-pwd:{password}\r\na=fingerprint:sha-256 {fingerprint}\r\n\
            a=setup:{setup}\r\na=sctp-port:5000\r\na=max-message-size:{}\r\n",
            uu_wire::MAX_MESSAGE
        );
        for candidate in candidates {
            sdp.push_str("a=candidate:");
            sdp.push_str(&candidate.marshal());
            sdp.push_str("\r\n");
        }
        sdp.push_str("a=end-of-candidates\r\n");
        Ok(Self {
            sdp,
            certificate: STANDARD.encode(cert),
        })
    }

    pub(crate) fn remote(&self, side: Side, scope: Network) -> Result<Remote, Error> {
        let cert = CertificateDer::from(
            STANDARD
                .decode(&self.certificate)
                .map_err(|_| Error::Description)?,
        );
        let one = |prefix: &str| {
            let mut fields = self.sdp.lines().filter_map(|s| s.strip_prefix(prefix));
            let value = fields
                .next()
                .filter(|v| !v.is_empty())
                .ok_or(Error::Description)?;
            if fields.next().is_some() {
                return Err(Error::Description);
            }
            Ok(value)
        };
        if one("m=")? != "application 9 UDP/DTLS/SCTP webrtc-datachannel"
            || one("a=mid:")? != "data"
            || one("a=group:BUNDLE ")? != "data"
            || one("a=sctp-port:")? != "5000"
            || one("a=setup:")? != side.remote().setup()
            || one("a=max-message-size:")? != uu_wire::MAX_MESSAGE.to_string()
            || one("a=fingerprint:")? != format!("sha-256 {}", fingerprint(&cert))
        {
            return Err(Error::Description);
        }
        let candidates = self
            .sdp
            .lines()
            .filter_map(|l| l.strip_prefix("a=candidate:"))
            .map(|line| parse_candidate(line, scope))
            .collect::<Result<_, _>>()?;
        Ok(Remote {
            cert,
            ufrag: one("a=ice-ufrag:")?.into(),
            password: one("a=ice-pwd:")?.into(),
            candidates,
        })
    }
}
