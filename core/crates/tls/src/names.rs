//! 主机身份与证书名称的匹配。

use crate::certificate::Certificate;
use rustls::pki_types::ServerName;
use std::net::IpAddr;
use wataru_base::{
    Fault, Result,
    addr::{ascii_name, ip_text, is_ip, is_ipv6},
};

/// 证书中没有所要求的身份。
pub const MISMATCH: &str = "ERR_TLS_CERT_ALTNAME_INVALID";

/// 预期的服务器身份。允许与拨号地址不同；转发器不参与认证。
pub fn check_identity(identity: &str) -> Result<()> {
    // U+FEFF 不属于空白，但看不见，常随带 BOM 的文本一起复制进来。
    if identity.contains(|c: char| c.is_whitespace() || c == '\u{feff}') || server_name(identity).is_err() {
        return Err(Fault::plain("TLS 服务器身份名称不合法").with_field("serverName"));
    }
    Ok(())
}

/// 配置中的身份：IP 字面量（IPv6 可带方括号）或域名，国际化域名按 ASCII 写法使用。
/// IP 只与 IP 备用名比较，也不作为 SNI 发送。
pub fn server_name(name: &str) -> Result<ServerName<'static>> {
    let invalid = || Fault::new(MISMATCH, format!("证书身份名称不合法: {name}"));
    let ascii = ascii_name(name).ok_or_else(invalid)?;
    let name = ascii.strip_suffix('.').unwrap_or(&ascii);
    let bracketed = name.strip_prefix('[').and_then(|name| name.strip_suffix(']')).filter(|name| is_ipv6(name));
    let last = name.rsplit('.').next().unwrap_or_default().to_ascii_lowercase();
    // 末段是数字的名称是 IPv4 地址的另一种写法。解析只拒绝十进制，还会再去掉一个结尾的点。
    let number = last.strip_prefix("0x").is_some_and(|digits| digits.bytes().all(|byte| byte.is_ascii_hexdigit()));
    let parsed = ServerName::try_from(bracketed.unwrap_or(name)).ok().filter(|_| !number && !last.is_empty());
    parsed.map(|name| name.to_owned()).ok_or_else(invalid)
}

/// 能否签发给这个名称：IP，或可以写进证书的 ASCII 域名。
pub fn check_certificate_name(name: &str) -> Result<()> {
    if is_ip(name) && !name.contains('%') {
        return Ok(());
    }
    let label = |part: &str| {
        (1..=63).contains(&part.len())
            && part.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            && !part.starts_with('-')
            && !part.ends_with('-')
    };
    if name.len() > 253 || ends_in_number(name) || !name.split('.').all(label) {
        let message = "需要有效的证书 DNS 名或 IP，国际化域名请使用 Punycode";
        return Err(Fault::new("ERR_CONFIG", message).with_field("serverName"));
    }
    Ok(())
}

/// 末段是数字的名称是 IPv4 地址的另一种写法，不会按域名核对。
fn ends_in_number(name: &str) -> bool {
    let last = name.rsplit('.').next().unwrap_or_default().to_ascii_lowercase();
    match last.strip_prefix("0x") {
        Some(digits) => digits.bytes().all(|byte| byte.is_ascii_hexdigit()),
        None => last.bytes().all(|byte| byte.is_ascii_digit()),
    }
}

/// 域名与 DNS 备用名比较，证书没有写明任何 DNS 备用名时退回主题中的 CN。IP 只与 IP 备用名比较。
pub fn check(leaf: &Certificate, name: &ServerName<'_>) -> Result<()> {
    let subject = leaf.dns.is_empty() && !leaf.nameless;
    let matched = match name {
        ServerName::IpAddress(address) => {
            let octets = match IpAddr::from(*address) {
                IpAddr::V4(address) => address.octets().to_vec(),
                IpAddr::V6(address) => address.octets().to_vec(),
            };
            leaf.ip.contains(&octets)
        }
        ServerName::DnsName(host) => {
            let patterns = if subject { &leaf.common_names } else { &leaf.dns };
            patterns.iter().any(|pattern| covers(pattern, host.as_ref()))
        }
        _ => false,
    };
    if matched {
        return Ok(());
    }
    let common_names = leaf.common_names.iter().filter(|_| subject).map(|name| format!("CN:{name}"));
    let dns = leaf.dns.iter().map(|name| format!("DNS:{name}"));
    let addresses = leaf.ip.iter().map(|octets| format!("IP:{}", octets_text(octets)));
    let presented: Vec<_> = common_names.chain(dns).chain(addresses).collect();
    Err(Fault::new(MISMATCH, format!("证书不包含身份 {}，证书中的名称: {}", name.to_str(), presented.join(", "))))
}

fn octets_text(octets: &[u8]) -> String {
    let v4 = <[u8; 4]>::try_from(octets).map(IpAddr::from);
    let address = v4.or_else(|_| <[u8; 16]>::try_from(octets).map(IpAddr::from));
    address.map_or_else(|_| "无效地址".into(), ip_text)
}

/// 通配符只能出现在最左一段，至少还要有两段；可以只替换该段的一部分，但不能用于国际化域名。
///
/// `host` 不带结尾的点。
fn covers(pattern: &str, host: &str) -> bool {
    let pattern = pattern.strip_suffix('.').unwrap_or(pattern).to_ascii_lowercase();
    let host = host.to_ascii_lowercase();
    let (Some((label, domain)), Some((first, rest))) = (pattern.split_once('.'), host.split_once('.')) else {
        return pattern == host;
    };
    if domain != rest {
        return false;
    }
    match label.split_once('*') {
        Some((prefix, suffix)) if !label.contains("xn--") => {
            !suffix.contains('*')
                && domain.contains('.')
                && first.len() >= prefix.len() + suffix.len()
                && first.starts_with(prefix)
                && first.ends_with(suffix)
        }
        _ => label == first,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issued_names_must_fit_in_a_certificate() {
        let long = format!("{}.test", "a".repeat(63));
        let longest = format!("{}b", format!("{}.", "a".repeat(62)).repeat(4));
        for name in [
            "exit.wataru.test",
            "EXIT.Test",
            "localhost",
            "1.2.3.4",
            "::1",
            "::ffff:1.2.3.4",
            "a.1b",
            "foo.0x1g",
            "xn--mnchen-3ya.de",
            // 纯 ASCII 的 `xn--` 标签不解码校验，与客户端核对名称时一致。
            "xn--a.test",
            &long,
            &longest,
        ] {
            assert!(check_certificate_name(name).is_ok(), "{name}");
        }
        assert_eq!(longest.len(), 253);
        for name in [
            "",
            ".",
            "test.",
            "test..tls",
            "invalid.-test",
            "a-.test",
            "xn--",
            "a_b.test",
            "münchen.de",
            "*.test",
            "1.2.3",
            "01.02.03.04",
            "foo.123",
            "0x7f.1",
            "foo.0x",
            "foo.0X1F",
            "256",
            "fe80::1%eth0",
            &format!("a{long}"),
            &format!("{longest}b"),
        ] {
            let fault = check_certificate_name(name).unwrap_err();
            assert_eq!((fault.code(), fault.field.as_deref()), ("ERR_CONFIG", Some("serverName")), "{name}");
        }
    }

    #[test]
    fn identities_must_be_visible_names_or_addresses() {
        for identity in ["exit.example.test", "localhost", "::1", "例子.test"] {
            assert_eq!(check_identity(identity), Ok(()), "{identity}");
        }
        for identity in
            ["", "local host", "\u{feff}localhost", "localhost\u{a0}", "local\0host", "user@host", "host/a", "a\\b"]
        {
            assert_eq!(check_identity(identity).unwrap_err().field.as_deref(), Some("serverName"), "{identity:?}");
        }
    }

    #[test]
    fn wildcards_replace_only_the_leftmost_label() {
        for (pattern, host) in [
            ("Exit.Tunnel.test", "exit.tunnel.TEST"),
            ("exit.tunnel.test.", "exit.tunnel.test"),
            ("*.tunnel.test", "exit.tunnel.test"),
            ("e*.tunnel.test", "exit.tunnel.test"),
            ("*t.tunnel.test", "exit.tunnel.test"),
            ("e*t.tunnel.test", "et.tunnel.test"),
            ("localhost", "localhost"),
        ] {
            assert!(covers(pattern, host), "{pattern} {host}");
        }
        for (pattern, host) in [
            ("*.tunnel.test", "tunnel.test"),
            ("*.tunnel.test", "a.exit.tunnel.test"),
            ("*.test", "tunnel.test"),
            ("*", "localhost"),
            ("exit.*.test", "exit.tunnel.test"),
            ("e**.tunnel.test", "exit.tunnel.test"),
            ("e*xit.tunnel.test", "exit.tunnel.test.evil"),
            ("ex*xit.tunnel.test", "exit.tunnel.test"),
            ("xn--*.tunnel.test", "xn--exit.tunnel.test"),
            ("*.tunnel..test", "exit.tunnel.test"),
            ("", "exit.tunnel.test"),
            ("exit.tunnel.test\0", "exit.tunnel.test"),
        ] {
            assert!(!covers(pattern, host), "{pattern} {host}");
        }
    }
}
