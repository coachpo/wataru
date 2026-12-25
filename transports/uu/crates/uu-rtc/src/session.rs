//! Only the data section carries traffic. Keep a bundled transport anchor
//! inactive when the viewer routes all trickle events through its MID.
use super::{Error, Network};
use sha2::{Digest, Sha256};
use std::net::IpAddr;
use std::sync::Arc;
use webrtc_ice::candidate::{Candidate, candidate_base::unmarshal_candidate};

pub(crate) type IceCandidate = Arc<dyn Candidate + Send + Sync>;

pub(crate) fn parse_candidate(line: &str, scope: Network) -> Result<Option<IceCandidate>, Error> {
    if line.contains(['\r', '\n']) {
        return Err(Error::Description);
    }
    let parts: Vec<_> = line.split_whitespace().collect();
    if parts.len() < 8 {
        return Err(Error::Description);
    }
    // A viewer may publish TCP, component 2 and mDNS alongside usable UDP.
    // The host never resolves private mDNS host candidates.
    if parts[1] != "1" || !parts[2].eq_ignore_ascii_case("udp") || parts[4].ends_with(".local") {
        return Ok(None);
    }
    let c = unmarshal_candidate(line).map_err(|_| Error::Description)?;
    let ip = c
        .address()
        .parse::<IpAddr>()
        .map_err(|_| Error::Description)?;
    if c.port() == 0 {
        return Err(Error::Description);
    }
    if scope == Network::Loopback && !ip.is_loopback() {
        return Err(Error::Policy);
    }
    Ok(Some(Arc::new(c)))
}

fn fingerprint(cert: &[u8]) -> String {
    Sha256::digest(cert)
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

fn parse_digest(value: &str) -> Result<[u8; 32], Error> {
    let (alg, digest) = value.split_once(' ').ok_or(Error::Description)?;
    if !alg.eq_ignore_ascii_case("sha-256") {
        return Err(Error::Description);
    }
    let mut result = [0; 32];
    let mut octets = digest.split(':');
    for byte in &mut result {
        let octet = octets
            .next()
            .filter(|s| s.len() == 2 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or(Error::Description)?;
        *byte = u8::from_str_radix(octet, 16).map_err(|_| Error::Description)?;
    }
    if octets.next().is_some() {
        return Err(Error::Description);
    }
    Ok(result)
}

struct Section {
    mid: String,
    rejected: String,
}

/// Local role, independent of which peer sent the ICE offer (RFC 8842 §5).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DtlsRole {
    Client,
    Server,
}

enum Received {
    Offer,
    Answer,
}

/// The peer's transport, as stated by its offer or answer.
pub(crate) struct Remote {
    pub local_dtls: DtlsRole,
    pub fingerprint: [u8; 32],
    pub ufrag: String,
    pub password: String,
    pub candidates: Vec<IceCandidate>,
    pub port: u16,
    pub send_limit: usize,
}

pub(crate) struct Offer {
    sections: Vec<Section>,
    index: usize,
    bundled: bool,
    anchor: Option<(usize, String)>,
    pub remote: Remote,
}

/// A local offer or answer.
pub struct Description {
    pub sdp: String,
    /// BUNDLE transport tag and m-line index used by local ICE events.
    pub mid: String,
    pub index: usize,
    pub candidates: tokio::sync::mpsc::Receiver<String>,
}

// ICE and DTLS attributes can be session-wide or specific to one m-line.
fn one<'a>(lines: &[&'a str], prefix: &str) -> Result<Option<&'a str>, Error> {
    let mut matches = lines.iter().filter_map(|line| line.strip_prefix(prefix));
    let first = matches.next();
    if first == Some("") || matches.next().is_some() {
        return Err(Error::Description);
    }
    Ok(first)
}

type Lines<'a> = Vec<&'a str>;

/// Session lines, then the lines of each media section.
fn split(sdp: &str) -> Result<(Lines<'_>, Vec<Lines<'_>>), Error> {
    let mut session = Vec::new();
    let mut media: Vec<Lines> = Vec::new();
    for line in sdp.lines() {
        if line.contains('\r') {
            return Err(Error::Description);
        }
        if line.starts_with("m=") {
            media.push(Vec::new());
        }
        media.last_mut().unwrap_or(&mut session).push(line);
    }
    Ok((session, media))
}

fn is_data(parts: &[&str]) -> bool {
    parts[2..] == ["UDP/DTLS/SCTP", "webrtc-datachannel"]
}

/// `data` or, for shared transport attributes, the session level. Further
/// candidate lines may come from the section heading the BUNDLE.
fn remote(
    data: &[&str],
    session: &[&str],
    bundled: &[&str],
    received: Received,
    scope: Network,
) -> Result<Remote, Error> {
    let inherited = |prefix: &str| {
        one(data, prefix)?
            .or(one(session, prefix)?)
            .ok_or(Error::Description)
    };
    let local_dtls = match (received, inherited("a=setup:")?) {
        (Received::Offer, "actpass" | "active") => DtlsRole::Server,
        (Received::Answer, "active") => DtlsRole::Server,
        (Received::Answer, "passive") => DtlsRole::Client,
        _ => return Err(Error::Description),
    };
    let port = one(data, "a=sctp-port:")?
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|p| *p > 0)
        .ok_or(Error::Description)?;
    let max = one(data, "a=max-message-size:")?
        .unwrap_or("65536")
        .parse::<u64>()
        .map_err(|_| Error::Description)?;
    let send_limit = if max == 0 {
        uu_wire::MAX_MESSAGE
    } else {
        max.min(uu_wire::MAX_MESSAGE as u64) as usize
    };
    let mut candidates = Vec::new();
    for line in data
        .iter()
        .chain(bundled)
        .filter_map(|s| s.strip_prefix("a=candidate:"))
    {
        if let Some(c) = parse_candidate(line, scope)? {
            candidates.push(c);
        }
    }
    Ok(Remote {
        local_dtls,
        fingerprint: parse_digest(inherited("a=fingerprint:")?)?,
        ufrag: inherited("a=ice-ufrag:")?.into(),
        password: inherited("a=ice-pwd:")?.into(),
        candidates,
        port,
        send_limit,
    })
}

fn transport(cert: &[u8], ufrag: &str, password: &str, setup: &str) -> String {
    format!(
        "a=ice-ufrag:{ufrag}\r\na=ice-pwd:{password}\r\na=ice-options:trickle\r\na=fingerprint:sha-256 {}\r\na=setup:{setup}\r\n",
        fingerprint(cert)
    )
}

fn header(cert: &[u8]) -> String {
    let id = u64::from_be_bytes(Sha256::digest(cert)[..8].try_into().unwrap()) >> 1;
    format!("v=0\r\no=- {id} 1 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\n")
}

fn data_section(mid: &str, transport: &str) -> String {
    format!(
        "m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\nc=IN IP4 0.0.0.0\r\na=mid:{mid}\r\n\
        {transport}a=sctp-port:5000\r\na=max-message-size:{}\r\n",
        uu_wire::MAX_MESSAGE
    )
}

/// The viewer's only m-line.
const MID: &str = "0";

pub(crate) fn offer(
    cert: &[u8],
    ufrag: &str,
    password: &str,
    candidates: tokio::sync::mpsc::Receiver<String>,
) -> Description {
    let transport = transport(cert, ufrag, password, "actpass");
    Description {
        sdp: format!(
            "{}a=group:BUNDLE {MID}\r\n{}",
            header(cert),
            data_section(MID, &transport)
        ),
        mid: MID.into(),
        index: 0,
        candidates,
    }
}

/// Accept the offered data section only. Our actpass offer lets the
/// answerer initiate DTLS (active) or wait for our ClientHello (passive).
pub(crate) fn answered(sdp: &str, scope: Network) -> Result<Remote, Error> {
    let (session, media) = split(sdp)?;
    let [data] = media.as_slice() else {
        return Err(Error::Description);
    };
    let parts: Vec<_> = data[0][2..].split_ascii_whitespace().collect();
    if parts.len() < 4
        || parts[0] != "application"
        || parts[1] == "0"
        || !is_data(&parts)
        || one(data, "a=mid:")? != Some(MID)
    {
        return Err(Error::Description);
    }
    remote(data, &session, &[], Received::Answer, scope)
}

impl Offer {
    pub fn parse(sdp: &str, scope: Network) -> Result<Self, Error> {
        let (session, media) = split(sdp)?;
        let mut sections = Vec::new();
        let mut application = None;
        for (i, lines) in media.iter().enumerate() {
            let parts: Vec<_> = lines[0][2..].split_ascii_whitespace().collect();
            if parts.len() < 4 {
                return Err(Error::Description);
            }
            let mid = one(lines, "a=mid:")?.ok_or(Error::Description)?;
            if mid.contains(char::is_whitespace) || sections.iter().any(|m: &Section| m.mid == mid)
            {
                return Err(Error::Description);
            }
            if parts[0] == "application"
                && (application.replace(i).is_some()
                    || (parts[1] == "0" && !lines.contains(&"a=bundle-only"))
                    || !is_data(&parts))
            {
                return Err(Error::Description);
            }
            sections.push(Section {
                mid: mid.into(),
                rejected: format!(
                    "m={} 0 {}\r\nc=IN IP4 0.0.0.0\r\na=mid:{mid}\r\na=inactive\r\n",
                    parts[0],
                    parts[2..].join(" ")
                ),
            });
        }
        let index = application.ok_or(Error::Description)?;
        let data = &media[index];
        let group = one(&session, "a=group:BUNDLE ")?;
        let bundled = group.is_some_and(|group| {
            group
                .split_ascii_whitespace()
                .any(|m| m == sections[index].mid)
        });
        let inherited = |prefix: &str| {
            one(data, prefix)?
                .or(one(&session, prefix)?)
                .ok_or(Error::Description)
        };
        // Mac offers a BUNDLE headed by audio and sends every candidate
        // against that section. Preserve the tag without negotiating media I/O.
        let mut anchor = None;
        if bundled
            && let Some(tag) = group.and_then(|g| g.split_ascii_whitespace().next())
            && let Some(i) = sections.iter().position(|m| m.mid == tag)
            && i != index
        {
            let lines = &media[i];
            let parts: Vec<_> = lines[0][2..].split_ascii_whitespace().collect();
            let attr = |prefix: &str| {
                one(lines, prefix)?
                    .or(one(&session, prefix)?)
                    .ok_or(Error::Description)
            };
            if matches!(parts[0], "audio" | "video")
                && parts[1] != "0"
                && parts[2] == "UDP/TLS/RTP/SAVPF"
                && lines.contains(&"a=rtcp-mux")
                && attr("a=ice-ufrag:")? == inherited("a=ice-ufrag:")?
                && attr("a=ice-pwd:")? == inherited("a=ice-pwd:")?
                && attr("a=fingerprint:")? == inherited("a=fingerprint:")?
            {
                let pt = parts[3];
                if let Some(rtpmap) = one(lines, &format!("a=rtpmap:{pt} "))? {
                    let head = format!(
                        "m={} 9 UDP/TLS/RTP/SAVPF {pt}\r\nc=IN IP4 0.0.0.0\r\na=mid:{tag}\r\na=inactive\r\na=rtcp-mux\r\na=rtpmap:{pt} {rtpmap}\r\n",
                        parts[0]
                    );
                    anchor = Some((i, head));
                }
            }
        }
        let heading = anchor.as_ref().map_or(&[][..], |(i, _)| &media[*i]);
        let remote = remote(data, &session, heading, Received::Offer, scope)?;
        Ok(Self {
            anchor,
            index,
            sections,
            bundled,
            remote,
        })
    }

    pub fn answer(
        &self,
        cert: &[u8],
        ufrag: &str,
        password: &str,
        candidates: tokio::sync::mpsc::Receiver<String>,
    ) -> Description {
        let mid = &self.sections[self.index].mid;
        let mut sdp = header(cert);
        let index = self.anchor.as_ref().map_or(self.index, |(i, _)| *i);
        let tag = &self.sections[index].mid;
        if self.bundled {
            let mids = if index == self.index {
                mid.clone()
            } else {
                format!("{tag} {mid}")
            };
            sdp.push_str(&format!("a=group:BUNDLE {mids}\r\n"));
        }
        let transport = transport(cert, ufrag, password, "passive");
        for (i, section) in self.sections.iter().enumerate() {
            if let Some((j, head)) = &self.anchor
                && *j == i
            {
                sdp.push_str(head);
                sdp.push_str(&transport);
                continue;
            }
            if i != self.index {
                sdp.push_str(&section.rejected);
                continue;
            }
            sdp.push_str(&data_section(mid, &transport));
        }
        Description {
            sdp,
            mid: tag.clone(),
            index,
            candidates,
        }
    }
}
