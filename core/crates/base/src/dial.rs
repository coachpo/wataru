//! TCP 拨号。

use crate::{
    abort::Abort,
    addr::Target,
    clock::{Tick, until, within},
    fault::{Fault, Result},
    listener::without_listener,
    resolve::{Addresses, Lookup, Resolver, literal},
    sock::tune,
};
use std::{future::Future, net::SocketAddr, time::Duration};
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
        self.connect_until(Tick::now() + self.timeout).await
    }

    /// 同 [`Self::connect`]，但本次拨号还受调用方总期限约束。
    pub async fn connect_until(&self, deadline: Tick) -> Result<TcpStream> {
        let mut resolving = false;
        let deadline = deadline.min(Tick::now() + self.timeout);
        let work = until(deadline, self.dial(deadline, &mut resolving));
        let stream = self.signal.run(work).await?.transpose()?.flatten();
        stream.ok_or_else(|| {
            let fault = Fault::timed_out(format!("{} 连接超时（{}ms）", plain(self.target), self.timeout.as_millis()));
            if resolving { fault.at("DNS") } else { fault }
        })
    }

    /// 与后续握手共用调用方的总期限，不另行计时。首次拨号前期限已到时返回 `None`。
    pub async fn open(&self, deadline: Tick) -> Result<Option<TcpStream>> {
        self.signal.attempt(self.dial(deadline, &mut false)).await
    }

    async fn dial(&self, deadline: Tick, resolving: &mut bool) -> Result<Option<TcpStream>> {
        let addresses = match literal(&self.target.host) {
            Some(address) => vec![address],
            None => {
                *resolving = true;
                if Tick::now() >= deadline {
                    return Ok(None);
                }
                let found = match self.resolver.resolve(&self.target.host, self.signal, deadline).await {
                    // 排队耗尽的仍是本次拨号的预算，沿用调用方的阶段和超时错误。
                    Err(fault) if fault.is(crate::fault::TIMED_OUT) && Tick::now() >= deadline => return Ok(None),
                    result => result?,
                };
                match self.avoid {
                    Some(listener) => without_listener(listener, found)?,
                    None => found,
                }
            }
        };
        let stream = connect_any(addresses, self.target.port, deadline, self.signal, |address| {
            // 尚未尝试过 TCP 时，解析耗尽预算不能触发自动转代理。
            *resolving = false;
            TcpStream::connect(address)
        })
        .await?;
        if let Some(stream) = &stream {
            tune(stream);
        }
        Ok(stream)
    }
}

/// 日志沿用 `host:port`，IPv6 不加方括号。
fn plain(target: &Target) -> String {
    format!("{}:{}", target.host, target.port)
}

/// 两族交替、去重后逐个尝试。全部失败时返回首个地址的错误：它决定应答码以及自动模式能否转代理。
async fn connect_any<T, F>(
    addresses: Addresses,
    port: u16,
    deadline: Tick,
    signal: &Abort,
    mut connect: impl FnMut(SocketAddr) -> F,
) -> Result<Option<T>>
where
    F: Future<Output = std::io::Result<T>>,
{
    let order = interleave(addresses);
    let last = order.len().saturating_sub(1);
    let mut first = None;
    for (index, mut address) in order.into_iter().enumerate() {
        // 外层定时器优先取走就绪的结果，但恢复轮询时不能因此再发起连接。
        signal.check()?;
        if Tick::now() >= deadline {
            return first.map_or(Ok(None), Err);
        }
        address.set_port(port);
        let result = if index == last { Some(connect(address).await) } else { within(ATTEMPT, connect(address)).await };
        let shown = format!("{}:{port}", crate::listener::address_text(&address));
        let fault = match result {
            Some(Ok(stream)) => return Ok(Some(stream)),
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
    use crate::clock::with_deadline;
    use std::io;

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
        let mut tried = Vec::new();
        let candidates = addresses(&["2001:db8::1", "192.0.2.1"]);
        let result = connect_any(candidates, 80, started + ATTEMPT * 2, &Abort::new(), |address| {
            tried.push(address);
            async move { if address.is_ipv6() { std::future::pending().await } else { Ok(address.port()) } }
        })
        .await;
        assert_eq!(result, Ok(Some(80)));
        assert_eq!(started.elapsed(), ATTEMPT);
        assert_eq!(tried.len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn an_expired_attempt_cannot_start_another_at_the_overall_deadline() {
        let mut tried = Vec::new();
        let connect = |address: SocketAddr| {
            tried.push(address.ip());
            async move { if address.is_ipv6() { std::future::pending().await } else { Ok(()) } }
        };
        let signal = Abort::new();
        let candidates = addresses(&["2001:db8::1", "192.0.2.1"]);
        let result = with_deadline(ATTEMPT, |deadline| connect_any(candidates, 80, deadline, &signal, connect)).await;
        assert_eq!(tried.len(), 1);
        assert_eq!(result.unwrap().unwrap_err().code(), "ETIMEDOUT");
    }

    #[tokio::test(start_paused = true)]
    async fn a_ready_connection_still_wins_at_the_overall_deadline() {
        let signal = Abort::new();
        let candidates = addresses(&["2001:db8::1", "192.0.2.1"]);
        let connect = |address: SocketAddr| async move {
            crate::clock::sleep(ATTEMPT).await;
            Ok(address)
        };
        let result = with_deadline(ATTEMPT, |deadline| connect_any(candidates, 80, deadline, &signal, connect)).await;
        assert_eq!(result, Some(Ok(Some("[2001:db8::1]:80".parse().unwrap()))));
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_at_the_deadline_cannot_start_tcp_or_enable_proxy_fallback() {
        struct Late {
            cancel: bool,
        }
        impl Lookup for Late {
            async fn resolve(&self, _: &str, signal: &Abort, _: Tick) -> Result<Addresses> {
                crate::clock::sleep(ATTEMPT).await;
                if self.cancel {
                    signal.abort(Fault::aborted("cancelled during lookup"));
                }
                Ok(addresses(&["127.0.0.1"]))
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = Target::new("late.test", listener.local_addr().unwrap().port());
        for cancel in [false, true] {
            let resolver = Late { cancel };
            let dial =
                Dial { target: &target, timeout: ATTEMPT, resolver: &resolver, avoid: None, signal: &Abort::new() };
            let fault = dial.connect().await.unwrap_err();
            if cancel {
                assert_eq!(fault, Fault::aborted("cancelled during lookup"));
            } else {
                assert_eq!((fault.code(), fault.stage.as_deref()), ("ETIMEDOUT", Some("DNS")));
            }
        }
        assert!(within(ATTEMPT, listener.accept()).await.is_none());
    }

    #[tokio::test]
    async fn the_first_address_decides_the_reported_error() {
        let codes = [("2001:db8::1", libc::ENETUNREACH), ("192.0.2.1", libc::ECONNREFUSED)];
        let candidates = addresses(&["2001:db8::1", "192.0.2.1"]);
        let deadline = Tick::now() + ATTEMPT;
        let result = connect_any::<(), _>(candidates, 80, deadline, &Abort::new(), |address| async move {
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
