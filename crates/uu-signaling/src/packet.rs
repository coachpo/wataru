// SPDX-License-Identifier: GPL-3.0-or-later

//! Framing for the default Socket.IO namespace. Keep binary attachments as
//! bytes until their consumer is known; never print the packet or an SDP.

use super::{Error, engine::MAX_MESSAGE};
use serde_json::Value;
use tokio_tungstenite::tungstenite::Message;

pub(super) enum Kind {
    Ack(u64),
    Event(String),
}

pub(super) struct Packet {
    pub kind: Kind,
    pub data: Value,
    attachments: Vec<Vec<u8>>,
    pub size: usize,
}

impl Packet {
    pub fn provider(text: &str) -> Result<Self, Error> {
        let (name, data): (String, Value) =
            serde_json::from_str(text.strip_prefix("42").ok_or(Error::Protocol)?)
                .map_err(|_| Error::Protocol)?;
        Ok(Self {
            kind: Kind::Event(name),
            data,
            attachments: Vec::new(),
            size: text.len(),
        })
    }

    pub fn has_attachments(&self) -> bool {
        !self.attachments.is_empty()
    }

    pub fn attachment(&self, placeholder: &Value) -> Result<&[u8], Error> {
        if placeholder["_placeholder"] != true {
            return Err(Error::Protocol);
        }
        let index = placeholder["num"].as_u64().ok_or(Error::Protocol)?;
        self.attachments
            .get(index as usize)
            .map(Vec::as_slice)
            .ok_or(Error::Protocol)
    }

    pub fn check(&self) -> Result<(), Error> {
        match &self.kind {
            Kind::Event(name) if name == "expired" => Err(Error::LoginRequired),
            Kind::Ack(_) if self.data[0] == "fail" => Err(if self.data[1]["code"] == 1120 {
                Error::LoginRequired
            } else {
                Error::Denied
            }),
            _ => Ok(()),
        }
    }
}

#[derive(Default)]
pub(super) struct Decoder {
    pending: Option<(usize, Packet)>,
}

impl Decoder {
    /// Engine.IO pings are consumed by Engine, even between binary fragments.
    pub fn push(&mut self, message: Message) -> Result<Option<Packet>, Error> {
        if let Some((count, mut packet)) = self.pending.take() {
            let Message::Binary(b) = message else {
                return Err(Error::Protocol);
            };
            packet.size += b.len();
            if packet.size > MAX_MESSAGE {
                return Err(Error::Protocol);
            }
            packet.attachments.push(b.to_vec());
            if packet.attachments.len() == count {
                return Ok(Some(packet));
            }
            self.pending = Some((count, packet));
            return Ok(None);
        }
        let Message::Text(text) = message else {
            return Err(Error::Protocol);
        };
        let (prefix, rest) = text.split_at_checked(2).ok_or(Error::Protocol)?;
        let (count, rest) = match prefix {
            "42" | "43" => (0, rest),
            "45" | "46" => {
                let (count, data) = rest.split_once('-').ok_or(Error::Protocol)?;
                let n = count.parse::<usize>().map_err(|_| Error::Protocol)?;
                if !(1..=8).contains(&n) {
                    return Err(Error::Protocol);
                }
                (n, data)
            }
            _ => return Err(Error::Protocol),
        };
        let start = rest.find('[').ok_or(Error::Protocol)?;
        let id = &rest[..start];
        if !id.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Error::Protocol);
        }
        let mut data: Value = serde_json::from_str(&rest[start..]).map_err(|_| Error::Protocol)?;
        let fields = data.as_array_mut().ok_or(Error::Protocol)?;
        let kind = if matches!(prefix, "43" | "46") {
            Kind::Ack(id.parse().map_err(|_| Error::Protocol)?)
        } else {
            let event = fields
                .first()
                .and_then(Value::as_str)
                .ok_or(Error::Protocol)?
                .to_owned();
            data = fields.get_mut(1).map(Value::take).unwrap_or_default();
            Kind::Event(event)
        };
        let packet = Packet {
            kind,
            data,
            attachments: Vec::new(),
            size: text.len(),
        };
        if count == 0 {
            Ok(Some(packet))
        } else {
            self.pending = Some((count, packet));
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn provider_accepts_only_an_unacknowledged_name_and_single_body() {
        assert!(Packet::provider(r#"42["paired",{"session":"test"}]"#).is_ok());
        for bad in [
            r#"4211["paired",{"session":"test"}]"#,
            r#"451-["paired",{"session":"test"}]"#,
            r#"42["paired",{"session":"test"},{}]"#,
            r#"42["expired"]"#,
        ] {
            assert!(matches!(Packet::provider(bad), Err(Error::Protocol)));
        }
    }

    #[test]
    fn attachment_count_and_index_are_checked_per_packet() {
        let mut decoder = Decoder::default();
        for bad in ["46-[]", "459-[]", "43bad[]", "45no", "45", "46", "42{}"] {
            assert!(decoder.push(Message::text(bad)).is_err());
        }
        let head = r#"462-12["success",{"_placeholder":true,"num":1}]"#;
        assert!(decoder.push(Message::text(head)).unwrap().is_none());
        assert!(decoder.push(Message::binary(vec![1])).unwrap().is_none());
        let Some(packet) = decoder.push(Message::binary(vec![2])).unwrap() else {
            panic!("no ack")
        };
        assert!(matches!(packet.kind, Kind::Ack(12)));
        assert_eq!(packet.attachment(&packet.data[1]).unwrap(), &[2]);
        assert!(
            packet
                .attachment(&serde_json::json!({"_placeholder":true,"num":2}))
                .is_err()
        );
        assert!(decoder.push(Message::binary(vec![0])).is_err());
        assert!(decoder.push(Message::text(head)).unwrap().is_none());
        assert!(decoder.push(Message::text(r#"42["leave",{}]"#)).is_err());
    }
}
