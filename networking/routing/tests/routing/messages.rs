//! DNS 报文。

pub const A: u16 = 1;
pub const PTR: u16 = 12;
pub const AAAA: u16 = 28;

/// 要求递归的 IN 类查询。
pub fn query(host: &str, kind: u16, id: u16) -> Vec<u8> {
    let mut packet: Vec<u8> = [id, 0x0100, 1, 0, 0, 0].iter().flat_map(|field| field.to_be_bytes()).collect();
    for label in host.split('.').filter(|label| !label.is_empty()) {
        packet.push(label.len() as u8);
        packet.extend(label.as_bytes());
    }
    packet.push(0);
    packet.extend(kind.to_be_bytes());
    packet.extend(1u16.to_be_bytes());
    packet
}

/// 含一条地址记录的应答，地址以 `last` 结尾，TTL 为 60 秒。
pub fn answer(query: &[u8], last: u8) -> Vec<u8> {
    let kind = u16::from_be_bytes([query[query.len() - 4], query[query.len() - 3]]);
    let address =
        if kind == AAAA { [&[0x20, 1, 0x0d, 0xb8][..], &[0; 11], &[last]].concat() } else { vec![192, 0, 2, last] };
    let mut packet = query.to_vec();
    packet[2..4].copy_from_slice(&[0x81, 0x80]);
    packet[7] = 1;
    packet.extend([0xc0, 12]);
    packet.extend(kind.to_be_bytes());
    packet.extend([0, 1, 0, 0, 0, 60]);
    packet.extend((address.len() as u16).to_be_bytes());
    packet.extend(address);
    packet
}
