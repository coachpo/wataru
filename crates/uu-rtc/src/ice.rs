// SPDX-License-Identifier: GPL-3.0-or-later

//! Per-room ICE policy. No global proxy or public fallback servers.
use super::{Error, Network, Route, session};
use rustls::{ClientConfig, RootCertStore};
use serde_json::Value;
use std::{
    io::BufReader,
    net::IpAddr,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::{Notify, watch};
use webrtc_ice::{
    agent::{Agent, agent_config::AgentConfig},
    candidate::{CandidatePair, CandidateType},
    mdns::MulticastDnsMode,
    network_type::NetworkType,
    state::ConnectionState,
    url::{SchemeType, Url},
};

pub(crate) struct Ice {
    pub agent: Agent,
    pub relay_only: bool,
    pub network: Network,
    pub failed: Arc<Notify>,
    pub route: watch::Receiver<Route>,
    trickle: AtomicBool,
}

/// Bound to one signaling generation. Clones do not keep the ICE agent alive.
#[derive(Clone)]
pub struct CandidateSink(Weak<Ice>);

impl CandidateSink {
    /// Submit one remote candidate in a Tokio runtime, without the SDP
    /// `a=candidate:` prefix. Returns `Error::Closed` after the peer retires.
    pub fn add(&self, line: &str) -> Result<(), Error> {
        let ice = self.0.upgrade().ok_or(Error::Closed)?;
        if !ice.trickle_enabled() {
            return Err(Error::Closed);
        }
        if let Some(c) = session::parse_candidate(line, ice.network)? {
            ice.submit(&c)?;
        }
        Ok(())
    }
}

fn configuration(header: &Value, scope: Network) -> Result<(Vec<Url>, bool), Error> {
    // Both envelope layouts exist. Never let a top-level value shadow a
    // different policy or a different set of per-peer credentials.
    let field = |name: &str| {
        let nested = header.get("data").and_then(|data| data.get(name));
        match (header.get(name), nested) {
            (Some(a), Some(b)) if a != b => Err(Error::Policy),
            (outer, inner) => Ok(outer.or(inner)),
        }
    };
    let relay_only = match field("force_relay")? {
        Some(Value::Bool(b)) => *b,
        None => false,
        _ => return Err(Error::Policy),
    };
    let servers = field("iceServers")?
        .and_then(Value::as_array)
        .ok_or(Error::Policy)?;
    let mut urls = Vec::new();
    for server in servers {
        let list = server
            .get("urls")
            .or_else(|| server.get("url"))
            .ok_or(Error::Policy)?;
        let raw = match list {
            Value::String(_) => std::slice::from_ref(list),
            Value::Array(values) if !values.is_empty() => values.as_slice(),
            _ => return Err(Error::Policy),
        };
        for item in raw {
            let mut url =
                Url::parse_url(item.as_str().ok_or(Error::Policy)?).map_err(|_| Error::Policy)?;
            if scope == Network::Loopback
                && !url.host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
            {
                return Err(Error::Policy);
            }
            if matches!(url.scheme, SchemeType::Turn | SchemeType::Turns) {
                let read = |key: &str| {
                    server
                        .get(key)
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .ok_or(Error::Policy)
                };
                url.username = read("username")?;
                url.password = read("credential")?;
            } else if relay_only {
                continue;
            }
            urls.push(url);
        }
    }
    if relay_only && urls.is_empty() {
        return Err(Error::Policy);
    }
    Ok((urls, relay_only))
}

fn tls_config(roots_pem: Option<&[u8]>) -> Result<Arc<ClientConfig>, Error> {
    let mut roots = RootCertStore::empty();
    if let Some(pem) = roots_pem {
        for cert in rustls_pemfile::certs(&mut BufReader::new(pem)) {
            roots
                .add(cert.map_err(|_| Error::Policy)?)
                .map_err(|_| Error::Policy)?;
        }
        if roots.is_empty() {
            return Err(Error::Policy);
        }
    } else {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        for path in [
            "/etc/ssl/certs/ca-certificates.crt",
            "/etc/pki/tls/certs/ca-bundle.crt",
            "/etc/ssl/cert.pem",
        ] {
            if let Ok(bytes) = std::fs::read(path) {
                for cert in rustls_pemfile::certs(&mut BufReader::new(&bytes[..])).flatten() {
                    let _ = roots.add(cert);
                }
            }
        }
    }
    let config = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|_| Error::Policy)?
    .with_root_certificates(roots)
    .with_no_client_auth();
    Ok(Arc::new(config))
}

fn classify(a: CandidateType, b: CandidateType) -> Route {
    if [a, b].contains(&CandidateType::Relay) {
        Route::Relay
    } else {
        Route::Direct
    }
}

impl Ice {
    pub async fn new(
        controlling: bool,
        network: Network,
        config: &Value,
        roots_pem: Option<&[u8]>,
        net: Option<Arc<webrtc_util::vnet::net::Net>>,
    ) -> Result<Self, Error> {
        let (urls, relay_only) = configuration(config, network)?;
        let tls = tls_config(roots_pem)?;
        let mut settings = AgentConfig {
            urls,
            net,
            multicast_dns_mode: MulticastDnsMode::Disabled,
            is_controlling: controlling,
            network_types: vec![NetworkType::Udp4, NetworkType::Udp6],
            ..Default::default()
        };
        if network == Network::Loopback {
            settings.include_loopback = true;
            settings.ip_filter = Arc::new(Some(Box::new(|ip| ip.is_loopback())));
            settings.network_types = vec![NetworkType::Udp4];
        }
        if relay_only {
            settings.candidate_types = vec![CandidateType::Relay];
        }
        let agent = Agent::new(settings).await.map_err(|_| Error::Ice)?;
        agent.set_turn_tls_config(Some(tls));
        let failed = Arc::new(Notify::new());
        let failure = failed.clone();
        agent.on_connection_state_change(Box::new(move |state| {
            if matches!(state, ConnectionState::Failed | ConnectionState::Closed) {
                failure.notify_one();
            }
            Box::pin(async {})
        }));
        let (route_tx, route) = watch::channel(Route::Unknown);
        agent.on_selected_candidate_pair_change(Box::new(move |a, b| {
            route_tx.send_replace(classify(a.candidate_type(), b.candidate_type()));
            Box::pin(async {})
        }));
        Ok(Self {
            agent,
            relay_only,
            network,
            failed,
            route,
            trickle: AtomicBool::new(false),
        })
    }

    pub fn candidate_sink(self: &Arc<Self>) -> CandidateSink {
        self.trickle.store(true, Ordering::Relaxed);
        CandidateSink(Arc::downgrade(self))
    }

    pub fn trickle_enabled(&self) -> bool {
        self.trickle.load(Ordering::Relaxed)
    }

    pub fn retire(&self) {
        self.trickle.store(false, Ordering::Relaxed);
    }

    pub fn submit(&self, candidate: &session::IceCandidate) -> Result<(), Error> {
        // AgentInternal deduplicates both sources by Candidate::equal before
        // forming pairs, including equivalent candidates with different IDs.
        self.agent
            .add_remote_candidate(candidate)
            .map_err(|_| Error::Ice)
    }

    /// Start trickle immediately. Closing the queue indicates that the
    /// gathering round finished, not that the connection was selected.
    pub fn gather(&self) -> Result<tokio::sync::mpsc::Receiver<String>, Error> {
        let (sender, rx) = tokio::sync::mpsc::channel(64);
        let mut sender = Some(sender);
        self.agent.on_candidate(Box::new(move |candidate| {
            if candidate.is_none() {
                sender.take();
            }
            let tx = sender.clone();
            Box::pin(async move {
                if let (Some(tx), Some(c)) = (tx, candidate) {
                    let _ = tx.send(c.marshal()).await;
                }
            })
        }));
        self.agent.gather_candidates().map_err(|_| Error::Ice)?;
        Ok(rx)
    }

    pub fn selected(&self, pair: &CandidatePair) -> Result<Route, Error> {
        let local = pair.local.candidate_type();
        if self.relay_only && local != CandidateType::Relay {
            return Err(Error::Policy);
        }
        Ok(classify(local, pair.remote.candidate_type()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nested_and_top_level_ice_fields_must_agree() {
        for config in [
            json!({"force_relay":false,"data":{"iceServers":[],"force_relay":true}}),
            json!({"force_relay":true,"data":{"iceServers":[{
                "urls":"turn:127.0.0.1:3478","username":"u","credential":"p"
            }],"force_relay":false}}),
            json!({"force_relay":false,"iceServers":[],"data":{"force_relay":"true"}}),
            json!({"iceServers":[],"data":{"iceServers":[{"urls":"stun:127.0.0.1:3478"}]}}),
        ] {
            assert!(matches!(
                configuration(&config, Network::Loopback),
                Err(Error::Policy)
            ));
        }
        let servers = json!([{"urls":"turn:127.0.0.1:3478","username":"u","credential":"p"}]);
        for config in [
            json!({"iceServers":servers,"data":{"force_relay":true}}),
            json!({"force_relay":true,"data":{"iceServers":servers}}),
            json!({"iceServers":servers,"force_relay":true,
                   "data":{"iceServers":servers,"force_relay":true}}),
        ] {
            let (urls, relay_only) = configuration(&config, Network::Loopback).unwrap();
            assert!(relay_only);
            assert_eq!(urls.len(), 1);
        }
    }

    #[test]
    fn relay_is_mandatory_when_requested_and_offline_scope_never_uses_public_servers() {
        for config in [
            json!({"iceServers":[], "force_relay":true}),
            json!({"iceServers":[{"urls":"stun:127.0.0.1:3478"}], "force_relay":true}),
            json!({"iceServers":[{"urls":"turn:127.0.0.1:3478"}]}),
            json!({"iceServers":[{"urls":"stun:stun.example:3478"}]}),
            json!({"iceServers":[], "force_relay":"true"}),
        ] {
            assert!(configuration(&config, Network::Loopback).is_err());
        }
        let (urls, relay) = configuration(&json!({"iceServers":[]}), Network::Loopback).unwrap();
        assert!(urls.is_empty() && !relay);
    }
}
