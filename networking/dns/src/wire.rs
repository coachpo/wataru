//! DNS 报文的校验与截断。
//!
//! 只取得问题、记录边界和 TTL 的位置，不解释其余内容。边界不能确定、与查询不符或带有多余字节的报文
//! 一律拒绝，不能交给策略、缓存或请求者。

use bytes::{Bytes, BytesMut};
use std::net::{IpAddr, Ipv4Addr};
use twinferry_base::{
    Fault, Result,
    addr::{ipv6_text, is_ipv4},
};

const IN: u16 = 1;

const A: u16 = 1;
const CNAME: u16 = 5;
const SOA: u16 = 6;
const PTR: u16 = 12;
const AAAA: u16 = 28;
const OPT: u16 = 41;
const ANY: u16 = 255;

/// 三个记录区的次序，与首部中的计数一致。
const ANSWER: usize = 0;
const AUTHORITY: usize = 1;
const ADDITIONAL: usize = 2;

/// 首部的长度，也是唯一问题的起点。
const HEADER: usize = 12;
/// 应答方向的标志位。
const RESPONSE: u16 = 0x8000;
/// 应答已被截断。
const TRUNCATED: u16 = 0x0200;
/// 没有 EDNS 声明时的 UDP 容量，声明更小时也按此计算。
const UDP_SIZE: u16 = 512;
/// IPv4 上单个 UDP 数据报的载荷上限。
const UDP_MAX: usize = 65507;

/// 请求者使用的传输。只有 UDP 应答受容量限制。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Transport {
    Udp,
    Tcp,
}

/// 被查询的目标，供策略判定。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    /// 小写域名，不带末尾的点；根域为 `.`。
    pub host: String,
    /// 完整的反向问题所指的地址。
    pub ip: Option<String>,
}

/// 已校验的查询。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Query {
    pub id: u16,
    pub question: Question,
    pub kind: u16,
    pub class: u16,
    pub edns: Option<Edns>,
    /// 带附加记录的查询不复用应答：OPT 的 TTL 位置另有含义，签名也不能改写。
    pub cacheable: bool,
}

impl Query {
    /// 请求者经 UDP 能接收的最大应答。
    fn capacity(&self) -> usize {
        usize::from(self.edns.map_or(UDP_SIZE, |edns| edns.size)).min(UDP_MAX)
    }
}

/// 查询中的 EDNS 声明。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Edns {
    /// 请求者能接收的 UDP 载荷，至少为 512。
    pub size: u16,
    /// 请求 DNSSEC 记录（DO 位）。
    pub dnssec: bool,
}

/// 通过校验的应答。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    /// 交给请求者的报文：原样，或因超出 UDP 容量而截断。
    pub packet: Bytes,
    /// 不能复用时为空。
    pub reuse: Option<Reuse>,
}

/// 整包可以复用的条件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reuse {
    /// 有效秒数，不为零。
    pub ttl: u32,
    /// 每条记录 TTL 在报文中的位置和初值。初值都不小于 `ttl`。
    pub offsets: Vec<(usize, u32)>,
}

/// 解析一条标准查询。无效时返回 `ERR_DNS_PACKET`。
pub fn parse_query(packet: &[u8]) -> Result<Query> {
    query(packet).ok_or_else(invalid)
}

/// 校验应答的事务、问题和全部记录，并按请求者的传输决定是否截断。无效时返回 `ERR_DNS_PACKET`。
pub fn inspect_response(packet: Bytes, query: &Query, transport: Transport) -> Result<Reply> {
    reply(packet, query, transport).ok_or_else(invalid)
}

/// 应答里最后一条记录的末尾。有的服务器在这之后还附带多余的字节。
pub fn records_end(packet: &[u8]) -> Option<usize> {
    let mut at = head(packet, RESPONSE)?.end;
    for count in [6, 8, 10] {
        for _ in 0..u16_at(packet, count)? {
            at = record(packet, at)?.end;
        }
    }
    Some(at)
}

/// 已校验的应答里，答案段中所查类型的全部地址。不核对各条记录的名称：别名由服务器展开。
///
/// 只有别名而没有地址时为空列表。名称不存在、没有相关记录和其他错误没有结果。
pub fn addresses(packet: &[u8], query: &Query) -> Option<Vec<IpAddr>> {
    let head = head(packet, RESPONSE)?;
    check(head.flags & 15 == 0)?;
    let (mut found, mut known, mut at) = (Vec::new(), false, head.end);
    for _ in 0..u16_at(packet, 6)? {
        let record = record(packet, at)?;
        at = record.end;
        if record.class != IN {
            continue;
        }
        known |= record.kind == query.kind || record.kind == CNAME;
        if record.kind == query.kind {
            found.push(match packet[record.data..record.end] {
                [a, b, c, d] => Ipv4Addr::new(a, b, c, d).into(),
                ref data => <[u8; 16]>::try_from(data).ok()?.into(),
            });
        }
    }
    known.then_some(found)
}

fn invalid() -> Fault {
    Fault::new("ERR_DNS_PACKET", "DNS 报文无效或与查询不匹配")
}

/// 以下解析函数用 `None` 表示报文无效。
fn check(valid: bool) -> Option<()> {
    valid.then_some(())
}

fn u16_at(packet: &[u8], at: usize) -> Option<u16> {
    packet.get(at..)?.first_chunk().copied().map(u16::from_be_bytes)
}

fn u32_at(packet: &[u8], at: usize) -> Option<u32> {
    packet.get(at..)?.first_chunk().copied().map(u32::from_be_bytes)
}

/// 名称之后的位置。只确定边界，不沿指针展开；指针只能指向名称之前的内容。
fn name_end(packet: &[u8], start: usize) -> Option<usize> {
    let mut at = start;
    loop {
        let size = usize::from(*packet.get(at)?);
        at += 1;
        if size == 0 {
            return Some(at);
        }
        if size >= 0xc0 {
            let pointer = (size & 0x3f) << 8 | usize::from(*packet.get(at)?);
            return (HEADER..start).contains(&pointer).then_some(at + 1);
        }
        at += size;
        // 标签至多 63 字节，整个名称连同末尾的零至多 255 字节。
        check(size <= 63 && at - start < 255)?;
    }
}

/// 首部与唯一的问题。
struct Head {
    id: u16,
    flags: u16,
    host: String,
    kind: u16,
    class: u16,
    end: usize,
}

fn head(packet: &[u8], direction: u16) -> Option<Head> {
    let flags = u16_at(packet, 2)?;
    // 最高五位是方向和操作码，只接受标准查询。
    check(packet.len() <= 65535 && flags & 0xf800 == direction && u16_at(packet, 4)? == 1)?;
    let end = name_end(packet, HEADER)?;
    let mut host = String::new();
    // 问题之前没有可以引用的名称，`name_end` 不会放行指针，这里只有标签。
    let mut rest = &packet[HEADER..end - 1];
    while let [size, tail @ ..] = rest {
        let (label, next) = tail.split_at(usize::from(*size));
        // 标签内的点等字符会让拼出的域名有歧义，不能据此判定策略。
        check(label.iter().all(|byte| byte.is_ascii_alphanumeric() || b"_*-".contains(byte)))?;
        if !host.is_empty() {
            host.push('.');
        }
        host.extend(label.iter().map(|byte| char::from(byte.to_ascii_lowercase())));
        rest = next;
    }
    if host.is_empty() {
        host.push('.');
    }
    let (kind, class) = (u16_at(packet, end)?, u16_at(packet, end + 2)?);
    Some(Head { id: u16_at(packet, 0)?, flags, host, kind, class, end: end + 4 })
}

/// 只还原完整的反向域名。`0.0.10.in-addr.arpa` 之类的区域不对应单个目标。
fn reverse_ip(host: &str) -> Option<String> {
    let reversed = |labels: &str, separator| labels.rsplit('.').collect::<Vec<_>>().join(separator);
    if let Some(labels) = host.strip_suffix(".in-addr.arpa") {
        return Some(reversed(labels, ".")).filter(|address| is_ipv4(address));
    }
    let labels = host.strip_suffix(".ip6.arpa")?;
    check(labels.len() == 63 && labels.split('.').all(|label| label.len() == 1))?;
    let address = u128::from_str_radix(&reversed(labels, ""), 16).ok()?;
    Some(ipv6_text(address.into()))
}

struct Record {
    kind: u16,
    class: u16,
    ttl_at: usize,
    ttl: u32,
    data: usize,
    end: usize,
}

fn record(packet: &[u8], start: usize) -> Option<Record> {
    let at = name_end(packet, start)?;
    let (kind, class) = (u16_at(packet, at)?, u16_at(packet, at + 2)?);
    let size = usize::from(u16_at(packet, at + 8)?);
    let data = at + 10;
    check(match (class, kind) {
        (IN, A) => size == 4,
        (IN, AAAA) => size == 16,
        _ => true,
    })?;
    check(data + size <= packet.len())?;
    Some(Record { kind, class, ttl_at: at + 4, ttl: u32_at(packet, at + 4)?, data, end: data + size })
}

fn query(packet: &[u8]) -> Option<Query> {
    let head = head(packet, 0)?;
    check(head.flags & TRUNCATED == 0 && u16_at(packet, 6)? == 0 && u16_at(packet, 8)? == 0)?;
    let additional = u16_at(packet, 10)?;
    let mut edns = None;
    let mut at = head.end;
    for _ in 0..additional {
        let record = record(packet, at)?;
        if record.kind == OPT {
            check(edns.is_none() && packet[at] == 0)?;
            edns = Some(Edns { size: record.class.max(UDP_SIZE), dnssec: record.ttl & 0x8000 != 0 });
        }
        at = record.end;
    }
    check(at == packet.len())?;
    let ip = if head.kind == PTR { reverse_ip(&head.host) } else { None };
    Some(Query {
        id: head.id,
        question: Question { host: head.host, ip },
        kind: head.kind,
        class: head.class,
        edns,
        cacheable: additional == 0,
    })
}

fn reply(packet: Bytes, query: &Query, transport: Transport) -> Option<Reply> {
    let head = head(&packet, RESPONSE)?;
    check((head.id, head.kind, head.class, &head.host) == (query.id, query.kind, query.class, &query.question.host))?;
    let oversize = transport == Transport::Udp && packet.len() > query.capacity();
    if head.flags & TRUNCATED != 0 {
        let packet = if oversize { truncated(&packet, &head, query, None) } else { packet };
        return Some(Reply { packet, reuse: None });
    }

    let counts = [u16_at(&packet, 6)?, u16_at(&packet, 8)?, u16_at(&packet, 10)?];
    let mut offsets = Vec::new();
    let (mut answered, mut negative, mut opt) = (false, false, None);
    let mut at = head.end;
    for (section, count) in counts.into_iter().enumerate() {
        for _ in 0..count {
            let record = record(&packet, at)?;
            // RFC 2181：最高位为 1 的 TTL 视为零。
            let mut ttl = if record.ttl > i32::MAX as u32 { 0 } else { record.ttl };
            match (section, record.kind) {
                (ADDITIONAL, OPT) => {
                    check(opt.is_none() && packet[at] == 0)?;
                    opt = Some(&packet[at..record.end]);
                }
                (_, OPT) => return None,
                (AUTHORITY, SOA) => {
                    // RFC 2308：负缓存不得超过 SOA 自身的 TTL 和 MINIMUM 中的较小值。
                    check(name_end(&packet, name_end(&packet, record.data)?)? + 20 == record.end)?;
                    ttl = ttl.min(u32_at(&packet, record.end - 4)?);
                    negative = true;
                }
                (ANSWER, kind) => answered |= kind == query.kind || query.kind == ANY,
                _ => {}
            }
            offsets.push((record.ttl_at, ttl));
            at = record.end;
        }
    }
    check(at == packet.len())?;
    if oversize {
        return Some(Reply { packet: truncated(&packet, &head, query, opt), reuse: None });
    }

    let shortest = offsets.iter().map(|&(_, ttl)| ttl).min().unwrap_or(u32::MAX);
    let ttl = match head.flags & 15 {
        // 没有所查类型的记录（NOERROR）或名称不存在（NXDOMAIN）时，由 SOA 给出否定结论的期限。
        0 if answered || negative => shortest,
        3 if negative => shortest,
        // SERVFAIL 和 REFUSED 只保留一秒，避免连续重查。
        2 | 5 => shortest.min(1),
        _ => 0,
    };
    let reusable = query.cacheable && counts[ADDITIONAL] == 0 && ttl > 0;
    Some(Reply { packet, reuse: reusable.then_some(Reuse { ttl, offsets }) })
}

/// 出口经 TCP 查询，得到的应答可能超过请求者的 UDP 容量。不输出半条记录，只交还问题和截断标志，
/// 由请求者决定是否改用 TCP 重查。
fn truncated(packet: &[u8], head: &Head, query: &Query, opt: Option<&[u8]>) -> Bytes {
    let mut reply = BytesMut::from(&packet[..head.end]);
    reply[2..4].copy_from_slice(&(head.flags | TRUNCATED).to_be_bytes());
    reply[6..HEADER].fill(0);
    if let Some(edns) = query.edns {
        reply[11] = 1;
        // 没有可用的 OPT 时补一条最小的，只声明 512 字节并保留 DO 位。
        let minimal = [0, 0, 41, 2, 0, 0, 0, if edns.dnssec { 0x80 } else { 0 }, 0, 0, 0];
        let opt = opt.filter(|opt| reply.len() + opt.len() <= query.capacity());
        reply.extend_from_slice(opt.unwrap_or(&minimal));
    }
    reply.freeze()
}
