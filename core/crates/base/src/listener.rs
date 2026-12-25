//! 本地监听地址与自指检测。
//!
//! 转发地址指回本地监听会让每条连接递归地再建一条，直到耗尽名额。检查只使用已知绑定地址、
//! 字面 IP 和回环别名，不提前访问 DNS；域名在拨号时按实际候选过滤。

use crate::{
    addr::{Target, ip_text, is_ipv4, is_ipv6, split_zone},
    fault::{Fault, Result},
    resolve::Addresses,
};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

pub const SELF: &str = "ERR_SELF";

/// 可比较的写法：去掉 zone 与末尾的点，映射地址视为 IPv4，域名小写。
fn canonical(host: &str) -> String {
    match split_zone(host).0.parse::<IpAddr>() {
        Ok(ip) => ip.to_canonical().to_string(),
        Err(_) => host.to_lowercase().trim_end_matches('.').to_owned(),
    }
}

/// 应用实际应连接的本机地址。通配监听转为同地址族的回环，须与 accept 看到的四元组一致。
pub fn local_host(address: &str) -> String {
    match canonical(address).as_str() {
        "::" => "::1".into(),
        "0.0.0.0" if is_ipv6(address) => "::ffff:127.0.0.1".into(),
        "0.0.0.0" => "127.0.0.1".into(),
        _ => address.into(),
    }
}

pub fn conflicts(listener: &Target, server: &Target) -> bool {
    if listener.port == 0 || server.port != listener.port {
        return false;
    }
    let (local, remote) = (canonical(&listener.host), canonical(&server.host));
    if local == remote {
        return true;
    }
    // 连接 IPv4 未指定地址可回到本机，默认的 :: 双栈监听也会接收该连接。
    if remote == "0.0.0.0" && (local == "127.0.0.1" || local == "::") || remote == "::" && local == "::1" {
        return true;
    }
    if local == "localhost" {
        return remote == "::1" || remote == "127.0.0.1";
    }
    if remote == "localhost" {
        return ["::", "::1", "0.0.0.0", "127.0.0.1"].contains(&local.as_str());
    }
    if local != "::" && !(local == "0.0.0.0" && is_ipv4(&remote)) {
        return false;
    }
    is_ipv4(&remote) && remote.starts_with("127.") || interfaces().iter().any(|ip| ip.to_string() == remote)
}

pub fn check(listener: &Target, server: &Target) -> Result<()> {
    if conflicts(listener, server) {
        return Err(Fault::new(SELF, "转发地址指向本地监听端口"));
    }
    Ok(())
}

/// 同端口拨号时剔除回指监听的候选，保留其余地址的顺序；全部回指才失败。
pub fn without_listener(listener: &Target, addresses: Addresses) -> Result<Addresses> {
    let kept: Addresses = addresses
        .into_iter()
        .filter(|address| !conflicts(listener, &Target::new(ip_text(address.ip()), listener.port)))
        .collect();
    if kept.is_empty() { Err(Fault::new(SELF, "转发地址解析到本地监听端口")) } else { Ok(kept) }
}

/// 本机所有接口上的地址。
fn interfaces() -> Vec<IpAddr> {
    let mut list = std::ptr::null_mut();
    let mut found = Vec::new();
    // SAFETY: getifaddrs 成功后返回自有链表，遍历期间有效，最后只释放一次；按地址族解释结构。
    unsafe {
        if libc::getifaddrs(&mut list) != 0 {
            return found;
        }
        let mut entry = list;
        while let Some(item) = entry.as_ref() {
            if let Some(address) = item.ifa_addr.as_ref() {
                match i32::from(address.sa_family) {
                    libc::AF_INET => {
                        let address = &*item.ifa_addr.cast::<libc::sockaddr_in>();
                        found.push(IpAddr::V4(Ipv4Addr::from(u32::from_be(address.sin_addr.s_addr))));
                    }
                    libc::AF_INET6 => {
                        let address = &*item.ifa_addr.cast::<libc::sockaddr_in6>();
                        found.push(IpAddr::V6(Ipv6Addr::from(address.sin6_addr.s6_addr)).to_canonical());
                    }
                    _ => {}
                }
            }
            entry = item.ifa_next;
        }
        libc::freeifaddrs(list);
    }
    found
}

/// 日志与控制快照中的地址文本：映射地址保留点分写法，链路本地地址带接口名。
pub fn address_text(address: &SocketAddr) -> String {
    match address {
        SocketAddr::V4(address) => address.ip().to_string(),
        SocketAddr::V6(address) => {
            let scope = address.scope_id();
            let mut name = [0; libc::IF_NAMESIZE];
            // SAFETY: 缓冲区长度符合 if_indextoname 的要求，成功时写入以 NUL 结尾的名称。
            let zone = (scope != 0).then(|| unsafe {
                if libc::if_indextoname(scope, name.as_mut_ptr()).is_null() {
                    scope.to_string()
                } else {
                    std::ffi::CStr::from_ptr(name.as_ptr()).to_string_lossy().into_owned()
                }
            });
            zone.map_or_else(|| address.ip().to_string(), |zone| format!("{}%{zone}", address.ip()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clash(local: &str, remote: &str) -> bool {
        conflicts(&Target::new(local, 57724), &Target::new(remote, 57724))
    }

    #[test]
    fn recognises_every_spelling_that_loops_back() {
        for (local, remote) in [
            ("127.0.0.1", "127.0.0.1"),
            ("127.0.0.1", "0.0.0.0"),
            ("127.0.0.1", "::ffff:127.0.0.1"),
            ("127.0.0.1", "localhost"),
            ("127.0.0.1", "LOCALHOST."),
            ("::", "127.0.0.9"),
            ("::", "0.0.0.0"),
            ("::1", "::"),
            ("0.0.0.0", "127.0.0.1"),
            ("localhost", "::1"),
        ] {
            assert!(clash(local, remote), "{local} {remote}");
        }
        for (local, remote) in
            [("127.0.0.1", "127.0.0.2"), ("::1", "127.0.0.1"), ("0.0.0.0", "::1"), ("::", "192.0.2.1")]
        {
            assert!(!clash(local, remote), "{local} {remote}");
        }
        assert!(!conflicts(&Target::new("127.0.0.1", 1), &Target::new("127.0.0.1", 2)));
    }

    #[test]
    fn keeps_other_candidates_in_order() {
        let listener = Target::new("127.0.0.1", 80);
        let parse = |text: &str| SocketAddr::new(text.parse().unwrap(), 0);
        let mixed = vec![parse("127.0.0.1"), parse("192.0.2.1"), parse("::1")];
        assert_eq!(without_listener(&listener, mixed).unwrap(), [parse("192.0.2.1"), parse("::1")]);
        assert_eq!(without_listener(&listener, vec![parse("127.0.0.1")]).unwrap_err().code(), SELF);
    }

    #[test]
    fn wildcard_listeners_are_reached_through_loopback() {
        assert_eq!(local_host("::"), "::1");
        assert_eq!(local_host("0.0.0.0"), "127.0.0.1");
        assert_eq!(local_host("192.0.2.1"), "192.0.2.1");
        assert_eq!(address_text(&"[::ffff:192.0.2.1]:1".parse().unwrap()), "::ffff:192.0.2.1");
    }
}
