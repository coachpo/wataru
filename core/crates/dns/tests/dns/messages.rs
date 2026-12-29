//! 按字段拼出测试报文。

use bytes::{BufMut, Bytes, BytesMut};

pub const A: u16 = 1;
pub const SOA: u16 = 6;
pub const PTR: u16 = 12;
pub const TXT: u16 = 16;
pub const AAAA: u16 = 28;

/// 要求递归的 IN 类查询。
pub fn query(host: &str, kind: u16, id: u16) -> Bytes {
    let mut packet = BytesMut::new();
    for field in [id, 0x0100, 1, 0, 0, 0] {
        packet.put_u16(field);
    }
    for label in host.split('.').filter(|label| !label.is_empty()) {
        packet.put_u8(label.len() as u8);
        packet.put_slice(label.as_bytes());
    }
    packet.put_u8(0);
    packet.put_u16(kind);
    packet.put_u16(1);
    packet.freeze()
}

/// 名称与问题相同的一条记录。
pub fn record(kind: u16, data: &[u8], ttl: u32) -> Vec<u8> {
    let mut record = vec![0xc0, 12];
    record.put_u16(kind);
    record.put_u16(1);
    record.put_u32(ttl);
    record.put_u16(data.len() as u16);
    record.put_slice(data);
    record
}

/// `192.0.2.<last>`，它也是只含此记录的应答的最后一个字节。
pub fn address(last: u8, ttl: u32) -> Vec<u8> {
    record(A, &[192, 0, 2, last], ttl)
}

pub fn response(query: &[u8], flags: u16, answers: &[Vec<u8>], authority: &[Vec<u8>]) -> Bytes {
    let mut packet = BytesMut::from(query);
    packet[2..4].copy_from_slice(&flags.to_be_bytes());
    packet[6..8].copy_from_slice(&(answers.len() as u16).to_be_bytes());
    packet[8..10].copy_from_slice(&(authority.len() as u16).to_be_bytes());
    for record in answers.iter().chain(authority) {
        packet.put_slice(record);
    }
    packet.freeze()
}

/// 附加一条 OPT，声明 UDP 容量和 DO。
pub fn with_opt(packet: &[u8], size: u16, data: &[u8]) -> Bytes {
    let mut packet = BytesMut::from(packet);
    packet[11] = 1;
    packet.put_slice(&[0, 0, 41]);
    packet.put_u16(size);
    packet.put_u32(0x8000);
    packet.put_u16(data.len() as u16);
    packet.put_slice(data);
    packet.freeze()
}
