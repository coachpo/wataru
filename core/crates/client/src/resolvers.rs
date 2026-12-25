//! 系统当前使用的 DNS 服务器。
//!
//! 同时启用独立 DNS 代理与 TUN 时，物理网络的解析端点必须排除在隧道之外，漏掉一个就可能让它的
//! 查询回到隧道形成循环。换网后列表会变，每次都重新读取。

use std::net::IpAddr;
use twinferry_base::addr::split_zone;

/// 去重后的服务器地址，不含 zone。使用非标准端口的服务器不受系统 DNS 代理接管，不在此列。
pub fn system_resolvers() -> Vec<IpAddr> {
    let mut found = platform::servers();
    if found.is_empty() {
        let text = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
        found = parse(&text);
    }
    let mut unique = Vec::new();
    for address in found {
        if !unique.contains(&address) {
            unique.push(address);
        }
    }
    unique
}

fn parse(text: &str) -> Vec<IpAddr> {
    let servers = text.lines().filter_map(|line| {
        let mut words = line.split_whitespace();
        (words.next()? == "nameserver").then(|| words.next()).flatten()
    });
    servers.filter_map(|address| split_zone(address).0.parse().ok()).collect()
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use std::net::IpAddr;

    pub fn servers() -> Vec<IpAddr> {
        Vec::new()
    }
}

/// `/etc/resolv.conf` 只反映主解析器。多个网络服务或 VPN 并存时，完整列表要从系统配置库读取。
#[cfg(target_os = "macos")]
mod platform {
    use std::{
        ffi::{c_char, c_void},
        net::{IpAddr, Ipv4Addr, Ipv6Addr},
        ptr,
    };

    /// `kSCNetworkFlagsReachable` 与 `kSCNetworkReachabilityFlagsConnectionOnTraffic`。
    const USABLE: u32 = 1 << 1 | 1 << 3;
    const DNS_PORT: u16 = 53;

    // 布局取自 configd 的 dnsinfo.h：按 4 字节对齐，指针始终占 8 字节。
    #[repr(C, packed(4))]
    struct Resolver {
        domain: *const c_char,
        nameserver_count: i32,
        nameservers: *const *const libc::sockaddr,
        port: u16,
        search_count: i32,
        search: *const c_void,
        sortaddr_count: i32,
        sortaddr: *const c_void,
        options: *const c_char,
        timeout: u32,
        search_order: u32,
        interface: u32,
        flags: u32,
        reach_flags: u32,
    }

    #[repr(C, packed(4))]
    struct Configuration {
        resolver_count: i32,
        resolvers: *const *const Resolver,
    }

    type Copy = unsafe extern "C" fn() -> *mut Configuration;
    type Free = unsafe extern "C" fn(*mut Configuration);

    pub fn servers() -> Vec<IpAddr> {
        let mut found = Vec::new();
        // SAFETY: 两个符号由系统库导出，签名见 dnsinfo.h；返回的配置在释放前有效且只释放一次。
        // 结构按 4 字节对齐，逐字段用未对齐读取，不建立引用。
        unsafe {
            let copy = libc::dlsym(libc::RTLD_DEFAULT, c"dns_configuration_copy".as_ptr());
            let free = libc::dlsym(libc::RTLD_DEFAULT, c"dns_configuration_free".as_ptr());
            if copy.is_null() || free.is_null() {
                return found;
            }
            let copy = std::mem::transmute::<*mut c_void, Copy>(copy);
            let free = std::mem::transmute::<*mut c_void, Free>(free);
            let configuration = copy();
            if configuration.is_null() {
                return found;
            }
            let count = ptr::addr_of!((*configuration).resolver_count).read_unaligned();
            let resolvers = ptr::addr_of!((*configuration).resolvers).read_unaligned();
            for index in 0..count.max(0) as usize {
                collect(resolvers.add(index).read_unaligned(), &mut found);
            }
            free(configuration);
        }
        found
    }

    /// SAFETY: `resolver` 指向仍然有效的系统配置。
    unsafe fn collect(resolver: *const Resolver, found: &mut Vec<IpAddr>) {
        unsafe {
            // 只对特定域名生效的补充解析器不处理普通查询。
            let scoped = !ptr::addr_of!((*resolver).domain).read_unaligned().is_null();
            let usable = ptr::addr_of!((*resolver).reach_flags).read_unaligned() & USABLE != 0;
            if scoped || !usable {
                return;
            }
            let port = ptr::addr_of!((*resolver).port).read_unaligned();
            let count = ptr::addr_of!((*resolver).nameserver_count).read_unaligned();
            let nameservers = ptr::addr_of!((*resolver).nameservers).read_unaligned();
            for index in 0..count.max(0) as usize {
                let address = nameservers.add(index).read_unaligned();
                let (ip, own) = match i32::from((*address).sa_family) {
                    libc::AF_INET => {
                        let address = address.cast::<libc::sockaddr_in>().read_unaligned();
                        (IpAddr::V4(Ipv4Addr::from(u32::from_be(address.sin_addr.s_addr))), address.sin_port)
                    }
                    libc::AF_INET6 => {
                        let address = address.cast::<libc::sockaddr_in6>().read_unaligned();
                        (IpAddr::V6(Ipv6Addr::from(address.sin6_addr.s6_addr)), address.sin6_port)
                    }
                    _ => continue,
                };
                let port = [u16::from_be(own), port].into_iter().find(|port| *port != 0).unwrap_or(DNS_PORT);
                if port == DNS_PORT {
                    found.push(ip);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_nameserver_lines_only() {
        let text = "# comment\nnameserver 192.0.2.1\n nameserver\tfe80::1%eth0 trailing\nsearch example.test\n\
                    options ndots:2\nnameserver not-an-ip\nnameserver 2001:db8::53\n";
        let expected: Vec<IpAddr> =
            ["192.0.2.1", "fe80::1", "2001:db8::53"].iter().map(|ip| ip.parse().unwrap()).collect();
        assert_eq!(parse(text), expected);
    }
}
