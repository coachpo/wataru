//! 分域解析与虚拟地址：域名还原、直连解析、DNS 应答。
//!
//! 一个实例只服务一次接管，不把历史地址反向猜成域名，也不跨网络保存 DNS 应答。

use super::{
    Clock, Decide, Family, Refusal, Resolve,
    config::{Config, Upstream},
    leases::{Leases, Page},
};
use futures::{
    FutureExt,
    future::{LocalBoxFuture, WeakShared, ready},
};
use std::{borrow::Cow, cell::RefCell, collections::HashMap, net::IpAddr, rc::Rc, sync::LazyLock, time::Duration};
use wataru_base::{Abort, Fault, addr::is_ip};
use wataru_dns::{Context, Dns, Transport, wire::parse_query};
use wataru_policy::{
    address::{Range, coalesce, contains, format_ip, overlaps, parse_ip, parse_range},
    domains::{domain, matches_suffix},
};

const INVALID: Refusal = Refusal("invalid");
const LOOP: Refusal = Refusal("loop");
const OUTSIDE: Refusal = Refusal("outside");
const UNRESOLVED: Refusal = Refusal("dns_failed");

const IN: u16 = 1;
const SERVFAIL: u8 = 2;
const REFUSED: u8 = 5;

/// 虚拟地址池。
static POOLS: LazyLock<Vec<Range>> = LazyLock::new(|| ranges(&["198.18.0.0/15", "fd7a:7761:7461:7275::/64"]));
/// 不能作为业务目标，也不能作为解析器的地址。
static RESERVED: LazyLock<Vec<Range>> = LazyLock::new(|| {
    ranges(&["0.0.0.0/8", "127.0.0.0/8", "169.254.0.0/16", "224.0.0.0/3", "::", "::1", "fe80::/10", "ff00::/8"])
});
/// 只在本地网络有意义的后缀，不能接管。
const SPECIAL: [&str; 6] = ["local", "lan", "internal", "localhost", "invalid", "arpa"];

fn ranges(texts: &[&str]) -> Vec<Range> {
    coalesce(texts.iter().map(|text| parse_range(text).expect("内置网段格式正确")).collect())
}

/// 还原出的连接目标。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    /// 域名，或地址的规范文本。
    pub host: String,
    pub address: Option<IpAddr>,
    /// 预览域名时没有地址族。
    pub family: Option<Family>,
}

pub struct Names {
    fake_ip: bool,
    /// 接管的域名后缀。
    suffixes: Vec<String>,
    /// 其中不分配虚拟地址的部分。
    bypass: Vec<String>,
    /// 接管的真实网段。
    included: Vec<Range>,
    /// 必须留在接管之外的地址。
    excluded: Vec<Range>,
    local: Rc<[IpAddr]>,
    custom: Rc<[IpAddr]>,
    routes: Vec<(String, Upstream)>,
    fallback: Upstream,
    ttl: u32,
    leases: Leases,
    synthetic: Dns<()>,
    resolve: Resolve,
    pending: Rc<RefCell<Pending>>,
}

/// 同名同族的并发解析共享一次查询。
#[derive(Default)]
struct Pending {
    /// 清理一次就进入下一代，不接纳上一代仍在途的结果。
    generation: u64,
    lookups: HashMap<(String, Family), WeakShared<Lookup>>,
}

type Lookup = LocalBoxFuture<'static, Option<Vec<IpAddr>>>;

/// 登记跟随共享查询，而不是某个等待者。上游应答或所有等待者离开时都要注销。
struct Registration {
    pending: Rc<RefCell<Pending>>,
    generation: u64,
    key: (String, Family),
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut pending = self.pending.borrow_mut();
        if pending.generation == self.generation {
            pending.lookups.remove(&self.key);
        }
    }
}

impl Names {
    pub fn new(config: &Config, clock: &Clock, resolve: Resolve) -> Decide<Self> {
        let dns = &config.dns;
        let is_bounded = (5..=3600).contains(&dns.ttl)
            && (256..=65_532).contains(&dns.pool_size)
            && dns.upstreams.len() <= 8
            && dns.rules.len() <= 128
            && dns.exclude.len() <= 128;
        if !is_bounded {
            return Err(INVALID);
        }
        let name = |text: &str| domain(text).map(Cow::into_owned).map_err(|_| INVALID);
        let range = |text: &String| parse_range(text).map_err(|_| INVALID);
        let within = |name: &str, suffixes: &[String]| suffixes.iter().any(|suffix| matches_suffix(name, suffix));

        let suffixes = if config.fake_ip { &config.domains[..] } else { &[] };
        let suffixes = suffixes.iter().map(|text| name(text.strip_prefix('.').unwrap_or(text)));
        let suffixes: Vec<String> = suffixes.collect::<Decide<_>>()?;
        if suffixes
            .iter()
            .any(|name| !name.contains('.') || SPECIAL.iter().any(|special| matches_suffix(name, special)))
        {
            return Err(INVALID);
        }
        let bypass: Vec<String> = dns.exclude.iter().map(|text| name(text)).collect::<Decide<_>>()?;
        // 排除整个接管范围等于没有接管，只能排除其中的子域或无关的名称。
        if suffixes.iter().any(|suffix| within(suffix, &bypass)) {
            return Err(INVALID);
        }

        let included = coalesce(config.networks.iter().map(range).collect::<Decide<_>>()?);
        let mut excluded = Vec::new();
        for item in &config.exclude {
            if item.contains('/') || is_ip(item) {
                excluded.push(range(item)?);
            } else if within(&name(item)?, &suffixes) {
                return Err(LOOP);
            }
        }
        let excluded = coalesce(excluded);
        if overlaps(&included, &RESERVED)
            || overlaps(&included, &POOLS)
            || overlaps(&included, &excluded)
            || config.fake_ip && overlaps(&excluded, &POOLS)
        {
            return Err(LOOP);
        }

        let resolver = |text: &String| {
            let address = parse_ip(text).filter(|_| !text.contains('%'));
            address.filter(|address| is_outside(&included, *address))
        };
        let custom: Option<Rc<[IpAddr]>> = dns.upstreams.iter().map(resolver).collect();
        let custom = custom.ok_or(INVALID)?;
        let local = config.physical_dns.iter().filter_map(resolver).collect();
        let routes = dns.rules.iter().map(|rule| Ok((name(&rule.suffix)?, rule.mode)));
        let routes: Vec<_> = routes.collect::<Decide<_>>()?;
        let is_custom = |mode: &Upstream| *mode == Upstream::Custom;
        if custom.is_empty() && (is_custom(&dns.mode) || routes.iter().any(|(_, mode)| is_custom(mode))) {
            return Err(INVALID);
        }
        Ok(Self {
            fake_ip: config.fake_ip,
            suffixes,
            bypass,
            included,
            excluded,
            local,
            custom,
            routes,
            fallback: dns.mode,
            ttl: dns.ttl,
            leases: Leases::new(dns.ttl, dns.pool_size, clock.now.clone()),
            // 应答在本机生成，不会等待。
            synthetic: Dns::new(Duration::from_secs(5)),
            resolve,
            pending: Rc::default(),
        })
    }

    fn is_selected(&self, host: &str) -> bool {
        self.suffixes.iter().any(|suffix| matches_suffix(host, suffix))
    }

    fn is_bypassed(&self, host: &str) -> bool {
        self.bypass.iter().any(|suffix| matches_suffix(host, suffix))
    }

    /// 这个域名直连时由谁解析。
    pub fn upstream(&self, host: &str) -> Upstream {
        let route = self.routes.iter().find(|(suffix, _)| matches_suffix(host, suffix));
        route.map_or(self.fallback, |(_, mode)| *mode)
    }

    /// 连接的目标地址对应的业务目标。
    pub fn identify(&self, address: IpAddr) -> Decide<Target> {
        let address = address.to_canonical();
        if contains(&RESERVED, address) || contains(&self.excluded, address) {
            return Err(LOOP);
        }
        let family = Some(Family::of(address));
        if contains(&POOLS, address) {
            return Ok(Target { host: self.leases.identify(address)?, address: None, family });
        }
        if !contains(&self.included, address) {
            return Err(OUTSIDE);
        }
        Ok(Target { host: format_ip(address), address: Some(address), family })
    }

    /// 预览时用户直接给出的目标。
    pub fn preview(&self, host: &str) -> Decide<Target> {
        if is_ip(host) {
            return self.identify(parse_ip(host).filter(|_| !host.contains('%')).ok_or(INVALID)?);
        }
        let host = domain(host).map_err(|_| INVALID)?;
        if !self.is_selected(&host) || self.is_bypassed(&host) {
            return Err(OUTSIDE);
        }
        Ok(Target { host: host.into_owned(), address: None, family: None })
    }

    /// 在物理网络上解析接管范围内的域名，返回首个可用的地址。
    pub async fn physical(&self, host: &str, family: Family) -> Decide<IpAddr> {
        let servers = match self.upstream(host) {
            Upstream::Proxy => return Err(UNRESOLVED),
            Upstream::Custom => &self.custom,
            Upstream::Local => &self.local,
        };
        if !self.is_selected(host) || servers.is_empty() {
            return Err(UNRESOLVED);
        }
        let key = (host.to_owned(), family);
        let (generation, joined) = {
            let pending = self.pending.borrow();
            (pending.generation, pending.lookups.get(&key).and_then(WeakShared::upgrade))
        };
        let lookup = joined.unwrap_or_else(|| {
            let registration = Registration { pending: self.pending.clone(), generation, key: key.clone() };
            let resolve = (self.resolve)(host.to_owned(), family, servers.clone());
            let lookup = async move {
                let _registration = registration;
                resolve.await
            }
            .boxed_local()
            .shared();
            self.pending.borrow_mut().lookups.insert(key, lookup.downgrade().expect("查询尚未开始"));
            lookup
        });
        let found = lookup.await;
        if self.pending.borrow().generation != generation {
            return Err(UNRESOLVED);
        }
        let is_usable = |address: &IpAddr| {
            Family::of(*address) == family
                && is_outside(&self.included, *address)
                && !contains(&self.excluded, *address)
        };
        let addresses = found.ok_or(UNRESOLVED)?;
        addresses.into_iter().map(|address| address.to_canonical()).find(is_usable).ok_or(LOOP)
    }

    /// 应答一条发给虚拟解析器的查询。`is_direct` 判断现行规则是否允许把真实地址交给系统。
    pub async fn query(&self, packet: &[u8], is_direct: impl Fn(&str) -> bool) -> Decide<Vec<u8>> {
        if !self.fake_ip {
            return Err(OUTSIDE);
        }
        let query = parse_query(packet).map_err(|_| INVALID)?;
        let host = domain(&query.question.host).map_err(|_| INVALID)?;
        if !self.is_selected(&host) || query.class != IN {
            return Err(OUTSIDE);
        }
        let family = match query.kind {
            1 => Some(Family::V4),
            28 => Some(Family::V6),
            _ => None,
        };
        if !self.is_bypassed(&host) {
            return self.synthesize(packet, &host, family).await;
        }
        // 此时还没有流的归属。只允许明确直连且不受其他规则影响的子域离开虚拟地址池；
        // 不缓存这一真实地址，也不把它绑定到日后的连接。
        let is_permitted = || self.upstream(&host) != Upstream::Proxy && is_direct(&host);
        if !is_permitted() {
            return Ok(reply(packet, REFUSED, None));
        }
        let Some(family) = family else { return Ok(reply(packet, 0, None)) };
        Ok(match self.physical(&host, family).await {
            // 等待期间规则可能已经改变，旧许可得到的地址不能交给新规则。
            Ok(address) if is_permitted() => reply(packet, 0, Some((address, 0))),
            // 上游错误必须向请求方报告，不能回到其他解析器。
            _ => reply(packet, SERVFAIL, None),
        })
    }

    /// 以虚拟地址应答。有效期内重复的查询由应答缓存回答，不延长租约。
    async fn synthesize(&self, packet: &[u8], host: &str, family: Option<Family>) -> Decide<Vec<u8>> {
        let resolver = Context { host: "", port: 53, protocol: Transport::Udp, app: None, component: None };
        let exchange = |_, _, ()| {
            let address = family.map(|family| self.leases.allocate(host, family)).transpose();
            let answer = address.map(|address| reply(packet, 0, address.map(|address| (address, self.ttl))));
            ready(answer.map(Into::into).map_err(|Refusal(reason)| Fault::plain(reason)))
        };
        let answer = self.synthetic.answer(packet, &resolver, &Abort::new(), |_| Ok(()), exchange).await;
        // 查询已经校验过，只可能是地址用尽。
        answer.map(Vec::from).map_err(|_| Refusal("stale_fake"))
    }

    pub fn page(&self, offset: usize) -> Page {
        self.leases.page(offset)
    }

    /// 清空虚拟地址和应答缓存。在途的解析结果不再采用，已经选定的目标不受影响。
    pub fn clear(&self) {
        let pending = &mut *self.pending.borrow_mut();
        pending.generation += 1;
        pending.lookups.clear();
        self.synthetic.invalidate();
        self.leases.clear();
    }
}

/// 既不在接管范围内，也不是虚拟地址或保留地址。
fn is_outside(included: &[Range], address: IpAddr) -> bool {
    !contains(included, address) && !contains(&POOLS, address) && !contains(&RESERVED, address)
}

/// 只含一个地址，或者没有记录的应答。`packet` 必须是已经校验的查询。
fn reply(packet: &[u8], code: u8, answer: Option<(IpAddr, u32)>) -> Vec<u8> {
    let mut end = 12;
    while packet[end] != 0 {
        end += 1 + usize::from(packet[end]);
    }
    let mut reply = packet[..end + 5].to_vec();
    // 保留请求者的递归标志，声明可以递归。
    reply[2] = 0x80 | packet[2] & 1;
    reply[3] = 0x80 | code;
    reply[6..12].fill(0);
    if let Some((address, ttl)) = answer {
        let (kind, data) = match address {
            IpAddr::V4(address) => (1, address.octets().to_vec()),
            IpAddr::V6(address) => (28, address.octets().to_vec()),
        };
        reply[7] = 1;
        reply.extend([0xc0, 12, 0, kind, 0, 1]);
        reply.extend(ttl.to_be_bytes());
        reply.extend((data.len() as u16).to_be_bytes());
        reply.extend(data);
    }
    reply
}
