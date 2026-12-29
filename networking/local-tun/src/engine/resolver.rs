//! 直连域名的解析：直接询问指定的服务器。
//!
//! 绝不交给系统解析器：它可能正由同一组分域 DNS 接管，会把虚拟地址当成结果返回。

use super::{Family, handle::DEADLINE, random};
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UdpSocket},
};
use wataru_base::clock::{Tick, within};
use wataru_dns::{Transport, wire};

/// 单次询问的上限。整轮还要给规则复核和应答交付留出时间。
const TIMEOUT: Duration = Duration::from_secs(2);
const LOOKUP: Duration = DEADLINE.saturating_sub(Duration::from_secs(1));

const A: u16 = 1;
const AAAA: u16 = 28;
const IN: u16 = 1;
const HEADER: usize = 12;

/// 域名在一个地址族里的全部地址。解析失败时没有结果。
///
/// 依次询问各服务器，每个只问一次。只有没得到有效应答时才换下一个：名称不存在和服务器报告的错误都是结论。
/// 应答在 UDP 上放不下时改用 TCP 重问，之后的服务器也用 TCP。
pub async fn lookup(host: &str, family: Family, servers: &[SocketAddr]) -> Option<Vec<IpAddr>> {
    let deadline = Tick::now() + LOOKUP;
    let packet = question(host, if family == Family::V4 { A } else { AAAA });
    let query = wire::parse_query(&packet).expect("自己写出的查询有效");
    let mut use_tcp = false;
    for (index, server) in servers.iter().enumerate() {
        let remaining = servers.len() - index;
        if !use_tcp {
            // UDP 截断时会在同一台服务器上多问一次，之后只用 TCP。
            match within(budget(deadline, remaining + 1)?, ask_udp(*server, &packet)).await.flatten() {
                None => continue,
                Some(reply) if is_truncated(&reply) => use_tcp = true,
                Some(reply) => match validated(reply, &query) {
                    Some(reply) => return wire::addresses(&reply, &query),
                    None => continue,
                },
            }
        }
        let reply = within(budget(deadline, remaining)?, ask_tcp(*server, &packet)).await.flatten();
        if let Some(reply) = reply.and_then(|reply| validated(reply, &query)) {
            return wire::addresses(&reply, &query);
        }
    }
    None
}

/// 尽量给后续每次询问保留 1.5 秒，余量充足时仍能等满 2 秒。时间不足就均分剩余期限。
fn budget(deadline: Tick, attempts: usize) -> Option<Duration> {
    let left = deadline.saturating_since(Tick::now());
    let attempts = u32::try_from(attempts).expect("解析器数量有限");
    let reserved = Duration::from_millis(1500) * (attempts - 1);
    let limit = left.saturating_sub(reserved).max(left / attempts).min(TIMEOUT);
    // within 即使在零期限也会先轮询工作，TCP 可能已经开始连接。
    (!limit.is_zero()).then_some(limit)
}

/// 要求递归的查询，不带 EDNS。事务号随机，其他主机难以伪造应答。
fn question(host: &str, kind: u16) -> Vec<u8> {
    let mut packet = random::<2>().to_vec();
    packet.extend([1, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in host.split('.') {
        packet.push(label.len() as u8);
        packet.extend(label.as_bytes());
    }
    packet.push(0);
    packet.extend(kind.to_be_bytes());
    packet.extend(IN.to_be_bytes());
    packet
}

async fn ask_udp(server: SocketAddr, packet: &[u8]) -> Option<Vec<u8>> {
    let local: IpAddr = if server.is_ipv4() { Ipv4Addr::UNSPECIFIED.into() } else { Ipv6Addr::UNSPECIFIED.into() };
    let socket = UdpSocket::bind((local, 0)).await.ok()?;
    // 连接之后只收得到这个服务器的报文。
    socket.connect(server).await.ok()?;
    socket.send(packet).await.ok()?;
    let mut buffer = vec![0; 65_535];
    loop {
        let size = socket.recv(&mut buffer).await.ok()?;
        if is_bare(&buffer[..size], packet) {
            return None;
        }
        if is_answer(&buffer[..size], packet) {
            buffer.truncate(size);
            return Some(buffer);
        }
    }
}

async fn ask_tcp(server: SocketAddr, packet: &[u8]) -> Option<Vec<u8>> {
    let mut stream = TcpStream::connect(server).await.ok()?;
    let length = (packet.len() as u16).to_be_bytes();
    stream.write_all(&[&length, packet].concat()).await.ok()?;
    loop {
        let mut reply = vec![0; stream.read_u16().await.ok()?.into()];
        stream.read_exact(&mut reply).await.ok()?;
        if is_bare(&reply, packet) {
            return None;
        }
        if is_answer(&reply, packet) {
            return Some(reply);
        }
    }
}

/// 事务号和问题是否都与查询一致。不一致的报文与这次查询无关，继续等待。
fn is_answer(reply: &[u8], query: &[u8]) -> bool {
    reply.len() >= query.len()
        && reply[..2] == query[..2]
        && reply[HEADER..query.len()].eq_ignore_ascii_case(&query[HEADER..])
}

/// 对这次查询的应答，却没有附上问题。服务器已经不会再回答，换下一个，不必等满期限。
fn is_bare(reply: &[u8], query: &[u8]) -> bool {
    reply.len() >= HEADER && reply[..2] == query[..2] && reply[2] & 0x80 != 0 && reply[4..6] == [0, 0]
}

fn is_truncated(reply: &[u8]) -> bool {
    reply[2] & 2 != 0
}

/// 记录完整的应答，不含末尾多余的字节。放不下而截断的，只在 TCP 上才接受。
fn validated(mut reply: Vec<u8>, query: &wire::Query) -> Option<Vec<u8>> {
    reply.truncate(wire::records_end(&reply)?);
    wire::inspect_response(reply.into(), query, Transport::Tcp).ok().map(|reply| reply.packet.into())
}
