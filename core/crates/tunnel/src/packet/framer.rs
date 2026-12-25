//! 长度前缀流的边界与报文校验。

use super::protocol;
use bytes::{Buf, Bytes, BytesMut};
use twinferry_base::Result;

const PREFIX: usize = 2;
/// IPv6 非 jumbo 的 UDP 载荷上限。IPv4 还受 IP 首部限制，由发送方按实际地址族检查。
const MAX_UDP: usize = 65535 - 8;

/// 输入可以任意切分、合并，只交付完整且校验过的报文。
pub struct Framer {
    ip: bool,
    limit: usize,
    pending: BytesMut,
}

impl Framer {
    pub fn udp() -> Self {
        Self { ip: false, limit: MAX_UDP, pending: BytesMut::new() }
    }

    pub fn ip(mtu: u16) -> Self {
        Self { ip: true, limit: mtu.into(), pending: BytesMut::new() }
    }

    /// 收下一段输入，返回其中已完整的部分，仍带长度前缀。没有完整报文时为空。
    pub fn accept(&mut self, mut chunk: Bytes) -> Result<Bytes> {
        if self.pending.is_empty() {
            let ready = self.scan(&chunk)?;
            let ready = chunk.split_to(ready);
            self.pending.extend_from_slice(&chunk);
            return Ok(ready);
        }
        self.pending.extend_from_slice(&chunk);
        let ready = self.scan(&self.pending)?;
        Ok(self.pending.split_to(ready).freeze())
    }

    /// 输入结束时不能留有半个报文。
    pub fn finish(&self) -> Result<()> {
        if self.pending.is_empty() { Ok(()) } else { Err(protocol("数据报被截断")) }
    }

    /// 已完整的字节数。长度字段到齐就检查，不等待报文内容。
    fn scan(&self, input: &[u8]) -> Result<usize> {
        let mut end = 0;
        while let Some((prefix, rest)) = input[end..].split_first_chunk::<PREFIX>() {
            let size = usize::from(u16::from_be_bytes(*prefix));
            if size > self.limit || self.ip && size < 20 {
                return Err(protocol(format!("数据报长度非法: {size}")));
            }
            let Some(packet) = rest.get(..size) else { break };
            if self.ip && !well_formed(packet) {
                return Err(protocol("IP 版本、首部或包长错误"));
            }
            end += PREFIX + size;
        }
        Ok(end)
    }
}

fn well_formed(packet: &[u8]) -> bool {
    let length = |at: usize| usize::from(u16::from_be_bytes([packet[at], packet[at + 1]]));
    match packet[0] >> 4 {
        4 => {
            let header = usize::from(packet[0] & 15) * 4;
            (20..=packet.len()).contains(&header) && length(2) == packet.len()
        }
        6 => packet.len() >= 40 && length(4) + 40 == packet.len(),
        _ => false,
    }
}

/// 依次取出一段完整报文流中的各个载荷。
pub fn payloads(mut batch: Bytes) -> impl Iterator<Item = Bytes> {
    std::iter::from_fn(move || {
        let size = (!batch.is_empty()).then(|| batch.get_u16())?;
        Some(batch.split_to(size.into()))
    })
}

/// 一段完整报文流中的载荷字节数。
pub fn payload_length(batch: &Bytes) -> usize {
    payloads(batch.clone()).map(|payload| payload.len()).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn framed(packet: &[u8]) -> Vec<u8> {
        [&(packet.len() as u16).to_be_bytes()[..], packet].concat()
    }

    fn ipv4(length: usize) -> Vec<u8> {
        let mut packet = vec![0; length];
        packet[0] = 0x45;
        packet[2..4].copy_from_slice(&(length as u16).to_be_bytes());
        packet
    }

    fn ipv6(length: usize) -> Vec<u8> {
        let mut packet = vec![0; length];
        packet[0] = 0x60;
        packet[4..6].copy_from_slice(&((length - 40) as u16).to_be_bytes());
        packet
    }

    fn split(framer: &mut Framer, input: &[u8], step: usize) -> Result<Vec<Vec<u8>>> {
        let mut found = Vec::new();
        for part in input.chunks(step) {
            found.extend(payloads(framer.accept(Bytes::copy_from_slice(part))?).map(|packet| packet.to_vec()));
        }
        framer.finish()?;
        Ok(found)
    }

    #[test]
    fn boundaries_survive_any_split() {
        let datagrams = [vec![], vec![1], vec![2; 1200], vec![3; MAX_UDP]];
        let input = datagrams.iter().flat_map(|datagram| framed(datagram)).collect::<Vec<_>>();
        for step in [1, 2, 3, 1201, 16_381, input.len()] {
            assert_eq!(split(&mut Framer::udp(), &input, step).unwrap(), datagrams);
        }
        let packets = [ipv4(20), ipv6(40), ipv4(1280), ipv6(1280)];
        let input = packets.iter().flat_map(|packet| framed(packet)).collect::<Vec<_>>();
        for step in [1, 41, input.len()] {
            assert_eq!(split(&mut Framer::ip(1280), &input, step).unwrap(), packets);
        }
    }

    #[test]
    fn invalid_packets_are_refused_before_delivery() {
        let mut wrong_length = ipv4(60);
        wrong_length[3] = 61;
        let mut short_header = ipv4(60);
        short_header[0] = 0x44;
        let mut long_header = ipv4(20);
        long_header[0] = 0x46;
        for packet in [wrong_length, short_header, long_header, ipv6(60)[..50].to_vec(), vec![0x50; 40], ipv4(1281)] {
            let input = [framed(&ipv4(20)), framed(&packet)].concat();
            for step in [1, input.len()] {
                assert!(split(&mut Framer::ip(1280), &input, step).is_err());
            }
        }
        // 只凭长度字段就能拒绝。
        assert!(Framer::ip(1280).accept(Bytes::from_static(&[0, 19])).is_err());
        assert!(Framer::udp().accept(Bytes::from_static(&[0xff, 0xf8])).is_err());
    }

    #[test]
    fn a_partial_packet_is_a_truncation() {
        let mut framer = Framer::udp();
        assert_eq!(framer.accept(Bytes::from_static(&[0, 3, 1, 2])).unwrap(), "");
        assert_eq!(framer.finish().unwrap_err().to_string(), "数据报被截断");
        assert_eq!(framer.accept(Bytes::from_static(&[3])).unwrap(), &[0, 3, 1, 2, 3][..]);
        framer.finish().unwrap();
    }
}
