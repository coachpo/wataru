//! 目标地址的解析、比较与展示。

use crate::fault::{Fault, Result};
use std::{
    borrow::Cow,
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

/// 业务目标或拨号地址。`host` 保留输入的拼写，IPv6 不带方括号。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Target {
    pub host: String,
    pub port: u16,
}

impl Target {
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        Self { host: host.into(), port }
    }

    /// 出口限制只比较端口和主机：IPv6 按地址，域名忽略大小写，不把别名视为相同。
    pub fn matches(&self, other: &Self) -> bool {
        self.port == other.port && canonical_host(&self.host) == canonical_host(&other.host)
    }
}

/// IPv6 需要方括号，否则 `host:port` 有歧义。
impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if is_ipv6(&self.host) {
            write!(f, "[{}]:{}", self.host, self.port)
        } else {
            write!(f, "{}:{}", self.host, self.port)
        }
    }
}

/// 严格的四段十进制，不接受前导零和缩写。
pub fn is_ipv4(text: &str) -> bool {
    text.parse::<Ipv4Addr>().is_ok()
}

/// 允许 `%zone` 后缀，与系统 API 返回的链路本地地址一致。
pub fn is_ipv6(text: &str) -> bool {
    let (address, zone) = split_zone(text);
    let named = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b':');
    address.parse::<Ipv6Addr>().is_ok() && zone.is_none_or(|zone| !zone.is_empty() && zone.bytes().all(named))
}

pub fn is_ip(text: &str) -> bool {
    is_ipv4(text) || is_ipv6(text)
}

/// 国际化域名的 ASCII 写法。已是 ASCII 的名称原样返回，不能转换时返回 `None`。
pub fn ascii_name(name: &str) -> Option<Cow<'_, str>> {
    if name.is_ascii() {
        return Some(name.into());
    }
    idna::domain_to_ascii_cow(name.as_bytes(), idna::AsciiDenyList::EMPTY).ok()
}

pub fn split_zone(text: &str) -> (&str, Option<&str>) {
    match text.split_once('%') {
        Some((address, zone)) => (address, Some(zone)),
        None => (text, None),
    }
}

/// RFC 5952 的压缩写法，但映射地址也用十六进制：`::ffff:7f00:1`。
///
/// 这段文本会进入策略比较、日志和 OPEN 编码，不能换成标准库对映射地址的点分写法。
pub fn ipv6_text(address: Ipv6Addr) -> String {
    let groups = address.segments();
    let (mut best, mut run) = ((0, 0), (0, 0));
    for (index, group) in groups.iter().enumerate() {
        if *group == 0 {
            if run.1 == 0 {
                run.0 = index;
            }
            run.1 += 1;
            if run.1 > best.1 {
                best = run;
            }
        } else {
            run.1 = 0;
        }
    }
    let join = |part: &[u16]| part.iter().map(|group| format!("{group:x}")).collect::<Vec<_>>().join(":");
    if best.1 < 2 {
        return join(&groups);
    }
    format!("{}::{}", join(&groups[..best.0]), join(&groups[best.0 + best.1..]))
}

pub fn ip_text(address: IpAddr) -> String {
    match address {
        IpAddr::V4(address) => address.to_string(),
        IpAddr::V6(address) => ipv6_text(address),
    }
}

/// 解析 `host`、`host:port`、`[v6]`、`[v6]:port`。没有默认端口时必须写明端口。
pub fn parse_authority(authority: &str, default_port: Option<u16>) -> Option<Target> {
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (host, rest) = rest.split_once(']')?;
        match rest.strip_prefix(':') {
            Some(port) => (host, port),
            None if rest.is_empty() => (host, ""),
            None => return None,
        }
    } else {
        authority.split_once(':').unwrap_or((authority, ""))
    };
    if host.is_empty() || host.contains(|c: char| c.is_whitespace() || c == '\u{feff}' || "@/?#\\".contains(c)) {
        return None;
    }
    if port.is_empty() {
        return default_port.map(|port| Target::new(host, port));
    }
    if port.len() > 5 || !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    port.parse().ok().filter(|port| *port != 0).map(|port| Target::new(host, port))
}

/// 固定目标必须能完整编码进 OPEN。空配置不是恢复动态代理或解除出口限制的方式。
pub fn parse_fixed_target(value: &str, flag: &str) -> Result<Target> {
    parse_authority(value, None)
        .filter(|target| {
            let host = &target.host;
            !host.contains(['\0', '[', ']'])
                && host.len() <= 255
                && (!value.starts_with('[') || is_ipv6(host) && !host.contains(['.', '%']))
        })
        .ok_or_else(|| Fault::plain(format!("{flag} 需要主机:端口或 [IPv6]:端口")).with_field("fixedTarget"))
}

/// 用于比较的主机写法。不查 DNS。带 zone 的地址按原文比较。
pub fn canonical_host(host: &str) -> String {
    match host.parse::<Ipv6Addr>() {
        // 与系统的展示写法一致，仅用于两侧相互比较。
        Ok(address) => address.to_string(),
        Err(_) => host.to_lowercase(),
    }
}

pub fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "::1" | "localhost")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_ipv6_with_the_first_longest_zero_run() {
        for (input, text) in [
            ("::ffff:127.0.0.1", "::ffff:7f00:1"),
            ("2001:db8:0:0:1:0:0:1", "2001:db8::1:0:0:1"),
            ("1:0:2:3:4:5:6:7", "1:0:2:3:4:5:6:7"),
            ("::", "::"),
            ("fe80::", "fe80::"),
        ] {
            assert_eq!(ipv6_text(input.parse().unwrap()), text);
        }
    }

    #[test]
    fn a_zone_is_part_of_an_address_only_when_it_names_an_interface() {
        for address in ["fe80::1%en0", "fe80::1%2", "fe80::1%br-lan.10", "FE80::1%eth0:1"] {
            assert!(is_ip(address), "{address}");
        }
        for host in ["fe80::1%", "fe80::1%a_b", "fe80::1%a%b", "fe80::1%a b", "fe80::1%网", "127.0.0.1%lo", "%en0"] {
            assert!(!is_ip(host), "{host}");
        }
    }

    #[test]
    fn international_names_have_one_ascii_form() {
        for (name, ascii) in [("例子.test", "xn--fsqu00a.test"), ("Bücher。Test", "xn--bcher-kva.test")] {
            assert_eq!(ascii_name(name).unwrap(), ascii);
        }
        assert_eq!(ascii_name("Plain_1.Test.").unwrap(), "Plain_1.Test.");
        assert_eq!(ascii_name("未分配\u{378}.test"), None);
    }

    #[test]
    fn authority_requires_unambiguous_hosts_and_real_ports() {
        let parse = |text| parse_authority(text, Some(443)).map(|target| (target.host, target.port));
        assert_eq!(parse("example.com"), Some(("example.com".into(), 443)));
        assert_eq!(parse("[::1]:8443"), Some(("::1".into(), 8443)));
        assert_eq!(parse("[::1]"), Some(("::1".into(), 443)));
        for invalid in ["", ":80", "a:0", "a:65536", "a:+80", "a:000080", "[::1", "[::1]x", "a b", "a/b", "u@h", "::1"]
        {
            assert_eq!(parse(invalid), None, "{invalid}");
        }
        assert_eq!(parse_authority("example.com", None), None);
        assert_eq!(parse("a:00080"), Some(("a".into(), 80)));
    }

    #[test]
    fn fixed_targets_must_be_encodable() {
        assert!(parse_fixed_target("127.0.0.1:8080", "--target").is_ok());
        assert!(parse_fixed_target("[::1]:8080", "--target").is_ok());
        for invalid in ["", "host", "[::ffff:1.2.3.4]:80", "[fe80::1%en0]:80", "[name]:80"] {
            let fault = parse_fixed_target(invalid, "--target").unwrap_err();
            assert_eq!(fault.to_string(), "--target 需要主机:端口或 [IPv6]:端口");
            assert_eq!(fault.field.as_deref(), Some("fixedTarget"));
        }
        assert!(parse_fixed_target(&format!("{}:1", "a".repeat(256)), "--target").is_err());
    }

    #[test]
    fn aliases_are_not_the_same_target() {
        let target = |host| Target::new(host, 80);
        assert!(target("Example.COM").matches(&target("example.com")));
        assert!(target("0:0:0:0:0:0:0:1").matches(&target("::1")));
        assert!(!target("localhost").matches(&target("127.0.0.1")));
        assert!(!target("example.com.").matches(&target("example.com")));
    }
}
