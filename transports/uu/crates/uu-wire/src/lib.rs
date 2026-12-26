// SPDX-License-Identifier: GPL-3.0-or-later

mod control;
mod protobuf;

use bytes::Bytes;
use protobuf::{WireValue, bytes, decode_wire, int, unique};
use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

pub use control::{
    ControlKind, connect_options, control_kind, echo_reply, echo_request, initialization,
    is_mapping_request, metrics,
};
/// Local receive limit, including the protobuf envelope.
pub const MAX_MESSAGE: usize = 262_144;
/// Preferred TCP read size, not a limit on incoming DATA.
pub const CHUNK: usize = 16 * 1024;
const MAPPING: u32 = 27;
const SYN: u64 = 0;
const FIN: u64 = 1;
const DATA: u64 = 2;
const SYN_ACK: u64 = 3;
// Only after the viewer offered and the host accepted wataru_credit=1.
// The official DATA_ACK (4) is unrelated to target socket progress.
const WATARU_WRITTEN: u64 = 0x5741_0001;
const WATARU_END: u64 = 0x5741_0002;
const WATARU_RESET: u64 = 0x5741_0003;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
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

/// A host echoes the complete incoming key with its original wire types.
/// A viewer uses the v1 profile and never accepts a partial key match.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Key([Id; 3]);

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Id {
    Missing,
    Number(u64),
    Bytes(Bytes),
}

/// Only the encoding is reported. Identifiers, including opaque byte strings,
/// never enter the status or logs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyType {
    Missing,
    Number,
    Bytes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    Other,
    DataAck,
    Unknown,
    SynAck([KeyType; 3]),
    Mapping,
}

impl Key {
    pub fn numeric(prefix: u64, rule: u64, stream: u64) -> Self {
        Self([prefix, rule, stream].map(Id::Number))
    }

    /// The macOS responder writes 1 in field 1 of a v1 SYN_ACK, regardless
    /// of reconnects. The local generation is not part of this field.
    pub fn mapping_v1(rule: u64, stream: u64) -> Self {
        Self::numeric(1, rule, stream)
    }

    /// For classifying an unassociated response only. Dispatch always uses
    /// the complete key; matching fields never authorize a different stream.
    pub fn differences(&self, other: &Self) -> [bool; 3] {
        std::array::from_fn(|i| self.0[i] != other.0[i])
    }

    fn shape(&self) -> [KeyType; 3] {
        self.0.each_ref().map(|id| match id {
            Id::Missing => KeyType::Missing,
            Id::Number(_) => KeyType::Number,
            Id::Bytes(_) => KeyType::Bytes,
        })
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    #[serde(rename = "target_host", alias = "targetHost")]
    pub host: String,
    #[serde(rename = "target_port", alias = "targetPort")]
    pub port: u16,
}

fn target(payload: &[u8]) -> Result<(Target, bool), Reason> {
    #[derive(Deserialize)]
    struct Syn {
        version: Option<u32>,
        wataru_credit: Option<u32>,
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
    Ok((target, syn.wataru_credit == Some(1)))
}

/// The host's answer to a SYN. A host may word a refusal in its own way.
fn acknowledgement(payload: &[u8]) -> Reply {
    #[derive(Deserialize)]
    struct Ack {
        ok: bool,
        version: Option<u32>,
        wataru_credit: Option<u32>,
        wataru_window: Option<u64>,
        #[serde(default)]
        error: serde_json::Value,
    }
    match serde_json::from_slice::<Ack>(payload) {
        Ok(ack) if ack.ok => match (ack.wataru_credit, ack.wataru_window) {
            (None, None) => Reply::SynAck(Ok(())),
            (Some(1), Some(n)) if ack.version == Some(1) && n > 0 => Reply::Window(n),
            _ => Reply::Malformed,
        },
        Ok(ack) => Reply::SynAck(Err(serde_json::from_value(ack.error).unwrap_or(Reason::Io))),
        Err(_) => Reply::Malformed,
    }
}

/// What a host receives from its viewer.
pub enum Request {
    Syn(Result<Target, Reason>),
    SynWithCredit(Target),
    Data(Bytes),
    Fin,
}

/// What a viewer sends. FIN ends both directions of a stream.
pub enum Command {
    Syn(Target),
    /// Ask for progress-based flow control. A plain SynAck remains valid.
    SynWithCredit(Target),
    Data(Bytes),
    Fin,
}

/// What a host sends and a viewer receives.
#[derive(Debug, PartialEq, Eq)]
pub enum Reply {
    /// A keyed but malformed reply does not establish that the target closed.
    /// The viewer must cancel that flow. A host reporting it sends a reset.
    Malformed,
    SynAck(Result<(), Reason>),
    /// Positive initial per-flow byte allowance, conveyed in a successful SYN_ACK.
    Window(u64),
    /// Cumulative bytes written to the target TCP socket, not application acknowledgements.
    Written(u64),
    /// Final upload count or an explicit failure, only on a negotiated flow.
    End(Result<u64, Reason>),
    Data(Bytes),
    Fin,
}

pub struct Frame<T> {
    pub key: Key,
    pub kind: T,
}

/// Frame types one side acts on. `None` skips the others, such as DATA_ACK.
pub trait Incoming: Sized {
    fn parse(kind: u64, payload: &[u8]) -> Option<Self>;

    /// Only a successful SYN_ACK establishes whether the host reports upload progress.
    fn upload_credit(&self) -> Option<bool> {
        None
    }
}

pub trait Outgoing: From<Bytes> {
    fn kind(&self) -> u64;
    fn is_syn(&self) -> bool {
        self.kind() == SYN
    }
    fn payload(&self) -> Option<Bytes>;
    /// DATA may be split to fit a smaller receive limit; other frames may not.
    fn data(&self) -> Option<&Bytes>;
}

impl Incoming for Request {
    fn parse(kind: u64, payload: &[u8]) -> Option<Self> {
        match kind {
            SYN => Some(match target(payload) {
                Ok((target, true)) => Self::SynWithCredit(target),
                Ok((target, false)) => Self::Syn(Ok(target)),
                Err(error) => Self::Syn(Err(error)),
            }),
            FIN => Some(Self::Fin),
            DATA => Some(Self::Data(Bytes::copy_from_slice(payload))),
            _ => None,
        }
    }
}

impl Incoming for Reply {
    fn upload_credit(&self) -> Option<bool> {
        match self {
            Self::SynAck(Ok(())) => Some(false),
            Self::Window(_) => Some(true),
            _ => None,
        }
    }

    fn parse(kind: u64, payload: &[u8]) -> Option<Self> {
        match kind {
            SYN_ACK => Some(acknowledgement(payload)),
            WATARU_WRITTEN | WATARU_END => Some(match payload.try_into().map(u64::from_be_bytes) {
                Ok(n) if kind == WATARU_WRITTEN => Self::Written(n),
                Ok(n) => Self::End(Ok(n)),
                Err(_) => Self::Malformed,
            }),
            WATARU_RESET => Some(match serde_json::from_slice(payload) {
                Ok(reason) => Self::End(Err(reason)),
                Err(_) => Self::Malformed,
            }),
            FIN => Some(Self::Fin),
            DATA => Some(Self::Data(Bytes::copy_from_slice(payload))),
            _ => None,
        }
    }
}

impl From<Bytes> for Command {
    fn from(data: Bytes) -> Self {
        Self::Data(data)
    }
}

impl Outgoing for Command {
    fn kind(&self) -> u64 {
        match self {
            Self::Syn(_) | Self::SynWithCredit(_) => SYN,
            Self::Data(_) => DATA,
            Self::Fin => FIN,
        }
    }

    fn payload(&self) -> Option<Bytes> {
        match self {
            Self::Syn(target) | Self::SynWithCredit(target) => {
                let mut value = serde_json::json!({
                    "version":1, "target_host":target.host, "target_port":target.port
                });
                if matches!(self, Self::SynWithCredit(_)) {
                    value["wataru_credit"] = serde_json::json!(1);
                }
                Some(value.to_string().into())
            }
            Self::Data(data) => Some(data.clone()),
            Self::Fin => None,
        }
    }

    fn data(&self) -> Option<&Bytes> {
        match self {
            Self::Data(data) => Some(data),
            _ => None,
        }
    }
}

impl From<Bytes> for Reply {
    fn from(data: Bytes) -> Self {
        Self::Data(data)
    }
}

impl Outgoing for Reply {
    fn kind(&self) -> u64 {
        match self {
            Self::SynAck(_) | Self::Window(_) => SYN_ACK,
            Self::Written(_) => WATARU_WRITTEN,
            Self::End(Ok(_)) => WATARU_END,
            Self::End(Err(_)) | Self::Malformed => WATARU_RESET,
            Self::Data(_) => DATA,
            Self::Fin => FIN,
        }
    }

    fn payload(&self) -> Option<Bytes> {
        match self {
            Self::Window(window) => Some(
                serde_json::json!({
                    "version":1, "ok":true, "wataru_credit":1, "wataru_window":window
                })
                .to_string()
                .into(),
            ),
            Self::Written(total) | Self::End(Ok(total)) => {
                Some(Bytes::copy_from_slice(&total.to_be_bytes()))
            }
            Self::End(Err(reason)) => Some(serde_json::json!(reason).to_string().into()),
            Self::Malformed => Some(serde_json::json!(Reason::Protocol).to_string().into()),
            Self::SynAck(result) => {
                let mut value = serde_json::json!({"version":1,"ok":result.is_ok()});
                if let Err(reason) = result {
                    value["error"] = serde_json::json!(reason);
                }
                Some(value.to_string().into())
            }
            Self::Data(data) => Some(data.clone()),
            Self::Fin => None,
        }
    }

    fn data(&self) -> Option<&Bytes> {
        match self {
            Self::Data(data) => Some(data),
            _ => None,
        }
    }
}

impl<T: Incoming> Frame<T> {
    /// Decode FILE messages. Unrelated RPCs and DATA_ACK are not mapping
    /// frames. A bad SYN target gets its own negative acknowledgment.
    pub fn decode(input: &[u8]) -> Result<Option<Self>, Invalid> {
        Self::classify(input).map(|(_, frame)| frame)
    }

    /// Classify on the same strict decoding path used to deliver a frame.
    pub fn classify(input: &[u8]) -> Result<(FileKind, Option<Self>), Invalid> {
        if input.len() > MAX_MESSAGE {
            return Err(Invalid);
        }
        let outer = decode_wire(input)?;
        let raw = match unique(&outer, MAPPING)? {
            Some(WireValue::Bytes(b)) => b,
            None => return Ok((FileKind::Other, None)),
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
            None => SYN,
            Some(WireValue::Varint(kind)) => kind,
            _ => return Err(Invalid),
        };
        let parsed = T::parse(kind, payload);
        let class = match kind {
            SYN_ACK => FileKind::SynAck(key.shape()),
            4 => FileKind::DataAck,
            _ if parsed.is_none() => FileKind::Unknown,
            _ => FileKind::Mapping,
        };
        Ok((class, parsed.map(|kind| Self { key, kind })))
    }
}

/// Sequence numbers belong to the whole peer, not to one data channel.
fn message(seq: u64, field: u32, payload: &[u8]) -> Bytes {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    protobuf::envelope(seq, now.as_secs(), field, payload).into()
}

impl<T: Outgoing> Frame<T> {
    pub fn encode(&self, seq: u64) -> Bytes {
        let mut frame = Vec::new();
        self.key.write(&mut frame);
        // Viewers rely on the proto3 default for SYN, so an absent type is SYN.
        let kind = self.kind.kind();
        if kind != SYN {
            int(4, kind, &mut frame);
        }
        if let Some(payload) = self.kind.payload() {
            bytes(5, &payload, &mut frame);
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
        // A byte string prefix, numeric rule, omitted stream zero and SYN type.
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
                Frame::<Request>::decode(&envelope(1, 0, 27, &[32, kind]))
                    .unwrap()
                    .is_none()
            );
        }
        assert!(
            Frame::<Request>::decode(&envelope(1, 0, 21, b"unrelated"))
                .unwrap()
                .is_none()
        );
        assert!(Frame::<Request>::decode(&envelope(1, 0, 27, &[32, 0, 32, 2])).is_err());
        assert!(Frame::<Request>::decode(&[0x80; 12]).is_err());
    }

    #[test]
    fn a_viewer_opens_with_the_default_type_and_reads_each_kind_of_reply() {
        // Field 4 is absent for SYN, as in the frames official viewers send.
        let syn = Frame {
            key: Key::numeric(7, 1, 300),
            kind: Command::Syn(Target {
                host: "127.0.0.1".into(),
                port: 57723,
            }),
        }
        .encode(5);
        let outer = decode_wire(&syn).unwrap();
        let WireValue::Bytes(frame) = outer.last().unwrap().value else {
            panic!()
        };
        let body = br#"{"target_host":"127.0.0.1","target_port":57723,"version":1}"#;
        let mut expected = vec![8, 7, 16, 1, 24, 0xac, 2, 42, body.len() as u8];
        expected.extend_from_slice(body);
        assert_eq!(frame, expected);

        let reply = |bytes: &[u8]| {
            Frame::<Reply>::decode(&envelope(3, 9, 27, bytes))
                .unwrap()
                .map(|frame| frame.kind)
        };
        let with = |kind: u8, payload: &[u8]| {
            let mut frame = vec![8, 7, 16, 1, 24, 1, 32, kind];
            bytes(5, payload, &mut frame);
            reply(&frame)
        };
        assert_eq!(
            with(3, br#"{"version":1,"ok":true}"#),
            Some(Reply::SynAck(Ok(())))
        );
        for (body, reason) in [
            (
                &br#"{"version":1,"ok":false,"error":"refused"}"#[..],
                Reason::Refused,
            ),
            (br#"{"ok":false,"error":"worded differently"}"#, Reason::Io),
            (br#"{"ok":false}"#, Reason::Io),
            (br#"{"ok":false,"error":"protocol"}"#, Reason::Protocol),
        ] {
            assert_eq!(with(3, body), Some(Reply::SynAck(Err(reason))));
        }
        assert_eq!(with(3, b"{"), Some(Reply::Malformed));
        assert_eq!(
            with(2, b"\x00\xff"),
            Some(Reply::Data(Bytes::from_static(b"\x00\xff")))
        );
        assert_eq!(reply(&[8, 7, 16, 1, 24, 1, 32, 1]), Some(Reply::Fin));
        // A viewer never accepts a SYN or acts on DATA_ACK.
        assert_eq!(reply(&[8, 7, 16, 1, 24, 1]), None);
        assert_eq!(with(4, b""), None);
    }

    #[test]
    fn accepts_target_without_an_explicit_version() {
        let (t, credit) = target(br#"{"targetHost":"[::1]","targetPort":23}"#).unwrap();
        assert!(!credit);
        assert_eq!(t.port, 23);
    }

    #[test]
    fn only_a_successful_host_reply_reports_upload_credit() {
        assert_eq!(Reply::SynAck(Ok(())).upload_credit(), Some(false));
        assert_eq!(Reply::Window(8192).upload_credit(), Some(true));
        assert_eq!(Reply::SynAck(Err(Reason::Busy)).upload_credit(), None);
        assert_eq!(Reply::Malformed.upload_credit(), None);
        assert_eq!(Reply::Written(32).upload_credit(), None);
        assert_eq!(Request::Fin.upload_credit(), None);
    }

    #[test]
    fn upload_credit_requires_an_explicit_offer_and_positive_acceptance() {
        let key = Key::numeric(1, 2, 3);
        let target = Target {
            host: "target.test".into(),
            port: 57723,
        };
        let offer = Frame {
            key: key.clone(),
            kind: Command::SynWithCredit(target.clone()),
        }
        .encode(5);
        let frame = Frame::<Request>::decode(&offer).unwrap().unwrap();
        assert!(matches!(frame.kind, Request::SynWithCredit(t) if t == target));
        for kind in [
            Reply::Window(512),
            Reply::Written(1 << 35),
            Reply::End(Ok(1 << 35)),
            Reply::End(Err(Reason::Overflow)),
        ] {
            let frame = Frame {
                key: key.clone(),
                kind,
            };
            let bytes = frame.encode(6);
            let decoded = Frame::<Reply>::decode(&bytes).unwrap().unwrap();
            assert!(decoded.key == key);
            assert_eq!(decoded.kind, frame.kind);
        }
        for payload in [
            &br#"{"ok":true,"wataru_credit":1}"#[..],
            br#"{"ok":true,"wataru_credit":1,"wataru_window":0}"#,
            br#"{"ok":true,"wataru_credit":2,"wataru_window":1024}"#,
        ] {
            assert_eq!(acknowledgement(payload), Reply::Malformed);
        }
        for kind in [WATARU_WRITTEN, WATARU_END, WATARU_RESET] {
            assert_eq!(Reply::parse(kind, b""), Some(Reply::Malformed));
        }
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
