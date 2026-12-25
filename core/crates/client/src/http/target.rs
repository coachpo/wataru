//! 普通请求的目标地址。

use twinferry_base::{Target, addr::ipv6_text};
use twinferry_policy::domains::normalize_host;
use url::Host;

const DEFAULT_PORT: u16 = 80;

/// 从绝对地址得到拨号目标，以及发给源站的 Host。只接受 `http://`。
///
/// 报文解析已经保证绝对地址写成 `方案://主机`，主机部分只有 RFC 3986 允许的字符。
pub fn parse(text: &str) -> Option<(Target, String)> {
    let (scheme, rest) = text.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") {
        return None;
    }
    let authority = rest.split(['/', '?']).next()?;
    let authority = authority.rsplit_once('@').map_or(authority, |(_, authority)| authority);
    // IPv6 的方括号内也有冒号。
    let colon = authority.rfind(':').filter(|at| !authority[*at..].contains(']'));
    let (host, port) = colon.map_or((authority, ""), |at| (&authority[..at], &authority[at + 1..]));
    let port = match port {
        "" => DEFAULT_PORT,
        _ if port.bytes().all(|byte| byte.is_ascii_digit()) => port.parse().ok()?,
        _ => return None,
    };
    let (host, shown) = match Host::parse(host) {
        Ok(Host::Domain(name)) => (name.clone(), name),
        Ok(Host::Ipv4(ip)) => (ip.to_string(), ip.to_string()),
        Ok(Host::Ipv6(ip)) => (ipv6_text(ip), format!("[{}]", ipv6_text(ip))),
        // 注册局发放过不合 IDNA 的 `xn--` 名称。解析库拒绝它们，选路和出口则照常处理。
        Err(_) if normalize_host(host).is_ok() => (host.to_ascii_lowercase(), host.to_ascii_lowercase()),
        Err(_) => return None,
    };
    let authority = if port == DEFAULT_PORT { shown } else { format!("{shown}:{port}") };
    Some((Target { host, port }, authority))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_are_read_like_a_browser_does() {
        for (text, host, port, authority) in [
            ("http://Example.TEST:80/a?b=1#c", "example.test", 80, "example.test"),
            ("HTTP://h.test:8080", "h.test", 8080, "h.test:8080"),
            ("http://h.test?x://y@z:1", "h.test", 80, "h.test"),
            ("http://u:p@h.test/", "h.test", 80, "h.test"),
            ("http://a@b@h.test:81/", "h.test", 81, "h.test:81"),
            ("http://127.1/", "127.0.0.1", 80, "127.0.0.1"),
            ("http://0x7f000001/", "127.0.0.1", 80, "127.0.0.1"),
            ("http://0177.0.0.1./", "127.0.0.1", 80, "127.0.0.1"),
            ("http://[0:0:0:0:0:0:0:1]/", "::1", 80, "[::1]"),
            ("http://[2001:DB8::A]:8080/x", "2001:db8::a", 8080, "[2001:db8::a]:8080"),
            ("http://[::ffff:127.0.0.1]/", "::ffff:7f00:1", 80, "[::ffff:7f00:1]"),
            ("http://%68ost.test/", "host.test", 80, "host.test"),
            ("http://%E4%BE%8B%E5%AD%90.test/", "xn--fsqu00a.test", 80, "xn--fsqu00a.test"),
            ("http://HOST.test./", "host.test.", 80, "host.test."),
            ("http://XN--9CA.test/", "xn--9ca.test", 80, "xn--9ca.test"),
            ("http://XN--a.test./", "xn--a.test.", 80, "xn--a.test."),
            ("http://a_b.test/", "a_b.test", 80, "a_b.test"),
            ("http://a+b.test/", "a+b.test", 80, "a+b.test"),
            ("http://h:/", "h", 80, "h"),
            ("http://h:0080/", "h", 80, "h"),
            ("http://h:65535/", "h", 65535, "h:65535"),
        ] {
            assert_eq!(parse(text), Some((Target::new(host, port), authority.to_owned())), "{text}");
        }
    }

    #[test]
    fn anything_else_is_not_a_proxy_request() {
        for text in [
            "/relative",
            "/a://h/",
            "*",
            "https://h/",
            "ftp://h/",
            "http:///h/",
            "http://:80/",
            "http://u@/",
            "http://h:65536/",
            "http://h:+80/",
            "http://h:80:80/",
            "http://256.1.1.1/",
            "http://a.1/",
            "http://xn--a.1/",
            "http://[::1/",
            "http://[::1%25en0]/",
            "http://h%2Fx/",
            "http://h%00/",
            "http://%FF.test/",
        ] {
            assert_eq!(parse(text), None, "{text}");
        }
    }
}
