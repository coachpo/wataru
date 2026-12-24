// SPDX-License-Identifier: GPL-3.0-or-later

//! One SOAC route per authorized port mapping request.

use super::{Description, Error, Event, engine::Engine, packet::Packet};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use flate2::read::GzDecoder;
use serde_json::{Value, json};
use std::io::Read;
const MAX_SDP: usize = 1024 * 1024;

fn field<'a>(value: &'a Value, name: &str) -> Option<&'a Value> {
    value.get(name).or_else(|| value["data"].get(name))
}
fn id(value: &Value) -> Result<&str, Error> {
    value
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or(Error::Protocol)
}
fn ice_id(data: &Value) -> Option<&Value> {
    field(data, "ice_id").or_else(|| field(data, "iceId"))
}

pub(super) fn room_departure(name: &str, header: &Value) -> bool {
    matches!(name, "left" | "leave")
        && ["client_id", "app_control_id"].iter().all(|key| {
            header
                .get(*key)
                .zip(header["data"].get(*key))
                .is_none_or(|(a, b)| a == b)
        })
        && [header, &header["data"]].into_iter().all(|body| {
            ["ice_id", "iceId"]
                .iter()
                .all(|key| body.get(*key).is_none_or(|v| v == "" || v.is_null()))
        })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Side {
    Host,
    Viewer,
}

impl Side {
    fn sends(self) -> &'static str {
        match self {
            Self::Host => "answer",
            Self::Viewer => "offer",
        }
    }

    fn receives(self) -> &'static str {
        match self {
            Self::Host => "offer",
            Self::Viewer => "answer",
        }
    }
}

pub(super) struct Route {
    side: Side,
    peer: String,
    ice: String,
    app: String,
}

impl Route {
    pub fn new(side: Side, data: &Value) -> Result<Self, Error> {
        let peer = id(field(data, "client_id").ok_or(Error::Protocol)?)?.to_owned();
        let ice = id(ice_id(data).ok_or(Error::Protocol)?)?.to_owned();
        let stated = field(data, "app_control_id").map(id).transpose()?;
        let app = if let Some(app) = stated {
            app.to_owned()
        } else {
            let streamer: Value =
                serde_json::from_str(id(&data["streamer_data"])?).map_err(|_| Error::Protocol)?;
            id(&streamer["control_id"])?.to_owned()
        };
        let route = Self {
            side,
            peer,
            ice,
            app,
        };
        if !route.matches(data, true) {
            return Err(Error::Protocol);
        }
        Ok(route)
    }

    fn matches(&self, header: &Value, require_ice: bool) -> bool {
        // Check every supplied identity, not just the first spelling found.
        (!require_ice || ice_id(header).is_some())
            && [header, &header["data"]].into_iter().all(|body| {
                let matches = |key: &str, id: &str| body.get(key).is_none_or(|v| v == id);
                matches("ice_id", &self.ice)
                    && matches("iceId", &self.ice)
                    && matches("client_id", &self.peer)
                    && matches("app_control_id", &self.app)
            })
    }

    pub fn receive(&self, name: &str, packet: &Packet) -> Result<Option<Event>, Error> {
        let header = &packet.data;
        match name {
            _ if room_departure(name, header) => return Err(Error::Disconnected),
            "released" | "left" | "leave" if self.matches(header, false) => {
                return Err(Error::Released);
            }
            "expired" => return Err(Error::LoginRequired),
            "soac" if self.matches(header, true) => {}
            _ => return Ok(None),
        }
        let data = header.get("data").unwrap_or(header);
        let kind = id(&data["type"])?;
        match kind {
            _ if kind == self.side.receives() => {
                Ok(Some(Event::Description(description(data, packet)?)))
            }
            "candidate" => {
                let raw = &data["candidate"];
                if raw.is_null() {
                    return Ok(None);
                }
                let value = raw
                    .as_str()
                    .or_else(|| raw["candidate"].as_str())
                    .ok_or(Error::Protocol)?;
                if value.is_empty() {
                    return Ok(None);
                }
                let candidate = value.strip_prefix("candidate:").unwrap_or(value);
                if candidate.is_empty() || candidate.contains(['\n', '\r']) {
                    return Err(Error::Protocol);
                }
                Ok(Some(Event::Candidate(candidate.to_string())))
            }
            _ => Err(Error::Protocol),
        }
    }

    async fn emit(&self, engine: &mut Engine, mut data: Value) -> Result<(), Error> {
        data["app_control_id"] = Value::String(self.app.clone());
        data["ice_id"] = Value::String(self.ice.clone());
        let message = json!(["soac",{"client_id":self.peer,"data":data}]);
        engine.text(format!("42{message}")).await
    }

    pub async fn send(&self, engine: &mut Engine, local: &Description) -> Result<(), Error> {
        if local.sdp.len() > MAX_SDP {
            return Err(Error::Protocol);
        }
        let mut data = json!({"type":self.side.sends(),"sdp":local.sdp});
        if self.side == Side::Viewer {
            data["ice_network_type"] = json!(3);
        }
        self.emit(engine, data).await
    }

    pub async fn candidate(
        &self,
        engine: &mut Engine,
        local: &Description,
        line: String,
    ) -> Result<(), Error> {
        let candidate = json!({"candidate":format!("candidate:{line}"),"sdpMid":local.mid,"sdpMLineIndex":local.index});
        self.emit(engine, json!({"type":"candidate","candidate":candidate}))
            .await
    }
}

fn description(data: &Value, packet: &Packet) -> Result<String, Error> {
    if let Some(text) = data["sdp"].as_str().filter(|s| !s.is_empty()) {
        return if text.len() <= MAX_SDP {
            Ok(text.to_owned())
        } else {
            Err(Error::Protocol)
        };
    }
    let gzip = &data["gzip_sdp"];
    let buffer;
    let bytes = if let Some(encoded) = gzip.as_str() {
        buffer = STANDARD.decode(encoded).map_err(|_| Error::Protocol)?;
        buffer.as_slice()
    } else {
        packet.attachment(gzip)?
    };
    let bytes = bytes.strip_prefix(&[4]).unwrap_or(bytes);
    let mut output = String::new();
    GzDecoder::new(bytes)
        .take(MAX_SDP as u64 + 1)
        .read_to_string(&mut output)
        .map_err(|_| Error::Protocol)?;
    if output.len() > MAX_SDP {
        return Err(Error::Protocol);
    }
    Ok(output)
}
