// SPDX-License-Identifier: GPL-3.0-or-later

mod control;
mod protobuf;

use bytes::Bytes;
use protobuf::{WireValue, bytes, decode_wire, int, unique};
use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

pub use control::{echo_reply, initialization, is_mapping_request, metrics};
/// Local receive limit, including the protobuf envelope.
pub const MAX_MESSAGE: usize = 262_144;
/// Preferred TCP read size, not a limit on incoming DATA.
pub const CHUNK: usize = 16 * 1024;
const MAPPING: u32 = 27;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    InvalidTarget,
    Refused,
    Busy,
    Timeout,
    Cancelled,
    Io,
    Overflow,
    Protocol,
}

#[derive(Debug, thiserror::Error)]
#[error("invalid mapping message")]
pub struct Invalid;

impl From<protobuf::WireError> for Invalid {
    fn from(_: protobuf::WireError) -> Self {
        Self
    }
}

/// The viewer owns all three identifiers. Echo their wire type, including
/// omitted proto3 defaults, and never assume stream numbers are global.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Key([Id; 3]);

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Id {
    Missing,
    Number(u64),
    Bytes(Bytes),
}

impl Key {
    pub fn numeric(session: u64, rule: u64, stream: u64) -> Self {
        Self([session, rule, stream].map(Id::Number))
    }

    fn decode(fields: &[protobuf::WireField<'_>]) -> Result<Self, Invalid> {
        let id = |n| match unique(fields, n)? {
            Some(WireValue::Varint(x)) => Ok(Id::Number(x)),
            Some(WireValue::Bytes(x)) => Ok(Id::Bytes(Bytes::copy_from_slice(x))),
            None => Ok(Id::Missing),
            _ => Err(Invalid),
        };
        Ok(Self([id(1)?, id(2)?, id(3)?]))
    }

    fn write(&self, out: &mut Vec<u8>) {
        for (number, id) in (1..=3).zip(&self.0) {
            match id {
                Id::Number(n) => int(number, *n, out),
                Id::Bytes(b) => bytes(number, b, out),
                Id::Missing => {}
            }
        }
    }
}

#[derive(Deserialize)]
pub struct Target {
    #[serde(rename = "target_host", alias = "targetHost")]
    pub host: String,
    #[serde(rename = "target_port", alias = "targetPort")]
    pub port: u16,
}

fn target(payload: &[u8]) -> Result<Target, Reason> {
    #[derive(Deserialize)]
    struct Syn {
        version: Option<u32>,
        #[serde(flatten)]
        target: Target,
    }
    let syn = serde_json::from_slice::<Syn>(payload).map_err(|_| Reason::InvalidTarget)?;
    let mut target = syn.target;
    target.host = target.host.trim().to_owned();
    if syn.version.is_some_and(|version| version != 1) || target.host.is_empty() || target.port == 0
    {
        return Err(Reason::InvalidTarget);
    }
    Ok(target)
}

pub enum Request {
    Syn(Result<Target, Reason>),
    Data(Bytes),
    Fin,
}

pub enum Reply {
    SynAck(Result<(), Reason>),
    Data(Bytes),
    Fin,
}

pub struct Frame<T> {
    pub key: Key,
    pub kind: T,
}

impl Frame<Request> {
    /// Decode FILE messages. Unrelated RPCs and DATA_ACK are not mapping
    /// requests. A bad SYN target gets its own negative acknowledgment.
    pub fn decode(input: &[u8]) -> Result<Option<Self>, Invalid> {
        if input.len() > MAX_MESSAGE {
            return Err(Invalid);
        }
        let outer = decode_wire(input)?;
        let raw = match unique(&outer, MAPPING)? {
            Some(WireValue::Bytes(b)) => b,
            None => return Ok(None),
            _ => return Err(Invalid),
        };
        let fields = decode_wire(raw)?;
        let key = Key::decode(&fields)?;
        let payload = match unique(&fields, 5)? {
            Some(WireValue::Bytes(b)) => b,
            None => &[],
            _ => return Err(Invalid),
        };
        let kind = match unique(&fields, 4)? {
            None | Some(WireValue::Varint(0)) => Request::Syn(target(payload)),
            Some(WireValue::Varint(1)) => Request::Fin,
            Some(WireValue::Varint(2)) => Request::Data(Bytes::copy_from_slice(payload)),
            Some(WireValue::Varint(_)) => return Ok(None),
            _ => return Err(Invalid),
        };
        Ok(Some(Self { key, kind }))
    }
}

/// Sequence numbers belong to the whole peer, not to one data channel.
fn message(seq: u64, field: u32, payload: &[u8]) -> Bytes {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    protobuf::envelope(seq, now.as_secs(), field, payload).into()
}

impl Frame<Reply> {
    pub fn encode(&self, seq: u64) -> Bytes {
        let mut frame = Vec::new();
        self.key.write(&mut frame);
        match &self.kind {
            Reply::SynAck(result) => {
                int(4, 3, &mut frame);
                let mut value = serde_json::json!({"version":1,"ok":result.is_ok()});
                if let Err(reason) = result {
                    value["error"] = serde_json::json!(reason);
                }
                bytes(5, value.to_string().as_bytes(), &mut frame);
            }
            Reply::Fin => int(4, 1, &mut frame),
            Reply::Data(data) => {
                int(4, 2, &mut frame);
                bytes(5, data, &mut frame);
            }
        }
        message(seq, MAPPING, &frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protobuf::envelope;

    #[test]
    fn viewer_ids_and_proto3_default_syn_roundtrip_in_ack() {
        // A byte string session, numeric rule, omitted stream zero and SYN type.
        let mut frame = vec![10, 2, 0xab, 0xcd, 16, 5];
        bytes(
            5,
            br#"{"version":1,"target_host":"nas.local","target_port":5000}"#,
            &mut frame,
        );
        let input = envelope(24, 123, 27, &frame);
        let request = Frame::decode(&input).unwrap().unwrap();
        let Request::Syn(Ok(target)) = request.kind else {
            panic!()
        };
        assert_eq!((target.host.as_str(), target.port), ("nas.local", 5000));
        let ack = Frame {
            key: request.key,
            kind: Reply::SynAck(Ok(())),
        }
        .encode(1);
        let outer = decode_wire(&ack).unwrap();
        let WireValue::Bytes(b) = outer.last().unwrap().value else {
            panic!()
        };
        assert_eq!(&b[..8], &[10, 2, 0xab, 0xcd, 16, 5, 32, 3]);
        assert!(b.ends_with(br#"{"ok":true,"version":1}"#));
    }

    #[test]
    fn handle_big_data_and_ignore_unrelated_file_operations() {
        let mut frame = vec![8, 1, 16, 1, 24, 1, 32, 2];
        bytes(5, &vec![7; 128 * 1024], &mut frame);
        let request = Frame::decode(&envelope(1, 0, 27, &frame)).unwrap().unwrap();
        assert!(matches!(request.kind, Request::Data(data) if data.len()==128*1024));
        for kind in [3, 4, 99] {
            assert!(
                Frame::decode(&envelope(1, 0, 27, &[32, kind]))
                    .unwrap()
                    .is_none()
            );
        }
        assert!(
            Frame::decode(&envelope(1, 0, 21, b"unrelated"))
                .unwrap()
                .is_none()
        );
        assert!(Frame::decode(&envelope(1, 0, 27, &[32, 0, 32, 2])).is_err());
        assert!(Frame::decode(&[0x80; 12]).is_err());
    }

    #[test]
    fn accepts_target_without_an_explicit_version() {
        let t = target(br#"{"targetHost":"[::1]","targetPort":23}"#).unwrap();
        assert_eq!(t.port, 23);
    }

    #[test]
    fn invalid_targets_and_private_v2_are_not_dialable() {
        for body in [
            r#"{"version":1,"target_host":" ","target_port":22}"#,
            r#"{"version":1,"target_host":"host","target_port":0}"#,
            r#"{"version":1,"target_host":"host","target_port":65536}"#,
            r#"{"version":2,"service":"foo","window":4096}"#,
        ] {
            assert!(target(body.as_bytes()).is_err());
        }
    }
}
