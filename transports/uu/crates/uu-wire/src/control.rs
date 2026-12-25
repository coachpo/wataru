// SPDX-License-Identifier: GPL-3.0-or-later

use crate::{
    message,
    protobuf::{WireValue, bytes, decode_wire, int, unique},
};
use bytes::Bytes;

/// A viewer on macOS.
const PLATFORM: u64 = 4;

/// Presence of a tool status message is not permission to dial any target.
/// The room grant and the keyed SYN_ACK are checked separately.
#[derive(Debug, Eq, PartialEq)]
pub enum ControlKind {
    Selection,
    Inventory,
    Status,
    EchoRequest,
    EchoReply,
    Other,
}

pub fn control_kind(message: &[u8]) -> ControlKind {
    let Ok(fields) = decode_wire(message) else {
        return ControlKind::Other;
    };
    let mut bodies = fields.iter().filter(|field| field.number > 2);
    let (Some(field), None) = (bodies.next(), bodies.next()) else {
        return ControlKind::Other;
    };
    let WireValue::Bytes(payload) = field.value else {
        return ControlKind::Other;
    };
    match field.number {
        7 => ControlKind::Inventory,
        8 => ControlKind::Selection,
        13 => ControlKind::Status,
        3 => match decode_wire(payload).and_then(|v| unique(&v, 1)) {
            Ok(None | Some(WireValue::Varint(0))) => ControlKind::EchoRequest,
            Ok(Some(WireValue::Varint(1))) => ControlKind::EchoReply,
            _ => ControlKind::Other,
        },
        _ => ControlKind::Other,
    }
}

/// ConnectOptions asking a host for the port mapping tool. No desktop,
/// terminal, clipboard or media capability is advertised.
pub fn connect_options(device: &str, version: &str) -> Vec<u8> {
    let mut out = Vec::new();
    int(1, 9, &mut out);
    int(8, PLATFORM, &mut out);
    bytes(9, device.as_bytes(), &mut out);
    int(10, 1, &mut out);
    bytes(12, version.as_bytes(), &mut out);
    out
}

/// ConnectOptions.capture_type must select the port mapping tool unambiguously.
pub fn is_mapping_request(input: &[u8]) -> bool {
    matches!(
        decode_wire(input).and_then(|fields| unique(&fields, 1)),
        Ok(Some(WireValue::Varint(9)))
    )
}

/// SimpleAction.echoRequest, which a host answers whatever else it is doing.
pub fn echo_request(seq: u64) -> Bytes {
    message(seq, 3, &[8, 0])
}

/// SimpleAction.echoRequest (enum zero may be omitted). Never reflect caller
/// capability bits, request content or unrecognized commands.
pub fn echo_reply(input: &[u8], seq: u64) -> Option<Bytes> {
    let outer = decode_wire(input).ok()?;
    let request = match unique(&outer, 1).ok()? {
        Some(WireValue::Varint(n)) => n,
        None => 0,
        _ => return None,
    };
    let WireValue::Bytes(action) = unique(&outer, 3).ok()?? else {
        return None;
    };
    let action = decode_wire(action).ok()?;
    if !matches!(unique(&action, 1).ok()?, None | Some(WireValue::Varint(0))) {
        return None;
    }
    let mut reply = Vec::new();
    int(1, 1, &mut reply);
    bytes(2, format!(r#"{{"seq":{request}}}"#).as_bytes(), &mut reply);
    bytes(4, &[], &mut reply);
    Some(message(seq, 3, &reply))
}

/// Tool permission state for the authorized session. Advertise neither
/// sound nor optional system actions. Nothing here enables desktop access.
pub fn metrics(seq: u64) -> Bytes {
    let mut payload = Vec::new();
    bytes(1, &[1, 2], &mut payload); // GENERAL and SETTING
    bytes(3, &[], &mut payload);
    let mut setting = Vec::new();
    for field in 8..=10 {
        int(field, 2, &mut setting); // Allow
    }
    bytes(4, &setting, &mut payload);
    message(seq, 13, &payload)
}

/// The mapping panel waits for selection and inventory even on headless
/// hosts. Describe the same nominal screen as enrollment, without media.
pub fn initialization(mut next: impl FnMut() -> u64) -> [Bytes; 3] {
    let mut selection = Vec::new();
    bytes(3, b"Linux desktop", &mut selection);
    let mut rect = Vec::new();
    for (field, n) in [(3, 1920), (4, 1080), (5, 1920), (6, 1080)] {
        int(field, n, &mut rect);
    }
    let mut screen = Vec::new();
    int(2, 60, &mut screen);
    for field in [3, 4, 6] {
        bytes(field, &rect, &mut screen);
    }
    int(7, 1, &mut screen);
    screen.push(65); // field 8: device pixel ratio (fixed64)
    screen.extend_from_slice(&1.0_f64.to_le_bytes());
    let mut sources = Vec::new();
    bytes(1, &screen, &mut sources);
    [
        message(next(), 8, &selection),
        metrics(next()),
        message(next(), 7, &sources),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protobuf::envelope;

    #[test]
    fn only_a_single_explicit_mapping_tool_is_accepted() {
        assert!(is_mapping_request(&[
            8, 9, 64, 4, 74, 0, 80, 1, 90, 0, 98, 0
        ]));
        for bad in [
            &[][..],
            &[8, 1],
            &[8, 5],
            &[8, 8],
            &[8, 9, 8, 1],
            &[8, 9, 8, 9],
            &[10, 1, 9],
            &[16, 9],
            &[8, 9, 74, 4, 1],
        ] {
            assert!(!is_mapping_request(bad));
        }
    }

    #[test]
    fn connect_options_request_only_the_mapping_tool() {
        let payload = connect_options("test", "1");
        assert_eq!(payload, b"\x08\x09\x40\x04\x4a\x04test\x50\x01\x62\x011");
        assert!(is_mapping_request(&payload));
    }

    #[test]
    fn echo_correlates_request_without_enabling_other_tools() {
        for body in [&[][..], &[8, 0, 34, 2, 48, 2]] {
            let reply = echo_reply(&envelope(142, 0, 3, body), 3).unwrap();
            assert!(reply.ends_with(b"\x08\x01\x12\x0b{\"seq\":142}\x22\x00"));
        }
        let reply = echo_reply(&echo_request(7), 3).unwrap();
        assert!(reply.ends_with(b"\x08\x01\x12\x09{\"seq\":7}\x22\x00"));
        for action in [1, 4, 15, 23] {
            assert!(echo_reply(&envelope(1, 0, 3, &[8, action]), 2).is_none());
        }
    }
}
