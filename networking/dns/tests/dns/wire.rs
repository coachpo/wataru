//! 报文的接受、拒绝与截断。

use crate::messages::{A, TXT, query, record, response, with_opt};
use bytes::Bytes;
use twinferry_base::Fault;
use twinferry_dns::{
    Question, Transport,
    wire::{Edns, Query, Reply, inspect_response, parse_query},
};

/// 每行依次为说明、查询和解析结果。
///
/// 夹具只含字符串数组，既是 JSON，也是合法的 Rust 表达式，不必为读取它引入依赖。
const QUERIES: &[[&str; 3]] = &include!("queries.json");
/// 每行依次为说明、传输、查询、应答、交给请求者的报文（`=` 为原样），以及有效秒数和各记录 TTL 的位置与初值。
const RESPONSES: &[[&str; 6]] = &include!("responses.json");

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len()).step_by(2).map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap()).collect()
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn transport(name: &str) -> Transport {
    if name == "tcp" { Transport::Tcp } else { Transport::Udp }
}

/// 所有拒绝都是同一个错误，不标注阶段。
fn refused(fault: Fault) -> String {
    assert_eq!((fault.to_string().as_str(), &fault.stage), ("DNS 报文无效或与查询不匹配", &None));
    fault.code().to_owned()
}

#[test]
fn only_unambiguous_standard_queries_are_accepted() {
    for [name, packet, expected] in QUERIES {
        let result = parse_query(&unhex(packet)).map_or_else(refused, |query| {
            let Query { id, question: Question { host, ip }, kind, class, edns, cacheable } = query;
            let ip = ip.unwrap_or("-".into());
            let edns =
                edns.map_or("-".into(), |Edns { size, dnssec }| format!("{size}{}", ["", "+DO"][dnssec as usize]));
            format!("{id} {host} {ip} {kind} {class} {edns} {cacheable}")
        });
        assert_eq!(result, *expected, "{name}");
    }
}

#[test]
fn replies_must_match_the_query_and_fit_the_requester() {
    for [name, via, source, packet, delivered, lifetime] in RESPONSES {
        let source = parse_query(&unhex(source)).unwrap();
        let packet = Bytes::from(unhex(packet));
        let (result, reuse) = match inspect_response(packet.clone(), &source, transport(via)) {
            Ok(Reply { packet: result, reuse }) => (if result == packet { "=".into() } else { hex(&result) }, reuse),
            Err(fault) => (refused(fault), None),
        };
        let reuse = reuse.map_or("-".into(), |reuse| {
            let offsets = reuse.offsets.iter().map(|(at, ttl)| format!(" {at}:{ttl}")).collect::<String>();
            format!("{}{offsets}", reuse.ttl)
        });
        assert_eq!((result.as_str(), reuse.as_str()), (*delivered, *lifetime), "{name}");
    }
}

#[test]
fn sizes_are_limited_by_the_length_prefix_and_by_datagrams() {
    let plain = query("target.test", A, 1);
    // 末尾补足数据，使报文恰为指定长度。
    let sized = |size: usize| response(&plain, 0x8180, &[record(TXT, &vec![7; size - plain.len() - 12], 60)], &[]);
    let edns = |size: usize| with_opt(&plain, 65535, &vec![7; size - plain.len() - 11]);
    assert!(parse_query(&edns(65535)).is_ok());
    refused(parse_query(&edns(65536)).unwrap_err());

    let source = parse_query(&edns(100)).unwrap();
    let inspect = |packet: Bytes, transport| inspect_response(packet, &source, transport);
    assert_eq!(inspect(sized(65535), Transport::Tcp).unwrap().packet, sized(65535));
    refused(inspect(sized(65536), Transport::Tcp).unwrap_err());
    assert_eq!(inspect(sized(65507), Transport::Udp).unwrap().packet, sized(65507));
    // 声明的容量更大也不能超过单个 UDP 数据报；过大的 OPT 换成最小的一条。
    let minimal = with_opt(&response(&plain, 0x8380, &[], &[]), 512, &[]);
    for oversize in
        [sized(65508), with_opt(&response(&plain, 0x8180, &[], &[]), 1232, &vec![7; 65508 - plain.len() - 11])]
    {
        assert_eq!(inspect(oversize, Transport::Udp).unwrap().packet, minimal);
    }
}

/// 在每个位置截断或改写有效报文，结果只能是拒绝，或者仍然满足对调用方的保证。
#[test]
fn damaged_messages_never_escape_the_checks() {
    const VALUES: [u8; 9] = [0, 1, 12, 0x3f, 0x40, 0x7f, 0x80, 0xc0, 0xff];
    for [name, packet, expected] in QUERIES {
        let packet = unhex(packet);
        for at in 0..packet.len() {
            if !expected.starts_with("ERR") {
                assert!(parse_query(&packet[..at]).is_err(), "{name} 截断到 {at}");
            }
            for value in VALUES {
                let mut damaged = packet.clone();
                damaged[at] = value;
                let _ = parse_query(&damaged);
            }
        }
    }
    for [name, _, source, packet, delivered, _] in RESPONSES {
        let source = parse_query(&unhex(source)).unwrap();
        let limit = source.edns.map_or(512, |edns| edns.size as usize);
        let packet = unhex(packet);
        for at in 0..packet.len() {
            let truncated = packet[2] & 2 != 0;
            if !delivered.starts_with("ERR") && !truncated {
                let cut = Bytes::copy_from_slice(&packet[..at]);
                assert!(inspect_response(cut, &source, Transport::Tcp).is_err(), "{name} 截断到 {at}");
            }
            for value in VALUES {
                let mut damaged = packet.clone();
                damaged[at] = value;
                let Ok(reply) = inspect_response(damaged.into(), &source, Transport::Udp) else { continue };
                assert!(reply.packet.len() <= limit, "{name} 改写 {at}");
                if let Some(reuse) = reply.reuse {
                    assert!(
                        reuse.ttl > 0
                            && reuse.offsets.iter().all(|&(at, ttl)| at + 4 <= packet.len() && ttl >= reuse.ttl)
                    );
                }
            }
        }
    }
}
