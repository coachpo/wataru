//! Mihomo MRS v1 (rules/provider/mrs_reader.go and component/{trie,cidr}).
//! The header count predates de-duplication, wildcard expansion and IP merging.
//! Bound the decoded structures independently, never allocate by that count.

use crate::{MAX_RULES, MAX_SOURCE};
use std::collections::BTreeMap;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use zstd::stream::read::Decoder;

type Result<T> = std::result::Result<T, &'static str>;
const INVALID: &str = "MRS 数据结构无效或不完整";
const LIMIT: &str = "MRS 解压数据或展开规则超过限制";
const COMPRESSION: &str = "MRS 压缩数据无效或窗口过大";

pub(crate) fn decode(bytes: &[u8], behavior: &str) -> Result<Vec<String>> {
    let kind = match behavior {
        "domain" => 0,
        "ipcidr" => 1,
        _ => return Err("MRS 仅支持 domain 或 ipcidr"),
    };
    if bytes.len() > MAX_SOURCE {
        return Err(LIMIT);
    }
    let mut decoder = Decoder::with_buffer(bytes)
        .map_err(|_| COMPRESSION)?
        .single_frame();
    decoder.window_log_max(23).map_err(|_| COMPRESSION)?;
    let mut raw = Vec::new();
    decoder
        .by_ref()
        .take(MAX_SOURCE as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(|_| COMPRESSION)?;
    if raw.len() > MAX_SOURCE {
        return Err(LIMIT);
    }
    if !decoder.finish().is_empty() {
        return Err(INVALID);
    }

    let mut data = raw.as_slice();
    if read::<4>(&mut data)? != *b"MRS\x01" {
        return Err("无法识别的 MRS 标头或版本");
    }
    if read::<1>(&mut data)? != [kind] {
        return Err("MRS 与所选规则集类型不匹配");
    }
    let count = size(&mut data)?;
    if !(1..=MAX_RULES).contains(&count) {
        return Err("MRS 标头规则数为空或超过限制");
    }
    section(&mut data, 1)?; // Reserved extension bytes, not a second ruleset.
    if read::<1>(&mut data)? != [1] {
        return Err("不支持的 MRS 数据版本");
    }
    let rules = if kind == 0 {
        domains(&mut data)?
    } else {
        ranges(&mut data)?
    };
    if !data.is_empty() || rules.is_empty() {
        return Err(INVALID);
    }
    Ok(rules)
}

fn read<const N: usize>(data: &mut &[u8]) -> Result<[u8; N]> {
    let (value, tail) = data.split_first_chunk().ok_or(INVALID)?;
    *data = tail;
    Ok(*value)
}

fn size(data: &mut &[u8]) -> Result<usize> {
    usize::try_from(i64::from_be_bytes(read(data)?)).map_err(|_| INVALID)
}

fn section<'a>(data: &mut &'a [u8], width: usize) -> Result<&'a [u8]> {
    let len = size(data)?.checked_mul(width).ok_or(INVALID)?;
    let (value, tail) = data.split_at_checked(len).ok_or(INVALID)?;
    *data = tail;
    Ok(value)
}

// Each word is big-endian on disk; within it the low bit comes first.
fn bit(words: &[u8], index: usize) -> bool {
    words[(index / 8) ^ 7] & (1 << (index % 8)) != 0
}

fn valid_bitmap(words: &[u8], bits: usize) -> bool {
    words.len() == bits.div_ceil(64) * 8 && (bits..words.len() * 8).all(|i| !bit(words, i))
}

fn domains(data: &mut &[u8]) -> Result<Vec<String>> {
    let terminals = section(data, 8)?;
    let structure = section(data, 8)?;
    let labels = section(data, 1)?;
    let nodes = labels.len() + 1;
    if labels.is_empty()
        || !valid_bitmap(terminals, nodes)
        || !valid_bitmap(structure, nodes + labels.len())
        || bit(terminals, 0)
    {
        return Err(INVALID);
    }

    // Breadth-first unary degrees: one zero per child, one terminator per
    // node. Keep only parent indices so neither recursion nor a copy of every
    // prefix is needed for an untrusted, potentially very deep trie.
    let mut parents = Vec::with_capacity(nodes);
    parents.push(0u32);
    let mut keys = BTreeMap::<String, u8>::new();
    let mut expanded = 0;
    for node in 0..nodes {
        if node >= parents.len() {
            return Err(INVALID);
        }
        let first = parents.len();
        while !bit(structure, node + parents.len() - 1) {
            let next = parents.len();
            if next == nodes || (next > first && labels[next - 2] >= labels[next - 1]) {
                return Err(INVALID);
            }
            parents.push(node as u32);
        }
        if !bit(terminals, node) {
            if parents.len() == first {
                return Err(INVALID);
            }
            continue;
        }

        // Keys were reversed by Unicode scalar, not by UTF-8 byte.
        let mut path = Vec::new();
        let mut at = node;
        while at != 0 {
            if path.len() == 512 {
                return Err(LIMIT);
            }
            path.push(labels[at - 1]);
            at = parents[at] as usize;
        }
        expanded += path.len();
        if expanded > 2 * MAX_SOURCE {
            return Err(LIMIT);
        }
        path.reverse();
        let reversed = std::str::from_utf8(&path).map_err(|_| INVALID)?;
        let pattern: String = reversed.chars().rev().collect();
        let (base, flag) = match pattern.strip_prefix("+.") {
            Some(suffix) => (suffix.to_owned(), 2),
            None => (pattern, 1),
        };
        if base.is_empty() || base.starts_with('.') || base.contains('+') || base.trim() != base {
            return Err(INVALID);
        }
        *keys.entry(base).or_default() |= flag;
        if keys.len() > MAX_RULES {
            return Err(LIMIT);
        }
    }

    // A standalone internal "+." edge excludes the apex. It means "+."
    // in the text format only if the exact key is also present.
    let mut output: Vec<_> = keys
        .into_iter()
        .map(|(key, flag)| match flag {
            1 => key,
            2 => format!(".{key}"),
            _ => format!("+.{key}"),
        })
        .collect();
    output.sort_unstable();
    Ok(output)
}

fn ranges(data: &mut &[u8]) -> Result<Vec<String>> {
    let bytes = section(data, 32)?;
    if bytes.len() / 32 > MAX_RULES {
        return Err(LIMIT);
    }
    let mut output = Vec::new();
    let mut previous = None;
    for pair in bytes.as_chunks::<32>().0 {
        let mut interval = pair.as_slice();
        let start = IpAddr::V6(Ipv6Addr::from(read::<16>(&mut interval)?)).to_canonical();
        let end = IpAddr::V6(Ipv6Addr::from(read::<16>(&mut interval)?)).to_canonical();
        if start > end || previous.is_some_and(|last| start <= last) {
            return Err(INVALID);
        }
        previous = Some(end);
        let (mut low, high, width) = match (start, end) {
            (IpAddr::V4(a), IpAddr::V4(b)) => (u32::from(a) as u128, u32::from(b) as u128, 32),
            (IpAddr::V6(a), IpAddr::V6(b)) => (u128::from(a), u128::from(b), 128),
            _ => return Err(INVALID),
        };

        // Take the largest aligned block inside the remaining inclusive
        // range. Both the full IPv6 space and a block ending at MAX need
        // to terminate without wrapping to zero.
        while low <= high {
            if output.len() == MAX_RULES {
                return Err(LIMIT);
            }
            let capacity = (high - low).checked_add(1).map_or(128, u128::ilog2);
            let host = low.trailing_zeros().min(capacity).min(width);
            let prefix = width - host;
            let block = if width == 32 {
                format!("{}/{prefix}", Ipv4Addr::from(low as u32))
            } else {
                format!("{}/{prefix}", Ipv6Addr::from(low))
            };
            output.push(block);
            let Some(next) = 1u128.checked_shl(host).and_then(|n| low.checked_add(n)) else {
                break;
            };
            low = next;
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};

    // Synthetic inputs encoded by Mihomo v1.19.36 convert-ruleset. The domain
    // input repeats apex.example; the addresses include adjacent prefixes.
    // The expected strings are the converter's independent MRS-to-text dump.
    const DOMAIN: &str = concat!(
        "KLUv/QQAfQQApAdNUlMBAAkCCSAAAAABAoCwAAMFVShaq1UAAaqtqqt1VQBYZXTobGVzr3BuZZVt",
        "LnTmYWUutXhsZYtlcGMuLm1p5Whvcnh5YXatdG1hZWx4cpBvZXRwbmVl5GJkc2Fvc74uLi5iLosr",
        "Kip1Ki5zLmUuYWMraXZyZXMuKggAYA44gmtEJzYgT00CLOSSOS2z3Uhz",
    );
    const IPCIDR: &str = concat!(
        "KLUv/QQA1QEAxAFNUlMBAQAJAAADAAD//8sAcQYgAQ24AQ/8AP3/DAA4GcAAVTDObObZLMA6k4Sd",
        "xAC5NAmqDMbg4AAX0nQ=",
    );

    #[test]
    fn matches_the_upstream_dump_for_both_mrs_behaviors() {
        assert_eq!(
            decode(&STANDARD.decode(DOMAIN).unwrap(), "domain").unwrap(),
            [
                "*.service.*.demo.example",
                "*.star.example",
                "+.both.example",
                ".subonly.example",
                "a.*.service.test",
                "apex.example",
                "example.net",
                "例子.测试",
            ]
        );
        assert_eq!(
            decode(&STANDARD.decode(IPCIDR).unwrap(), "ipcidr").unwrap(),
            [
                "203.0.113.1/32",
                "203.0.113.2/31",
                "203.0.113.4/31",
                "203.0.113.6/32",
                "2001:db8::1/128",
                "2001:db8::2/127",
                "2001:db8::4/126",
                "2001:db8::8/125",
                "fc00::/7",
            ]
        );
    }

    #[test]
    fn rejects_wrong_types_truncation_and_trailing_content() {
        let domain = STANDARD.decode(DOMAIN).unwrap();
        for kind in ["ipcidr", "classical"] {
            assert!(decode(&domain, kind).is_err());
        }
        for i in 0..domain.len() {
            assert!(decode(&domain[..i], "domain").is_err());
        }
        assert!(decode(&[&domain[..], &domain[..]].concat(), "domain").is_err());

        let raw = zstd::stream::decode_all(&domain[..]).unwrap();
        for offset in [3, 21] {
            let mut bad = raw.clone();
            bad[offset] = 2;
            assert!(decode(&compress(&bad), "domain").is_err());
        }
        let mut extra = raw;
        extra.push(0);
        assert!(decode(&compress(&extra), "domain").is_err());
    }

    fn compress(raw: &[u8]) -> Vec<u8> {
        zstd::stream::encode_all(raw, 1).unwrap()
    }

    fn header(kind: u8, count: i64) -> Vec<u8> {
        let mut bytes = b"MRS\x01".to_vec();
        bytes.push(kind);
        bytes.extend(count.to_be_bytes());
        bytes.extend(0i64.to_be_bytes());
        bytes.push(1);
        bytes
    }

    #[test]
    fn rejects_invalid_degree_sequences_and_noncanonical_bitmap_padding() {
        for (terminals, structure, labels) in [
            (0, 0b110, b"x".as_slice()), // no terminal
            (2, 0b101, b"x"),            // child without a parent
            (2, 0b010, b"x"),            // missing terminator
            (2, 0b1110, b"x"),           // extra structural bit
            (6, 0b110, b"x"),            // terminal outside the trie
            (6, 0b11100, b"xx"),         // ambiguous sibling edges
            (6, 0b11100, b"yx"),         // unsorted edges
            (2, 0b110, b"\xff"),         // invalid UTF-8
        ] {
            let mut raw = header(0, 2);
            for word in [terminals, structure] {
                raw.extend(1u64.to_be_bytes());
                raw.extend(u64::to_be_bytes(word));
            }
            raw.extend((labels.len() as u64).to_be_bytes());
            raw.extend(labels);
            assert!(decode(&compress(&raw), "domain").is_err());
        }
    }

    #[test]
    fn handles_full_address_spaces_and_rejects_mixed_or_reversed_intervals() {
        let mut raw = header(1, 2);
        raw.extend(2u64.to_be_bytes());
        let first = Ipv4Addr::UNSPECIFIED.to_ipv6_mapped().octets();
        let last = Ipv4Addr::BROADCAST.to_ipv6_mapped().octets();
        raw.extend(first);
        raw.extend(last);
        raw.extend([0; 16]);
        raw.extend([255; 16]);
        assert_eq!(
            decode(&compress(&raw), "ipcidr").unwrap(),
            ["0.0.0.0/0", "::/0"]
        );
        for (a, b) in [(first, [255; 16]), (last, first), ([255; 16], [0; 16])] {
            let mut invalid = header(1, 1);
            invalid.extend(1u64.to_be_bytes());
            invalid.extend(a);
            invalid.extend(b);
            assert!(decode(&compress(&invalid), "ipcidr").is_err());
        }
    }

    #[test]
    fn limits_expanded_prefixes_independently_of_the_header_count() {
        // Each stored interval spans most, but not all, of a /64.
        let mut raw = header(1, 1000);
        raw.extend(1000u64.to_be_bytes());
        for i in 0..1000u128 {
            let block = (0x2001_0db8u128 << 96) | (i << 64);
            raw.extend((block + 1).to_be_bytes());
            raw.extend((block + u64::MAX as u128 - 1).to_be_bytes());
        }
        assert_eq!(decode(&compress(&raw), "ipcidr"), Err(LIMIT));
    }

    #[test]
    fn rejects_invalid_lengths_without_allocating_by_declared_size() {
        for size in [-1, 0, i64::MAX] {
            let mut raw = header(1, 1);
            raw.extend(size.to_be_bytes());
            assert!(decode(&compress(&raw), "ipcidr").is_err());
        }
        let mut raw = header(0, 1);
        raw.extend(i64::MAX.to_be_bytes());
        assert!(decode(&compress(&raw), "domain").is_err());
        let bomb = compress(&vec![0; MAX_SOURCE + 1]);
        assert_eq!(decode(&bomb, "domain"), Err(LIMIT));
    }
}
