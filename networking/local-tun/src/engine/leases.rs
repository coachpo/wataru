//! 虚拟地址的租约与缓存管理。

use super::{Decide, Family, Refusal, files::Stamp, random};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    fs,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    os::unix::fs::MetadataExt,
    path::PathBuf,
    rc::Rc,
};
use wataru_policy::address::format_ip;

/// 地址池里的第一个可分配地址。更低的几个留给虚拟解析器和接口自身。
const FIRST4: Ipv4Addr = Ipv4Addr::new(198, 18, 0, 3);
const FIRST6: Ipv6Addr = Ipv6Addr::new(0xfd7a, 0x7761, 0x7461, 0x7275, 0, 0, 0, 3);
/// 每个地址族可以分配的地址数，由较小的 `198.18.0.0/15` 决定。
const CAPACITY: u32 = (1 << 17) - 4;
/// 一页最多列出的租约数。
const PAGE: usize = 32;

/// 虚拟地址与域名的对应。
///
/// 过期或清理不撤销已经选定的目标，也不把旧地址转给其他域名。地址分配完之后拒绝新名称，直到本次接管结束：
/// 从头复用会把迟到的连接交给错误的目标。
pub struct Leases {
    /// 有效期，毫秒。
    ttl: f64,
    /// 每个地址族同时有效的上限。
    limit: usize,
    now: Rc<dyn Fn() -> f64>,
    state: RefCell<State>,
}

struct State {
    v4: Pool,
    v6: Pool,
    /// 按到期的先后排列。有效期相同，续期移到末尾，因此次序就是续期的次序。
    live: BTreeMap<u64, Lease>,
    /// 每个有效地址在 `live` 中的键。
    order: HashMap<IpAddr, u64>,
    renewals: u64,
}

struct Pool {
    /// 分配的起点，每次接管不同。
    offset: u32,
    /// 已经分配的地址数。
    issued: u32,
    count: usize,
    /// 过期之后仍然保留：同一个域名再次出现时得到同一个地址。
    addresses: HashMap<String, IpAddr>,
}

struct Lease {
    host: String,
    address: IpAddr,
    expires: f64,
}

/// 一页租约。
pub struct Page {
    pub total: usize,
    pub offset: usize,
    pub entries: Vec<Value>,
}

impl Leases {
    pub fn new(ttl: u32, limit: usize, now: Rc<dyn Fn() -> f64>) -> Self {
        let pool = || Pool {
            offset: (u64::from_ne_bytes(random()) % u64::from(CAPACITY)) as u32,
            issued: 0,
            count: 0,
            addresses: HashMap::new(),
        };
        let state = State { v4: pool(), v6: pool(), live: BTreeMap::new(), order: HashMap::new(), renewals: 0 };
        Self { ttl: f64::from(ttl) * 1000.0, limit, now, state: RefCell::new(state) }
    }

    /// 域名在这个地址族的虚拟地址，并重新计算有效期。
    pub fn allocate(&self, host: &str, family: Family) -> Decide<IpAddr> {
        let time = (self.now)();
        let state = &mut *self.state.borrow_mut();
        state.expire(time);
        let State { v4, v6, live, order, renewals } = state;
        let pool = if family == Family::V4 { v4 } else { v6 };
        let known = pool.addresses.get(host).copied();
        let renewed = known.and_then(|address| order.remove(&address));
        let address = if let Some(key) = renewed {
            live.remove(&key).expect("有效地址都有租约").address
        } else {
            if pool.count >= self.limit {
                return Err(Refusal("stale_fake"));
            }
            let address = match known {
                Some(address) => address,
                None => pool.issue(host, family).ok_or(Refusal("stale_fake"))?,
            };
            pool.count += 1;
            address
        };
        *renewals += 1;
        order.insert(address, *renewals);
        live.insert(*renewals, Lease { host: host.to_owned(), address, expires: time + self.ttl });
        Ok(address)
    }

    pub fn identify(&self, address: IpAddr) -> Decide<String> {
        let state = &mut *self.state.borrow_mut();
        state.expire((self.now)());
        let lease = state.order.get(&address).map(|key| &state.live[key]);
        lease.map(|lease| lease.host.clone()).ok_or(Refusal("stale_fake"))
    }

    pub fn page(&self, offset: usize) -> Page {
        let time = (self.now)();
        let state = &mut *self.state.borrow_mut();
        state.expire(time);
        let entries = state.live.values().skip(offset).take(PAGE).map(|lease| {
            let ttl = ((lease.expires - time) / 1000.0).ceil() as u32;
            json!({ "host": lease.host, "ip": format_ip(lease.address), "ttl": ttl })
        });
        Page { total: state.live.len(), offset, entries: entries.collect() }
    }

    /// 清空全部租约。用过的地址不再分配。
    pub fn clear(&self) {
        let State { v4, v6, live, order, .. } = &mut *self.state.borrow_mut();
        live.clear();
        order.clear();
        for pool in [v4, v6] {
            pool.count = 0;
            pool.addresses.clear();
        }
    }
}

impl State {
    fn expire(&mut self, time: f64) {
        while let Some(first) = self.live.first_entry()
            && first.get().expires <= time
        {
            let lease = first.remove();
            self.order.remove(&lease.address);
            let pool = if lease.address.is_ipv4() { &mut self.v4 } else { &mut self.v6 };
            pool.count -= 1;
        }
    }
}

impl Pool {
    fn issue(&mut self, host: &str, family: Family) -> Option<IpAddr> {
        if self.issued == CAPACITY {
            return None;
        }
        let index = (self.offset + self.issued) % CAPACITY;
        self.issued += 1;
        let address = match family {
            Family::V4 => IpAddr::from(Ipv4Addr::from_bits(FIRST4.to_bits() + index)),
            Family::V6 => IpAddr::from(Ipv6Addr::from_bits(FIRST6.to_bits() + u128::from(index))),
        };
        self.addresses.insert(host.to_owned(), address);
        Some(address)
    }
}

/// 控制台查看或清理缓存的请求。
///
/// 文件只传动作、请求号和分页，由控制台原子替换；应答始终走本次会话的管道，不落盘。
pub struct Control {
    file: PathBuf,
    observed: Option<Stamp>,
    last: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Command {
    pub serial: u32,
    pub action: Operation,
    #[serde(default)]
    pub offset: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Operation {
    List,
    Clear,
}

impl Control {
    pub fn new(file: PathBuf) -> Self {
        Self { file, observed: None, last: None }
    }

    /// 尚未处理过的请求。损坏、已撤销或不属于本用户的文件都忽略。
    pub fn poll(&mut self) -> Option<Command> {
        let metadata = fs::symlink_metadata(&self.file).ok()?;
        if !metadata.is_file() || metadata.uid() != rustix::process::getuid().as_raw() || metadata.size() > 256 {
            return None;
        }
        let stamp = Stamp::of(&metadata);
        if self.observed.replace(stamp) == Some(stamp) {
            return None;
        }
        let command: Command = serde_json::from_slice(&fs::read(&self.file).ok()?).ok()?;
        let is_valid = (1..=i32::MAX as u32).contains(&command.serial) && command.offset <= 131_064;
        if !is_valid || self.last == Some(command.serial) {
            return None;
        }
        self.last = Some(command.serial);
        Some(command)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn fresh() -> Leases {
        Leases::new(30, 256, Rc::new(|| 0.0))
    }

    /// 分配完整个地址池之后不从头复用，清理也不能让用过的地址重新可用。
    #[test]
    fn addresses_run_out_instead_of_being_reused() {
        for (family, last, first) in [
            (Family::V4, "198.19.255.254", "198.18.0.3"),
            (Family::V6, "fd7a:7761:7461:7275::1:fffe", "fd7a:7761:7461:7275::3"),
        ] {
            let leases = fresh();
            let advance = |offset, issued| {
                let State { v4, v6, .. } = &mut *leases.state.borrow_mut();
                let pool = if family == Family::V4 { v4 } else { v6 };
                (pool.offset, pool.issued) = (offset, issued);
            };
            advance(CAPACITY - 1, 0);
            assert_eq!(leases.allocate("a.test", family).unwrap().to_string(), last);
            assert_eq!(leases.allocate("b.test", family).unwrap().to_string(), first);
            advance(0, CAPACITY - 1);
            assert_eq!(leases.allocate("c.test", family).unwrap().to_string(), last);
            for _ in 0..2 {
                assert_eq!(leases.allocate("d.test", family), Err(Refusal("stale_fake")));
                leases.clear();
            }
        }
    }

    /// 每次接管从不同的位置开始，上一次的迟到连接不容易碰上新的分配。
    #[test]
    fn each_session_starts_somewhere_else() {
        let starts: HashSet<_> = (0..8).map(|_| fresh().allocate("app.test", Family::V4).unwrap()).collect();
        assert!(starts.len() > 1);
    }
}
