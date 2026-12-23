// SPDX-License-Identifier: GPL-3.0-or-later

//! Per-room ICE policy. No global proxy or public fallback servers.
use super::{Error, Network, Route, Side};
use rustls::{ClientConfig, RootCertStore};
use serde_json::Value;
use std::{io::BufReader, net::IpAddr, sync::Arc};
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
    gathered: Arc<Notify>,
}

fn configuration(header: &Value, scope: Network) -> Result<(Vec<Url>, bool), Error> {
    let data = header.get("data").unwrap_or(header);
    let field = |name: &str| header.get(name).or_else(|| data.get(name));
    let relay_only = match field("force_relay") {
        Some(Value::Bool(b)) => *b,
        None => false,
        _ => return Err(Error::Policy),
    };
    let servers = field("iceServers")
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
        side: Side,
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
            is_controlling: side == Side::Client,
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
        let gathered = Arc::new(Notify::new());
        let done = gathered.clone();
        agent.on_candidate(Box::new(move |candidate| {
            if candidate.is_none() {
                done.notify_one();
            }
            Box::pin(async {})
        }));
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
            gathered,
        })
    }

    pub async fn gather(&self) -> Result<(), Error> {
        self.agent.gather_candidates().map_err(|_| Error::Ice)?;
        self.gathered.notified().await;
        Ok(())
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
