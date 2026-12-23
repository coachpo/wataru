// SPDX-License-Identifier: GPL-3.0-or-later

//! Ordered port mapping messages for paired transport peers.
//! The DCEP subprotocol selects the credit/half-close dialect *before* opening a TCP target.

mod protobuf;

use bytes::Bytes;
use protobuf::{WireField, WireValue, bytes, decode_wire, envelope, int};
use serde::{Deserialize, Serialize};
use std::fmt;

pub const PROTOCOL: &str = "uu-transport/2";
pub const CHUNK: usize = 16 * 1024;
pub const MAX_MESSAGE: usize = 262_144;
const MAPPING: u32 = 27;

/// Encode ConnectOptions for the port-mapping tool only.
/// No terminal, desktop, clipboard or media capability is advertised.
pub fn encode_connect_options(platform: u32, device: &str, version: &str) -> Vec<u8> {
    let mut out = Vec::new();
    int(1, 9, &mut out);
    int(8, platform.into(), &mut out);
    bytes(9, device.as_bytes(), &mut out);
    int(10, 1, &mut out);
    bytes(12, version.as_bytes(), &mut out);
    out
}

/// Never admit a connection with an unknown, missing or ambiguous tool type.
pub fn is_mapping_request(input: &[u8]) -> bool {
    let Ok(fields) = decode_wire(input) else {
        return false;
    };
    let mut types = fields.iter().filter(|f| f.number == 1);
    matches!(types.next().map(|f| &f.value), Some(WireValue::Varint(9))) && types.next().is_none()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub id: u64,
    pub kind: Kind,
}

#[derive(Clone, PartialEq, Eq)]
pub enum Kind {
    Open { service: String, window: u32 },
    Ready { window: u32 },
    Data(Bytes),
    Credit(u32),
    Fin,
    FinAck,
    Reset(Reason),
}

impl fmt::Debug for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Open { .. } => f.write_str("Open"),
            Self::Ready { .. } => f.write_str("Ready"),
            Self::Data(b) => f.debug_tuple("Data").field(&b.len()).finish(),
            Self::Credit(n) => f.debug_tuple("Credit").field(n).finish(),
            Self::Fin => f.write_str("Fin"),
            Self::FinAck => f.write_str("FinAck"),
            Self::Reset(reason) => f.debug_tuple("Reset").field(reason).finish(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    Refused,
    NotAllowed,
    Busy,
    Timeout,
    Cancelled,
    Io,
    Protocol,
}

#[derive(Debug, thiserror::Error)]
#[error("invalid ordered mapping message")]
pub struct Invalid;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Open<'a> {
    version: u8,
    service: &'a str,
    window: u32,
}

pub fn valid_service(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
}

fn number(field: &WireField<'_>, n: u32) -> Result<u64, Invalid> {
    match field.value {
        WireValue::Varint(v) if field.number == n => Ok(v),
        _ => Err(Invalid),
    }
}

fn payload<'a>(field: &WireField<'a>, n: u32) -> Result<&'a [u8], Invalid> {
    match field.value {
        WireValue::Bytes(v) if field.number == n => Ok(v),
        _ => Err(Invalid),
    }
}

fn amount(data: &[u8]) -> Result<u32, Invalid> {
    let n = u32::from_be_bytes(data.try_into().map_err(|_| Invalid)?);
    if n == 0 { Err(Invalid) } else { Ok(n) }
}

impl Frame {
    /// A session has one ordered SCTP association. Stream IDs are allocated across all rules.
    pub fn encode(&self, sequence: u64) -> Result<Bytes, Invalid> {
        if self.id == 0 || sequence == 0 {
            return Err(Invalid);
        }
        let mut frame = Vec::new();
        int(1, 1, &mut frame);
        int(2, 1, &mut frame);
        int(3, self.id, &mut frame);
        let mut body = |kind, data: &[u8]| {
            int(4, kind, &mut frame);
            if !data.is_empty() {
                bytes(5, data, &mut frame);
            }
        };
        match &self.kind {
            Kind::Open { service, window } if *window != 0 && valid_service(service) => {
                let open = Open {
                    version: 2,
                    service,
                    window: *window,
                };
                body(0, &serde_json::to_vec(&open).map_err(|_| Invalid)?);
            }
            Kind::Fin => body(1, &[]),
            Kind::Data(b) if (1..=CHUNK).contains(&b.len()) => body(2, b),
            Kind::Ready { window } if *window != 0 => body(3, &window.to_be_bytes()),
            Kind::Credit(n) if *n != 0 => body(4, &n.to_be_bytes()),
            Kind::FinAck => body(5, &[]),
            Kind::Reset(reason) => body(6, &serde_json::to_vec(reason).map_err(|_| Invalid)?),
            _ => return Err(Invalid),
        }
        Ok(envelope(sequence, 0, MAPPING, &frame).into())
    }

    /// Reject skipped, duplicated and malformed messages; continuing would corrupt a byte stream.
    pub fn decode(input: &[u8], expected: u64) -> Result<Self, Invalid> {
        if input.len() > MAX_MESSAGE || expected == 0 {
            return Err(Invalid);
        }
        let outer = decode_wire(input).map_err(|_| Invalid)?;
        let [seq, frame] = outer.as_slice() else {
            return Err(Invalid);
        };
        if number(seq, 1)? != expected {
            return Err(Invalid);
        }
        let inner = decode_wire(payload(frame, MAPPING)?).map_err(|_| Invalid)?;
        let [session, rule, stream, kind, tail @ ..] = inner.as_slice() else {
            return Err(Invalid);
        };
        let id = number(stream, 3)?;
        if number(session, 1)? != 1 || number(rule, 2)? != 1 || id == 0 {
            return Err(Invalid);
        }
        let data = match tail {
            [] => &[][..],
            [p] => payload(p, 5)?,
            _ => return Err(Invalid),
        };
        let kind = match number(kind, 4)? {
            0 => {
                let open: Open<'_> = serde_json::from_slice(data).map_err(|_| Invalid)?;
                if open.version != 2 || open.window == 0 || !valid_service(open.service) {
                    return Err(Invalid);
                }
                Kind::Open {
                    service: open.service.to_owned(),
                    window: open.window,
                }
            }
            1 if data.is_empty() => Kind::Fin,
            2 if (1..=CHUNK).contains(&data.len()) => Kind::Data(Bytes::copy_from_slice(data)),
            3 => Kind::Ready {
                window: amount(data)?,
            },
            4 => Kind::Credit(amount(data)?),
            5 if data.is_empty() => Kind::FinAck,
            6 => Kind::Reset(serde_json::from_slice(data).map_err(|_| Invalid)?),
            _ => return Err(Invalid),
        };
        Ok(Self { id, kind })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_single_explicit_mapping_tool_is_accepted() {
        let payload = encode_connect_options(92, "test", "1");
        assert_eq!(payload, b"\x08\x09\x40\x5c\x4a\x04test\x50\x01\x62\x011");
        assert!(is_mapping_request(&payload));
        for bad in [
            &[][..],
            &[8, 1],
            &[8, 9, 8, 1],
            &[8, 9, 8, 9],
            &[10, 1, 9],
            &[16, 9],
            &payload[..payload.len() - 1],
        ] {
            assert!(!is_mapping_request(bad));
        }
    }

    #[test]
    fn ordered_frames_preserve_bytes_and_reject_truncation_or_sequence_gaps() {
        for kind in [
            Kind::Open {
                service: "simple-tunnel".into(),
                window: 8192,
            },
            Kind::Ready { window: 4096 },
            Kind::Data(Bytes::from(vec![0xff; CHUNK])),
            Kind::Credit(83),
            Kind::Fin,
            Kind::FinAck,
            Kind::Reset(Reason::Cancelled),
        ] {
            let frame = Frame { id: u64::MAX, kind };
            let encoded = frame.encode(12345).unwrap();
            assert_eq!(frame, Frame::decode(&encoded, 12345).unwrap());
            assert!(Frame::decode(&encoded, 12346).is_err());
            assert!(Frame::decode(&encoded[..encoded.len() - 1], 12345).is_err());
        }
    }

    #[test]
    fn refuses_legacy_arbitrary_targets_and_unrelated_rpc() {
        let mut inner = vec![8, 1, 16, 1, 24, 1, 32, 0];
        bytes(
            5,
            br#"{"version":1,"target_host":"127.0.0.1","target_port":8080}"#,
            &mut inner,
        );
        assert!(Frame::decode(&envelope(1, 0, MAPPING, &inner), 1).is_err());
        assert!(Frame::decode(&envelope(1, 0, 3, &inner), 1).is_err());
        assert!(Frame::decode(&[0x80; 12], 1).is_err());
        let data = Frame {
            id: 1,
            kind: Kind::Data(Bytes::from_static(b"content_marker")),
        };
        assert!(!format!("{data:?}").contains("content_marker"));
    }
}
