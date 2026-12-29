//! 系统当前使用的 DNS 服务器。
//!
//! 同时启用独立 DNS 代理与 TUN 时，物理网络的解析端点必须排除在隧道之外，漏掉一个就可能让它的
//! 查询回到隧道形成循环。换网后列表会变，每次都重新读取。

use std::net::IpAddr;
use wataru_base::addr::split_zone;

/// 去重后的服务器地址，不含 zone。使用非标准端口的服务器不受系统 DNS 代理接管，不在此列。
pub fn system_resolvers() -> Vec<IpAddr> {
    // 系统快照可用但没有可用的 53 端点时，不能从缺少端口和可达性信息的文件补回。
    let found = servers().unwrap_or_else(|| {
        let text = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
        parse(&text)
    });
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
fn servers() -> Option<Vec<IpAddr>> {
    None
}

#[cfg(target_os = "macos")]
use dnsinfo::servers;

/// `/etc/resolv.conf` 只反映主解析器。多个网络服务或 VPN 并存时，完整列表要从系统配置库读取。
#[cfg(any(target_os = "macos", test))]
mod dnsinfo {
    use std::{
        ffi::{c_char, c_void},
        net::{IpAddr, Ipv4Addr, Ipv6Addr},
        ptr,
    };

    /// `kSCNetworkReachabilityFlagsReachable` 与 `kSCNetworkReachabilityFlagsConnectionOnTraffic`。
    const USABLE: u32 = 1 << 1 | 1 << 3;
    const DNS_PORT: u16 = 53;

    // configd/dnsinfo/dnsinfo.h：按 4 字节对齐，指针占 8 字节。dns_resolver_t 只读到 reach_flags。
    #[repr(C, packed(4))]
    #[cfg_attr(test, derive(Default))]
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
    #[cfg_attr(test, derive(Default))]
    struct Configuration {
        resolver_count: i32,
        resolvers: *const *const Resolver,
        scoped_count: i32,
        scoped: *const *const Resolver,
        generation: u64,
        service_count: i32,
        service_specific: *const *const Resolver,
        version: u32,
    }

    #[cfg(target_os = "macos")]
    pub(super) fn servers() -> Option<Vec<IpAddr>> {
        type Copy = unsafe extern "C" fn() -> *mut Configuration;
        type Free = unsafe extern "C" fn(*mut Configuration);

        // SAFETY: 两个符号由系统库导出，签名见 dnsinfo.h；返回的配置在释放前有效且只释放一次。
        unsafe {
            let copy = libc::dlsym(libc::RTLD_DEFAULT, c"dns_configuration_copy".as_ptr());
            let free = libc::dlsym(libc::RTLD_DEFAULT, c"dns_configuration_free".as_ptr());
            if copy.is_null() || free.is_null() {
                return None;
            }
            let copy = std::mem::transmute::<*mut c_void, Copy>(copy);
            let free = std::mem::transmute::<*mut c_void, Free>(free);
            let configuration = copy();
            if configuration.is_null() {
                return None;
            }
            let found = addresses(configuration);
            free(configuration);
            Some(found)
        }
    }

    /// SAFETY: 配置及其列表在读取期间有效。指针数组也可能只按 4 字节对齐。
    unsafe fn addresses(configuration: *const Configuration) -> Vec<IpAddr> {
        let mut found = Vec::new();
        unsafe {
            let config = configuration.read_unaligned();
            // DNS 代理按流的原始目的地址直发，不限于未指定域名、接口或网络服务的查询。
            for (count, resolvers) in [
                (config.resolver_count, config.resolvers),
                (config.scoped_count, config.scoped),
                (config.service_count, config.service_specific),
            ] {
                for index in 0..count.max(0) as usize {
                    collect(resolvers.add(index).read_unaligned(), &mut found);
                }
            }
        }
        found
    }

    /// SAFETY: `resolver` 指向仍然有效的系统配置。
    unsafe fn collect(resolver: *const Resolver, found: &mut Vec<IpAddr>) {
        unsafe {
            let usable = ptr::addr_of!((*resolver).reach_flags).read_unaligned() & USABLE != 0;
            if !usable {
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

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::mem::offset_of;

        #[test]
        fn matches_the_64_bit_dnsinfo_abi() {
            // dnsinfo.h (DNSINFO_VERSION 20170629)：合成配置与读取代码共用定义，单靠回读不能发现错位。
            assert_eq!(size_of::<Configuration>(), 48);
            assert_eq!(offset_of!(Configuration, resolvers), 4);
            assert_eq!(offset_of!(Configuration, scoped), 16);
            assert_eq!(offset_of!(Configuration, service_specific), 36);
            assert_eq!(offset_of!(Resolver, nameservers), 12);
            assert_eq!(offset_of!(Resolver, port), 20);
            assert_eq!(offset_of!(Resolver, reach_flags), 72);
        }

        fn v4(last: u8, port: u16) -> libc::sockaddr_in {
            // SAFETY: sockaddr_in 的各字段允许全零；补齐当前平台的保留字段。
            let mut socket: libc::sockaddr_in = unsafe { std::mem::zeroed() };
            socket.sin_family = libc::AF_INET as _;
            socket.sin_addr.s_addr = u32::from_ne_bytes([192, 0, 2, last]);
            socket.sin_port = port.to_be();
            socket
        }

        #[test]
        fn dns_proxy_can_forward_to_supplemental_scoped_and_service_resolvers() {
            let primary = v4(1, 0);
            let split = v4(2, 53);
            let scoped = v4(3, 0);
            // SAFETY: sockaddr_in6 的各字段允许全零。
            let mut service: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
            service.sin6_family = libc::AF_INET6 as _;
            service.sin6_addr.s6_addr = "2001:db8::4".parse::<Ipv6Addr>().unwrap().octets();
            let servers = [
                ptr::from_ref(&primary).cast(),
                ptr::from_ref(&split).cast(),
                ptr::from_ref(&scoped).cast(),
                ptr::from_ref(&service).cast(),
            ];
            let [primary, mut split, scoped, service] = servers.each_ref().map(|server| Resolver {
                nameserver_count: 1,
                nameservers: server,
                reach_flags: 1 << 1,
                ..Resolver::default()
            });
            split.domain = c"office.test".as_ptr();
            let ordinary = [ptr::from_ref(&primary), ptr::from_ref(&split)];
            let scoped = ptr::from_ref(&scoped);
            let service = ptr::from_ref(&service);
            let config = Configuration {
                resolver_count: 2,
                resolvers: ordinary.as_ptr(),
                scoped_count: 1,
                scoped: &scoped,
                service_count: 1,
                service_specific: &service,
                ..Configuration::default()
            };
            // SAFETY: 各级指针均指向本作用域内的合成配置。
            let found = unsafe { addresses(&config) };
            let expected = ["192.0.2.1", "192.0.2.2", "192.0.2.3", "2001:db8::4"].map(|s| s.parse::<IpAddr>().unwrap());
            assert_eq!(found, expected);
        }

        #[test]
        fn skips_unreachable_resolvers_and_nonstandard_ports() {
            let sockets = [v4(5, 0), v4(6, 5353), v4(7, 53)];
            let servers = sockets.each_ref().map(|socket| ptr::from_ref(socket).cast());
            let offline = Resolver { nameserver_count: 1, nameservers: servers.as_ptr(), ..Resolver::default() };
            let on_traffic = Resolver {
                nameserver_count: 3,
                nameservers: servers.as_ptr(),
                reach_flags: 1 << 3,
                port: 5353,
                ..Resolver::default()
            };
            let custom = Resolver {
                nameserver_count: 1,
                nameservers: &servers[1],
                reach_flags: 1 << 1,
                port: 53,
                ..Resolver::default()
            };
            let resolvers = [ptr::from_ref(&offline), ptr::from_ref(&on_traffic), ptr::from_ref(&custom)];
            let config = Configuration { resolver_count: 3, resolvers: resolvers.as_ptr(), ..Configuration::default() };
            // SAFETY: 各级指针均指向本作用域内的合成配置。
            let found = unsafe { addresses(&config) };
            assert_eq!(found, ["192.0.2.7".parse::<IpAddr>().unwrap()]);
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
