// SPDX-License-Identifier: GPL-3.0-or-later

//! Account room negotiation. Only accept an explicit port-mapping tool request;
//! the room is not an implicit authorization to process an arbitrary offer.

use super::{
    Error,
    engine::{Authorization, Engine, MAX_MESSAGE},
    packet::{Kind, Packet},
    soac::{Route, room_departure},
};
use serde_json::{Value, json};
use std::{collections::VecDeque, net::SocketAddr, path::Path, time::Duration};
use tokio::time::{Instant, sleep_until, timeout};
use tokio_tungstenite::tungstenite::Message;
use uu_identity::{Role, Room};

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
            Some(r) => sleep_until(r.next).await,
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
    pub pending: VecDeque<Packet>,
}

pub(super) async fn pair(
    room: Room,
    ca: Option<&Path>,
    loopback_only: bool,
    published: impl FnOnce(),
) -> Result<Direct, Error> {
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
        let engine = match Engine::open(&url, Authorization::Room(&room.token), ca, limit).await {
            Ok(engine) => engine,
            Err(e) if e.disconnected() => {
                last_error = e;
                continue;
            }
            Err(e) => return Err(e),
        };
        // Never re-send a control request to a second URL after it may have arrived.
        return match room.role {
            Role::Client => timeout(CONTROL_TIMEOUT, client(engine, &room))
                .await
                .map_err(|_| Error::Timeout)?,
            Role::Host => timeout(RENEW_IDLE, host(engine, published))
                .await
                .map_err(|_| Error::Timeout)?,
        };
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

async fn client(mut engine: Engine, room: &Room) -> Result<Direct, Error> {
    let control = uuid::Uuid::new_v4().to_string();
    let streamer = json!({"control_id":control,"device_capability":{"display_info":[],"ice_id":"","video_codec_capability":[]}});
    let header = json!({"app_control_id":control,"app_data":{"_placeholder":true,"num":0},"streamer_data":streamer.to_string()});
    engine
        .text(format!("451-{INITIAL_ACK}{}", json!(["control", header])))
        .await?;
    let mut bytes = vec![4];
    bytes.extend(uu_wire::encode_connect_options(
        room.controller_platform,
        &room.device_id,
        &room.client_version,
    ));
    engine.write(Message::binary(bytes)).await?;

    let mut pending = VecDeque::new();
    let mut total = 0;
    loop {
        let packet = engine.next_packet().await?;
        match &packet.kind {
            Kind::Ack(INITIAL_ACK) => {
                packet.check()?;
                if packet.data[0] != "success" {
                    return Err(Error::Protocol);
                }
                let data = &packet.data[1];
                let route = Route::new(Role::Client, data, Some(control))?;
                let ice = configuration(data)?;
                return Ok(Direct {
                    engine,
                    route,
                    ice,
                    renew: None,
                    pending,
                });
            }
            Kind::Event(name) if name == "expired" => return Err(Error::LoginRequired),
            Kind::Event(name)
                if matches!(name.as_str(), "soac" | "released" | "leave" | "left") =>
            {
                total += packet.size;
                if pending.len() >= 64 || total > MAX_MESSAGE {
                    return Err(Error::Protocol);
                }
                pending.push_back(packet);
            }
            _ => {}
        }
    }
}

// room_info may return the room itself instead of the tagged acknowledgement
// used by control and refresh_reconnect_key. It grants no peer access.
fn confirms_publication(data: &Value) -> bool {
    let first = &data[0];
    first == "success"
        || (first["room_id"].as_str().is_some_and(|id| !id.is_empty())
            && first["publisher"].is_object())
}

async fn host(mut engine: Engine, published: impl FnOnce()) -> Result<Direct, Error> {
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
                let route = Route::new(Role::Host, header, None)?;
                let ice = configuration(header)?;
                return Ok(Direct {
                    engine,
                    route,
                    ice,
                    renew: Some(renew),
                    pending: VecDeque::new(),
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
