//! IP 区间集合。
//!
//! IPv4 与 IPv6 是两个互不相邻的空间，排序时 IPv4 在前。映射地址 `::ffff:a.b.c.d` 就是对应的
//! IPv4 目标，不能借另一种写法绕过 IP 规则。区间两端都包含在内：地址族的最后一个地址没有后继，
//! 左闭右开的止端无处表示。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use twinferry_base::{
    Fault, Result,
    addr::{is_ipv6, split_zone},
};

/// 地址的唯一文本写法，IPv6 按 RFC 5952 压缩。
pub use twinferry_base::addr::ip_text as format_ip;

/// 同一地址族内的一段连续地址，包含两端。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    pub first: IpAddr,
    pub last: IpAddr,
}

impl Range {
    pub fn single(ip: IpAddr) -> Self {
        Self { first: ip, last: ip }
    }

    /// `ip` 所在的整个网段，主机位不必为 0。
    pub fn prefix(ip: IpAddr, length: u32) -> Result<Self> {
        let host = width(ip).checked_sub(length).ok_or_else(invalid_length)?;
        let bits = bits(ip);
        Ok(Self { first: with_bits(ip, bits & !low_bits(host)), last: with_bits(ip, bits | low_bits(host)) })
    }
}

fn invalid_length() -> Fault {
    Fault::plain("网段前缀长度无效")
}

pub(crate) fn bits(ip: IpAddr) -> u128 {
    match ip {
        IpAddr::V4(ip) => ip.to_bits().into(),
        IpAddr::V6(ip) => ip.to_bits(),
    }
}

/// 与 `family` 同族、数值为 `bits` 的地址。
fn with_bits(family: IpAddr, bits: u128) -> IpAddr {
    match family {
        IpAddr::V4(_) => Ipv4Addr::from_bits(bits as u32).into(),
        IpAddr::V6(_) => Ipv6Addr::from_bits(bits).into(),
    }
}

fn width(ip: IpAddr) -> u32 {
    if ip.is_ipv4() { 32 } else { 128 }
}

/// 低 `count` 位全为 1。
fn low_bits(count: u32) -> u128 {
    u128::MAX.checked_shr(128 - count).unwrap_or(0)
}

/// 同族的下一个地址，已是最后一个时没有。
fn successor(ip: IpAddr) -> Option<IpAddr> {
    (bits(ip) != low_bits(width(ip))).then(|| with_bits(ip, bits(ip) + 1))
}

/// 解析 IP 字面量，不接受前导零和省略段。`%zone` 只检查写法，不参与比较。
pub fn parse_ip(text: &str) -> Option<IpAddr> {
    if let Ok(ip) = text.parse::<Ipv4Addr>() {
        return Some(ip.into());
    }
    let ip: Ipv6Addr = split_zone(text).0.parse().ok().filter(|_| is_ipv6(text))?;
    Some(ip.to_ipv4_mapped().map_or(IpAddr::V6(ip), IpAddr::V4))
}

/// 解析 `IP` 或 `IP/前缀`。前缀以外的主机位按 0 处理。
pub fn parse_range(text: &str) -> Result<Range> {
    if text.contains('%') {
        return Err(Fault::plain("需要 IP 或 CIDR"));
    }
    let mut parts = text.split('/');
    let (address, length) = (parts.next().unwrap_or_default(), parts.next());
    let ip = parse_ip(address).filter(|_| parts.next().is_none()).ok_or_else(|| Fault::plain("IP 或 CIDR 格式错误"))?;
    let Some(length) = length else {
        return Ok(Range::single(ip));
    };
    let shaped = matches!(length.len(), 1..=3)
        && length.bytes().all(|byte| byte.is_ascii_digit())
        && (length == "0" || !length.starts_with('0'));
    let length: u32 = length.parse().ok().filter(|_| shaped).ok_or_else(|| Fault::plain("CIDR 前缀格式错误"))?;
    // 以 IPv6 写法给出的映射网段，前缀从 128 位算起。
    let mapped = if ip.is_ipv4() && address.contains(':') { 96 } else { 0 };
    Range::prefix(ip, length.checked_sub(mapped).ok_or_else(invalid_length)?)
}

/// 追加一段，与末尾重叠或相接时并入。`range` 的起点不能早于末尾那一段的起点。
pub(crate) fn append(ranges: &mut Vec<Range>, range: Range) {
    match ranges.last_mut() {
        Some(end) if range.first <= end.last || successor(end.last) == Some(range.first) => {
            end.last = end.last.max(range.last);
        }
        _ => ranges.push(range),
    }
}

/// 排序并合并重叠或相接的区间。下面几个函数都要求输入有序且互不重叠。
pub fn coalesce(mut ranges: Vec<Range>) -> Vec<Range> {
    ranges.sort_unstable_by_key(|range| range.first);
    let mut merged = Vec::new();
    for range in ranges {
        append(&mut merged, range);
    }
    merged
}

pub fn contains(ranges: &[Range], ip: IpAddr) -> bool {
    let after = ranges.partition_point(|range| range.first <= ip);
    ranges[..after].last().is_some_and(|range| ip <= range.last)
}

pub fn overlaps(mut a: &[Range], mut b: &[Range]) -> bool {
    while let ([x, rest @ ..], [y, others @ ..]) = (a, b) {
        if x.last < y.first {
            a = rest;
        } else if y.last < x.first {
            b = others;
        } else {
            return true;
        }
    }
    false
}

/// `ranges` 中不属于 `removed` 的部分，保持有序。
pub fn subtract(ranges: &[Range], removed: &[Range]) -> Vec<Range> {
    let mut result = Vec::new();
    let mut holes = removed.iter().peekable();
    for range in ranges {
        while holes.next_if(|hole| hole.last < range.first).is_some() {}
        let mut left = Some(range.first);
        while let Some(first) = left
            && let Some(hole) = holes.peek()
            && hole.first <= range.last
        {
            if first < hole.first {
                result.push(Range { first, last: with_bits(first, bits(hole.first) - 1) });
            }
            // 同一个空洞可能延伸到下一个区间，只有整个落在本区间内才算用完。
            left = successor(hole.last).filter(|next| *next <= range.last);
            if left.is_some() {
                holes.next();
            }
        }
        result.extend(left.map(|first| Range { first, last: range.last }));
    }
    result
}

/// 用最少的对齐前缀恰好覆盖这些区间，按地址升序。
///
/// 先做完集合运算再输出，前缀互不重叠，不依赖系统解析重叠的包含与排除项的次序。
pub fn cidrs(ranges: &[Range]) -> Vec<String> {
    let mut prefixes = Vec::new();
    for range in ranges {
        let (mut first, last) = (bits(range.first), bits(range.last));
        loop {
            // 起点对齐允许、又不越过终点的最大一块。
            let room = (last - first).checked_add(1).map_or(128, u128::ilog2);
            let host = room.min(first.trailing_zeros());
            let ip = with_bits(range.first, first);
            prefixes.push(format!("{}/{}", format_ip(ip), width(ip) - host));
            let end = first | low_bits(host);
            if end == last {
                break;
            }
            first = end + 1;
        }
    }
    prefixes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(items: &[&str]) -> Vec<Range> {
        coalesce(items.iter().map(|text| parse_range(text).unwrap()).collect())
    }

    #[test]
    fn literals_reject_shorthand_and_unusual_zones() {
        for (text, expected) in [
            ("1.2.3.4", Some("1.2.3.4")),
            ("::ffff:1.2.3.4", Some("1.2.3.4")),
            ("::FFFF:102:304", Some("1.2.3.4")),
            ("::1.2.3.4", Some("::102:304")),
            ("fe80::1%en0", Some("fe80::1")),
            ("::ffff:1.2.3.4%en0", Some("1.2.3.4")),
            ("fe80::1%a-b.c:1", Some("fe80::1")),
            ("fe80::1%", None),
            ("fe80::1%a_b", None),
            ("1.2.3.4%en0", None),
            ("01.2.3.4", None),
            ("127.1", None),
            ("0x7f.1", None),
            ("[::1]", None),
            ("", None),
        ] {
            assert_eq!(parse_ip(text).map(format_ip).as_deref(), expected, "{text}");
        }
    }

    #[test]
    fn prefixes_mask_host_bits_and_count_mapped_lengths_from_ipv6() {
        for (text, expected) in [
            ("2001:db8:2::f/124", "2001:db8:2::/124"),
            ("203.0.113.9/24", "203.0.113.0/24"),
            ("::ffff:c000:200/125", "192.0.2.0/29"),
            ("::ffff:0:0/96", "0.0.0.0/0"),
            ("::/0", "::/0"),
            ("255.255.255.255", "255.255.255.255/32"),
        ] {
            assert_eq!(cidrs(&[parse_range(text).unwrap()]), [expected], "{text}");
        }
        for (text, message) in [
            ("fe80::1%en0/64", "需要 IP 或 CIDR"),
            ("", "IP 或 CIDR 格式错误"),
            ("127.1/8", "IP 或 CIDR 格式错误"),
            ("1.2.3.4/8/8", "IP 或 CIDR 格式错误"),
            ("1.2.3.4/", "CIDR 前缀格式错误"),
            ("1.2.3.4/08", "CIDR 前缀格式错误"),
            ("1.2.3.4/+8", "CIDR 前缀格式错误"),
            ("1.2.3.4/1000", "CIDR 前缀格式错误"),
            ("1.2.3.4/33", "网段前缀长度无效"),
            ("::/129", "网段前缀长度无效"),
            ("::ffff:0:0/95", "网段前缀长度无效"),
        ] {
            assert_eq!(parse_range(text).unwrap_err().to_string(), message, "{text}");
        }
    }

    #[test]
    fn sets_reach_the_end_of_each_family_without_joining_them() {
        let all = set(&["::/0", "0.0.0.0/0"]);
        assert_eq!(cidrs(&all), ["0.0.0.0/0", "::/0"]);
        let ends = set(&["255.255.255.255", "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff", "::", "0.0.0.0"]);
        assert_eq!(ends.len(), 4);
        for range in &ends {
            assert!(contains(&all, range.first));
        }
        let middle = subtract(&all, &ends);
        assert_eq!(middle.len(), 2);
        assert!(!overlaps(&middle, &ends));
        assert_eq!(coalesce([middle, ends].concat()), all);
        assert_eq!(subtract(&all, &all), []);
    }

    /// 把地址族最后 16 个地址当作位图，与逐位运算比较。
    #[test]
    fn set_operations_agree_with_bitmaps_up_to_the_last_address() {
        for end in [IpAddr::from(Ipv4Addr::BROADCAST), IpAddr::from(Ipv6Addr::from_bits(u128::MAX))] {
            let ip = |bit: u32| with_bits(end, bits(end) - 15 + u128::from(bit));
            let set = |mask: u32| -> Vec<Range> {
                coalesce((0..16).filter(|bit| mask >> bit & 1 == 1).map(|bit| Range::single(ip(bit))).collect())
            };
            let mask =
                |ranges: &[Range]| (0..16).filter(|bit| contains(ranges, ip(*bit))).map(|bit| 1 << bit).sum::<u32>();
            for a in (0..=0xffff).step_by(31) {
                // 乘数与 2^16 互素，两组集合以各种方式交错。
                let b = a * 40503 % 0x10000;
                let (x, y) = (set(a), set(b));
                assert_eq!((mask(&x), mask(&y)), (a, b));
                assert_eq!(overlaps(&x, &y), a & b != 0, "{a:x} {b:x}");
                assert_eq!(subtract(&x, &y), set(a & !b), "{a:x} {b:x}");
                assert_eq!(coalesce([&x[..], &y].concat()), set(a | b), "{a:x} {b:x}");
                let prefixes: Vec<_> = cidrs(&x).iter().map(|text| parse_range(text).unwrap()).collect();
                assert_eq!(coalesce(prefixes), x, "{a:x}");
            }
        }
    }

    #[test]
    fn a_hole_may_span_several_ranges() {
        let ranges = set(&["10.0.0.0/30", "10.0.0.8/30", "10.0.0.16/30"]);
        let holes = set(&["10.0.0.2/31", "10.0.0.4/30", "10.0.0.8/29", "10.0.0.16", "10.0.0.18"]);
        assert_eq!(cidrs(&subtract(&ranges, &holes)), ["10.0.0.0/31", "10.0.0.17/32", "10.0.0.19/32"]);
        assert_eq!(subtract(&ranges, &[]), ranges);
        assert!(overlaps(&ranges, &holes));
        assert!(!overlaps(&ranges, &set(&["10.0.0.4/30", "::a00:0/125"])));
    }
}
