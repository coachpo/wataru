//! TCP 拨号。

use crate::{
    abort::Abort,
    addr::Target,
    clock::within,
    fault::{Fault, Result},
    listener::without_listener,
    resolve::{Addresses, Lookup, Resolver, literal},
    sock::tune,
};
use std::{
    future::Future,
    net::SocketAddr,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tokio::net::TcpStream;

/// 域名有多个地址时，除最后一个外每个最多等待的时间。首个地址不通不能耗尽整个期限。
const ATTEMPT: Duration = Duration::from_millis(500);

pub struct Dial<'a, L = Resolver> {
    pub target: &'a Target,
    pub timeout: Duration,
    pub resolver: &'a L,
    /// 与监听同端口时剔除自指的候选。
    pub avoid: Option<&'a Target>,
    pub signal: &'a Abort,
}

impl<L: Lookup> Dial<'_, L> {
    /// 一个期限覆盖排队、解析和全部地址。解析中到期会标注 `DNS`，不能当成连接失败。
    pub async fn connect(&self) -> Result<TcpStream> {
        let resolving = AtomicBool::new(false);
        within(self.timeout, self.open(&resolving)).await.unwrap_or_else(|| {
            let fault = Fault::timed_out(format!("{} 连接超时（{}ms）", plain(self.target), self.timeout.as_millis()));
            Err(if resolving.load(Ordering::Relaxed) { fault.at("DNS") } else { fault })
        })
    }

    /// 不设期限的连接，供把后续握手计入同一期限的调用方使用。`resolving` 标出当前是否在解析。
    pub async fn open(&self, resolving: &AtomicBool) -> Result<TcpStream> {
        self.signal
            .attempt(async {
                let addresses = match literal(&self.target.host) {
                    Some(address) => vec![address],
                    None => {
                        resolving.store(true, Ordering::Relaxed);
                        let found = self.resolver.resolve(&self.target.host, self.signal).await?;
                        resolving.store(false, Ordering::Relaxed);
                        match self.avoid {
                            Some(listener) => without_listener(listener, found)?,
                            None => found,
                        }
                    }
                };
                let stream = connect_any(addresses, self.target.port, TcpStream::connect).await?;
                tune(&stream);
                Ok(stream)
            })
            .await
    }
}

/// 日志沿用 `host:port`，IPv6 不加方括号。
fn plain(target: &Target) -> String {
    format!("{}:{}", target.host, target.port)
}

/// 两族交替、去重后逐个尝试。全部失败时返回首个地址的错误：它决定应答码以及自动模式能否转代理。
async fn connect_any<T, F>(addresses: Addresses, port: u16, connect: impl Fn(SocketAddr) -> F) -> Result<T>
where
    F: Future<Output = std::io::Result<T>>,
{
    let order = interleave(addresses);
    let last = order.len().saturating_sub(1);
    let mut first = None;
    for (index, mut address) in order.into_iter().enumerate() {
        address.set_port(port);
        let result = if index == last { Some(connect(address).await) } else { within(ATTEMPT, connect(address)).await };
        let shown = format!("{}:{port}", crate::listener::address_text(&address));
        let fault = match result {
            Some(Ok(stream)) => return Ok(stream),
            Some(Err(error)) => Fault::syscall("connect", &error, shown),
            None => Fault::timed_out(format!("connect ETIMEDOUT {shown}")),
        };
        first.get_or_insert(fault);
    }
    Err(first.unwrap_or_else(|| Fault::new("ENOTFOUND", "没有可用地址")))
}

fn interleave(addresses: Addresses) -> Addresses {
    let mut unique = Addresses::new();
    for address in addresses {
        if !unique.contains(&address) {
            unique.push(address);
        }
    }
    let lead = unique.first().is_some_and(SocketAddr::is_ipv6);
    let (first, second): (Addresses, Addresses) = unique.into_iter().partition(|address| address.is_ipv6() == lead);
    let (mut first, mut second) = (first.into_iter(), second.into_iter());
    let mut order = Addresses::new();
    loop {
        let pair = (first.next(), second.next());
        if pair == (None, None) {
            return order;
        }
        order.extend(pair.0);
        order.extend(pair.1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::Tick;
    use std::{io, sync::Mutex};

    fn addresses(list: &[&str]) -> Addresses {
        list.iter().map(|ip| SocketAddr::new(ip.parse().unwrap(), 0)).collect()
    }

    #[test]
    fn alternates_families_starting_with_the_first_result() {
        let order = interleave(addresses(&["::1", "::1", "::2", "192.0.2.1", "192.0.2.2", "192.0.2.3"]));
        assert_eq!(order, addresses(&["::1", "192.0.2.1", "::2", "192.0.2.2", "192.0.2.3"]));
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_address_only_costs_one_attempt() {
        let started = Tick::now();
        let tried = Mutex::new(Vec::new());
        let result = connect_any(addresses(&["2001:db8::1", "192.0.2.1"]), 80, |address| {
            tried.lock().unwrap().push(address);
            async move { if address.is_ipv6() { std::future::pending().await } else { Ok(address.port()) } }
        })
        .await;
        assert_eq!(result, Ok(80));
        assert_eq!(started.elapsed(), ATTEMPT);
        assert_eq!(tried.into_inner().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn the_first_address_decides_the_reported_error() {
        let codes = [("2001:db8::1", libc::ENETUNREACH), ("192.0.2.1", libc::ECONNREFUSED)];
        let result = connect_any::<(), _>(addresses(&["2001:db8::1", "192.0.2.1"]), 80, |address| async move {
            let code = codes.iter().find(|(ip, _)| address.ip().to_string() == *ip).unwrap().1;
            Err(io::Error::from_raw_os_error(code))
        })
        .await;
        assert_eq!(result.unwrap_err().code(), "ENETUNREACH");
    }

    #[tokio::test]
    async fn expiry_during_resolution_is_not_a_connection_failure() {
        let resolver = Resolver::with_lookup(Duration::ZERO, |_, _| {
            std::thread::sleep(Duration::from_millis(200));
            Ok(addresses(&["127.0.0.1"]))
        });
        let target = Target::new("slow.test", 9);
        let dial = Dial {
            target: &target,
            timeout: Duration::from_millis(20),
            resolver: &resolver,
            avoid: None,
            signal: &Abort::new(),
        };
        let fault = dial.connect().await.unwrap_err();
        assert_eq!((fault.code(), fault.stage.as_deref()), ("ETIMEDOUT", Some("DNS")));
        assert_eq!(fault.to_string(), "slow.test:9 连接超时（20ms）");
    }
}
