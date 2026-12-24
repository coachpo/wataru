// SPDX-License-Identifier: GPL-3.0-or-later

//! Account room negotiation. Only accept an explicit port-mapping tool request;
//! the room is not an implicit authorization to process an arbitrary offer.

use super::{
    Error,
    engine::{Engine, MAX_MESSAGE},
    packet::{Kind, Packet},
    soac::{Route, Side, room_departure},
};
use serde_json::{Value, json};
use std::{net::SocketAddr, path::Path, time::Duration};
use tokio::time::{Instant, sleep_until, timeout};
use tokio_tungstenite::tungstenite::Message;
use uu_identity::{Controller, Room};
use uuid::Uuid;

const INITIAL_ACK: u64 = 11;
const CONTROL_TIMEOUT: Duration = Duration::from_secs(12);
const RENEW_IDLE: Duration = Duration::from_secs(900);
const RETRY: Duration = Duration::from_secs(30);
const REFRESH: Duration = Duration::from_secs(300);

/// Renewal is scoped to the current WSS only. Reconnects obtain a fresh room
/// rather than retaining or exporting the reconnect key.
pub(super) struct Renewal {
    last_request: u64,
    confirmed: u64,
    next: Instant,
}

impl Renewal {
    fn new() -> Self {
        Self {
            last_request: INITIAL_ACK,
            confirmed: INITIAL_ACK,
            next: Instant::now() + RETRY,
        }
    }

    pub async fn wait(renew: Option<&Self>) {
        match renew {
            Some(renew) => sleep_until(renew.next).await,
            None => std::future::pending().await,
        }
    }

    pub async fn refresh(&mut self, engine: &mut Engine) -> Result<(), Error> {
        self.last_request += 1;
        self.next = Instant::now() + RETRY;
        engine
            .text(format!(
                "42{}[\"refresh_reconnect_key\"]",
                self.last_request
            ))
            .await
    }

    pub fn ack(&mut self, id: u64, packet: &Packet) -> Result<(), Error> {
        if id == INITIAL_ACK {
            return packet.check();
        }
        // Ignore an unrelated or older ack; an old reply cannot extend this room.
        if id <= self.confirmed || id > self.last_request {
            return Ok(());
        }
        if packet.data[0] == "fail" && packet.data[1]["code"] == 1120 {
            return Err(Error::LoginRequired);
        }
        if packet.data[0] == "success"
            && packet.data[1]["reconnect_key"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        {
            self.confirmed = id;
            self.next = Instant::now() + REFRESH;
        }
        Ok(())
    }
}

pub(super) struct Direct {
    pub engine: Engine,
    pub route: Route,
    pub ice: Value,
    pub renew: Option<Renewal>,
    /// Events for this session that overtook the control acknowledgement.
    pub early: Vec<Packet>,
}

/// Only try another address before entering a room. A control request that
/// may have arrived is never repeated elsewhere.
pub(super) async fn enter(
    room: &Room,
    ca: Option<&Path>,
    loopback_only: bool,
) -> Result<Engine, Error> {
    let limit = (room.ws_connect_timeout_ms != 0)
        .then(|| Duration::from_millis(room.ws_connect_timeout_ms));
    let mut last_error = Error::InvalidTicket;
    for base in &room.signaling_list {
        let base = base.trim_end_matches('/');
        if loopback_only
            && !base
                .strip_prefix("wss://")
                .and_then(|s| s.split('/').next())
                .and_then(|s| s.parse::<SocketAddr>().ok())
                .is_some_and(|s| s.ip().is_loopback())
        {
            return Err(Error::InvalidTicket);
        }
        let url = format!("{base}/socket.io/?transport=websocket&EIO=4");
        match Engine::open(&url, &room.token, ca, limit).await {
            Err(e) if e.disconnected() => last_error = e,
            result => return result,
        }
    }
    Err(last_error)
}

// The service sends credentials per control attempt, not per login or room.
// Keep the policy with the corresponding ICE servers even when nested.
fn configuration(data: &Value) -> Result<Value, Error> {
    let field = |k: &str| match (data.get(k), data["data"].get(k)) {
        (Some(a), Some(b)) if a != b => Err(Error::Protocol),
        (outer, inner) => Ok(outer.or(inner)),
    };
    let servers = field("iceServers")?
        .filter(|list| list.is_array())
        .ok_or(Error::Protocol)?;
    let policy = match field("force_relay")? {
        None => false,
        Some(Value::Bool(b)) => *b,
        _ => return Err(Error::Protocol),
    };
    Ok(json!({"iceServers":servers,"force_relay":policy}))
}

// room_info may return the room itself instead of the tagged acknowledgement
// used by control and refresh_reconnect_key. It grants no peer access.
fn confirms_publication(data: &Value) -> bool {
    let first = &data[0];
    first == "success"
        || (first["room_id"].as_str().is_some_and(|id| !id.is_empty())
            && first["publisher"].is_object())
}

pub(super) async fn viewer(engine: Engine, controller: &Controller) -> Result<Direct, Error> {
    timeout(CONTROL_TIMEOUT, control(engine, controller))
        .await
        .map_err(|_| Error::Timeout)?
}

async fn control(mut engine: Engine, controller: &Controller) -> Result<Direct, Error> {
    let id = Uuid::new_v4().to_string();
    let streamer = json!({
        "control_id":id,
        "device_capability":{"display_info":[],"ice_id":"","video_codec_capability":[]}
    });
    let request = json!(["control", {
        "app_control_id":id,
        "app_data":{"_placeholder":true,"num":0},
        "streamer_data":streamer.to_string()
    }]);
    engine.text(format!("451-{INITIAL_ACK}{request}")).await?;
    let mut options = vec![4];
    options.extend(uu_wire::connect_options(
        &controller.device_id,
        &controller.version,
    ));
    engine.write(Message::binary(options)).await?;

    let mut early = Vec::new();
    let mut size = 0;
    loop {
        let message = engine.read().await?;
        let Some(packet) = engine.handle(message).await? else {
            continue;
        };
        match &packet.kind {
            Kind::Ack(INITIAL_ACK) => {
                let grant = &packet.data[1];
                if packet.data[0] != "success" {
                    return Err(match grant["code"].as_i64() {
                        Some(1120) => Error::LoginRequired,
                        Some(code) => Error::Rejected(code),
                        None => Error::Protocol,
                    });
                }
                // The acknowledgement names the host and this ICE session but
                // may leave out the control ID this request introduced.
                let mut header = grant.as_object().ok_or(Error::Protocol)?.clone();
                let stated = header.entry("app_control_id").or_insert_with(|| json!(id));
                if *stated != id.as_str() {
                    return Err(Error::Protocol);
                }
                let route = Route::new(Side::Viewer, &header.into())?;
                let ice = configuration(grant)?;
                return Ok(Direct {
                    engine,
                    route,
                    ice,
                    renew: None,
                    early,
                });
            }
            Kind::Event(name) if name == "expired" => return Err(Error::LoginRequired),
            Kind::Event(name)
                if matches!(name.as_str(), "soac" | "released" | "leave" | "left") =>
            {
                size += packet.size;
                if size > MAX_MESSAGE {
                    return Err(Error::Protocol);
                }
                early.push(packet);
            }
            _ => {}
        }
    }
}

pub(super) async fn host(engine: Engine, published: impl FnOnce()) -> Result<Direct, Error> {
    timeout(RENEW_IDLE, publish(engine, published))
        .await
        .map_err(|_| Error::Timeout)?
}

async fn publish(mut engine: Engine, published: impl FnOnce()) -> Result<Direct, Error> {
    engine
        .text(format!("42{INITIAL_ACK}[\"room_info\"]"))
        .await?;
    let mut renew = Renewal::new();
    let mut notify = Some(published);
    loop {
        let message = tokio::select! {
            biased;
            _=Renewal::wait(Some(&renew))=>{
                renew.refresh(&mut engine).await?;
                continue;
            }
            message=engine.read()=>message?,
        };
        let Some(packet) = engine.handle(message).await? else {
            continue;
        };
        match &packet.kind {
            Kind::Ack(id) => {
                renew.ack(*id, &packet)?;
                if *id == INITIAL_ACK
                    && confirms_publication(&packet.data)
                    && let Some(published) = notify.take()
                {
                    published();
                }
            }
            Kind::Event(name) if name == "be-controlled" => {
                let header = &packet.data;
                // A plain presence notification is not a request. A claimed
                // binary part, on the other hand, must resolve to this packet.
                if !packet.has_attachments() && header["app_data"].get("_placeholder").is_none() {
                    continue;
                }
                let data = packet.attachment(&header["app_data"])?;
                let payload = data.strip_prefix(&[4]).unwrap_or(data);
                if !uu_wire::is_mapping_request(payload) {
                    continue;
                }
                let route = Route::new(Side::Host, header)?;
                let ice = configuration(header)?;
                return Ok(Direct {
                    engine,
                    route,
                    ice,
                    renew: Some(renew),
                    early: Vec::new(),
                });
            }
            Kind::Event(name) if name == "expired" => return Err(Error::LoginRequired),
            Kind::Event(name) if room_departure(name, &packet.data) => {
                return Err(Error::Disconnected);
            }
            // No offer or candidate establishes a session without the tool request.
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::Decoder;
    use tokio_tungstenite::tungstenite::Message;

    #[test]
    fn nested_ice_honors_mandatory_relay() {
        let config = configuration(&json!({"force_relay":true, "data":{"iceServers":[]}})).unwrap();
        assert_eq!(config, json!({"force_relay":true,"iceServers":[]}));
        assert_eq!(
            configuration(&json!({"force_relay":true})),
            Err(Error::Protocol)
        );
        for policy in [json!(false), json!(true), json!("invalid")] {
            let other = policy != true;
            assert_eq!(
                configuration(
                    &json!({"iceServers":[], "force_relay":policy, "data":{"force_relay":other}})
                ),
                Err(Error::Protocol)
            );
        }
        assert_eq!(
            configuration(&json!({"iceServers":[],"data":{"iceServers":[{}]}})),
            Err(Error::Protocol)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stale_refresh_does_not_extend_deadline() {
        let mut state = Renewal::new();
        let initial = Instant::now();
        assert_eq!(state.next, initial + RETRY);
        let mut decoder = Decoder::default();
        let packet = decoder
            .push(Message::text(
                r#"4313["success",{"reconnect_key":"test-key"}]"#,
            ))
            .unwrap()
            .unwrap();
        state.last_request = 13;
        state.ack(14, &packet).unwrap();
        assert_eq!(state.next, initial + RETRY);
        state.ack(13, &packet).unwrap();
        assert_eq!(state.next, initial + REFRESH);
        tokio::time::advance(Duration::from_secs(15)).await;
        state.ack(12, &packet).unwrap();
        assert_eq!(state.next, initial + REFRESH);
        let expired = decoder
            .push(Message::text(r#"4314["fail",{"code":1120}]"#))
            .unwrap()
            .unwrap();
        state.last_request = 14;
        assert!(matches!(state.ack(14, &expired), Err(Error::LoginRequired)));
    }
}
