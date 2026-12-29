//! 系统名称解析。
//!
//! 直接调用 `getaddrinfo`：保留 hosts、搜索域、mDNS 与系统返回的顺序，并区分“名称不存在”
//! 和“暂时失败”。这两种结果决定负缓存、规则下载重试和能否换线，标准库的接口不提供。
//! 已提交的系统查询无法撤销，因此只提交少量工作，其余留在可取消的队列里。

use crate::{
    abort::Abort,
    addr::{ascii_name, is_ip},
    clock::Tick,
    fault::{Fault, Result, errno_name},
};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    ffi::{CStr, CString},
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    ptr,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};
use tokio::sync::oneshot;

const CONCURRENCY: usize = 4;
const NEGATIVE_TTL: Duration = Duration::from_secs(5);
const MAX_ENTRIES: usize = 1024;

/// 解析结果。端口为 0；链路本地地址保留接口编号。
pub type Addresses = Vec<SocketAddr>;

/// 单次同步查询。`configured` 为真时只返回本机已配置地址族的结果。
pub fn system_lookup(host: &str, configured: bool) -> Result<Addresses> {
    let fail = |code: &'static str| Fault::new(code, format!("getaddrinfo {code} {host}"));
    let ascii = ascii_name(host).ok_or_else(|| fail("ENOTFOUND"))?;
    let name = CString::new(&*ascii).map_err(|_| Fault::plain(format!("无法解析的主机名: {host:?}")))?;
    let mut list = ptr::null_mut();
    // SAFETY: 全零是 addrinfo 的合法初值；输出指针有效，成功后由 freeaddrinfo 释放一次。
    let status = unsafe {
        let mut hints: libc::addrinfo = std::mem::zeroed();
        hints.ai_socktype = libc::SOCK_STREAM;
        hints.ai_flags = if configured { libc::AI_ADDRCONFIG } else { 0 };
        libc::getaddrinfo(name.as_ptr(), ptr::null(), &hints, &mut list)
    };
    if status != 0 {
        return Err(match status {
            libc::EAI_NONAME => fail("ENOTFOUND"),
            #[cfg(target_os = "linux")]
            libc::EAI_NODATA => fail("ENOTFOUND"),
            // macOS 的 netdb.h 定义了它，libc crate 没有导出。
            #[cfg(target_os = "macos")]
            7 => fail("ENOTFOUND"),
            libc::EAI_AGAIN => fail("EAI_AGAIN"),
            libc::EAI_FAIL => fail("EAI_FAIL"),
            libc::EAI_FAMILY => fail("EAI_FAMILY"),
            libc::EAI_MEMORY => fail("EAI_MEMORY"),
            libc::EAI_SERVICE => fail("EAI_SERVICE"),
            libc::EAI_SYSTEM => {
                fail(io::Error::last_os_error().raw_os_error().and_then(errno_name).unwrap_or("EAI_SYSTEM"))
            }
            // SAFETY: gai_strerror 总是返回静态的 C 字符串。
            _ => Fault::plain(unsafe { CStr::from_ptr(libc::gai_strerror(status)) }.to_string_lossy().into_owned()),
        });
    }
    let mut found = Addresses::new();
    let mut entry = list;
    // SAFETY: 链表由系统构造，在 freeaddrinfo 之前保持有效；按地址族解释对应结构。
    unsafe {
        while let Some(info) = entry.as_ref() {
            match info.ai_family {
                libc::AF_INET => {
                    let address = &*info.ai_addr.cast::<libc::sockaddr_in>();
                    let ip = Ipv4Addr::from(u32::from_be(address.sin_addr.s_addr));
                    found.push(SocketAddr::V4(SocketAddrV4::new(ip, 0)));
                }
                libc::AF_INET6 => {
                    let address = &*info.ai_addr.cast::<libc::sockaddr_in6>();
                    let ip = Ipv6Addr::from(address.sin6_addr.s6_addr);
                    found.push(SocketAddr::V6(SocketAddrV6::new(ip, 0, 0, address.sin6_scope_id)));
                }
                _ => {}
            }
            entry = info.ai_next;
        }
        libc::freeaddrinfo(list);
    }
    if found.is_empty() { Err(fail("ENOTFOUND")) } else { Ok(found) }
}

/// 字面 IP 直接转换，zone 按接口名或编号解析。
pub fn literal(host: &str) -> Option<SocketAddr> {
    if !is_ip(host) {
        return None;
    }
    let (address, zone) = crate::addr::split_zone(host);
    let scope = zone.map_or(0, |zone| {
        zone.parse().unwrap_or_else(|_| {
            CString::new(zone).map_or(0, |name| {
                // SAFETY: 传入以 NUL 结尾的有效字符串，未知接口返回 0。
                unsafe { libc::if_nametoindex(name.as_ptr()) }
            })
        })
    });
    address.parse().ok().map(|ip| match ip {
        IpAddr::V4(ip) => SocketAddr::V4(SocketAddrV4::new(ip, 0)),
        IpAddr::V6(ip) => SocketAddr::V6(SocketAddrV6::new(ip, 0, 0, scope)),
    })
}

/// TCP 拨号使用的解析方式。系统解析只返回本机已配置的地址族。
/// 调用方负责等待期限；解析器不得在该期限之后才向系统提交排队中的查询。
pub trait Lookup: Send + Sync {
    fn resolve(&self, host: &str, signal: &Abort, deadline: Tick) -> impl Future<Output = Result<Addresses>> + Send;
}

/// UDP 使用系统返回的首个地址，不按本机配置筛选。仅回环上可用的 IPv6 地址也能作为对端。
pub trait UdpLookup: Send + Sync {
    fn resolve_udp(&self, host: &str, signal: &Abort, deadline: Tick)
    -> impl Future<Output = Result<Addresses>> + Send;
}

impl Lookup for Resolver {
    async fn resolve(&self, host: &str, signal: &Abort, deadline: Tick) -> Result<Addresses> {
        self.lookup(host, true, signal, Some(deadline)).await
    }
}

impl UdpLookup for Resolver {
    async fn resolve_udp(&self, host: &str, signal: &Abort, deadline: Tick) -> Result<Addresses> {
        self.lookup(host, false, signal, Some(deadline)).await
    }
}

/// 一份独立的解析队列与缓存。缓存期为零时逐次独立解析，不合并也不缓存。
#[derive(Clone)]
pub struct Resolver {
    state: Arc<Mutex<State>>,
    ttl: Duration,
    system: Arc<System>,
}

type System = dyn Fn(&str, bool) -> Result<Addresses> + Send + Sync;
type Key = (String, bool);

#[derive(Default)]
struct State {
    cache: HashMap<Key, (Result<Addresses>, SystemTime)>,
    /// 写入顺序，满额时淘汰最早写入的一条。
    order: VecDeque<Key>,
    jobs: BTreeMap<u64, Job>,
    merged: HashMap<Key, u64>,
    active: usize,
    next: u64,
}

struct Job {
    key: Key,
    started: bool,
    waiters: Vec<Waiter>,
}

struct Waiter {
    id: u64,
    signal: Abort,
    deadline: Option<Tick>,
    done: oneshot::Sender<Result<Addresses>>,
}

impl Resolver {
    pub fn new(ttl: Duration) -> Self {
        Self::with_lookup(ttl, system_lookup)
    }

    /// 替换系统查询，供测试和仅测试构建使用。
    pub fn with_lookup(
        ttl: Duration,
        system: impl Fn(&str, bool) -> Result<Addresses> + Send + Sync + 'static,
    ) -> Self {
        Self { state: Arc::default(), ttl, system: Arc::new(system) }
    }

    /// 取消只移除本次等待。最后一人离开即放弃该批次：尚未提交的不再提交，已提交的结果不写缓存。
    /// `deadline` 限制向系统提交查询的时间；已在执行的工作仍由调用方的定时器决定何时放弃。
    pub async fn lookup(
        &self,
        host: &str,
        configured: bool,
        signal: &Abort,
        deadline: Option<Tick>,
    ) -> Result<Addresses> {
        let key = (host.to_owned(), configured);
        let (wait, _ticket) = {
            let mut state = self.state.lock().expect("解析队列锁");
            signal.check()?;
            if let Some(hit) = state.cached(&key) {
                return hit;
            }
            let caching = !self.ttl.is_zero();
            let merged = state.merged.get(&key).copied().filter(|&id| state.retain_job(id, None));
            let job = merged.unwrap_or_else(|| {
                state.next += 1;
                let id = state.next;
                state.jobs.insert(id, Job { key: key.clone(), started: false, waiters: Vec::new() });
                if caching {
                    state.merged.insert(key, id);
                }
                id
            });
            state.next += 1;
            let waiter = state.next;
            let (done, wait) = oneshot::channel();
            let waiters = &mut state.jobs.get_mut(&job).expect("刚登记的查询").waiters;
            waiters.push(Waiter { id: waiter, signal: signal.clone(), deadline, done });
            (wait, Ticket { resolver: self.clone(), job, waiter })
        };
        self.pump();
        let reply = signal.run(wait).await?;
        reply.unwrap_or_else(|_| Err(Fault::plain("解析线程意外退出")))
    }

    fn pump(&self) {
        let mut state = self.state.lock().expect("解析队列锁");
        while state.active < CONCURRENCY {
            let Some((&id, _)) = state.jobs.iter().find(|(_, job)| !job.started) else { return };
            if !state.retain_job(id, None) {
                continue;
            }
            let job = state.jobs.get_mut(&id).expect("待提交的查询");
            job.started = true;
            let (host, configured) = job.key.clone();
            state.active += 1;
            let this = self.clone();
            let spawned = std::thread::Builder::new().name("resolve".into()).spawn(move || {
                let result = (this.system)(&host, configured);
                this.complete(id, result);
            });
            if let Err(error) = spawned {
                state.active -= 1;
                state.finish(id, &Err(Fault::syscall("getaddrinfo", &error, "")), Duration::ZERO);
            }
        }
    }

    fn complete(&self, id: u64, result: Result<Addresses>) {
        {
            let mut state = self.state.lock().expect("解析队列锁");
            state.active -= 1;
            state.finish(id, &result, self.ttl);
        }
        self.pump();
    }
}

impl State {
    fn cached(&mut self, key: &Key) -> Option<Result<Addresses>> {
        let (value, until) = self.cache.get(key)?;
        if *until > SystemTime::now() {
            return Some(value.clone());
        }
        self.cache.remove(key);
        self.order.retain(|known| known != key);
        None
    }

    // 取消后调用方可能尚未恢复，不能仅凭 Ticket 还在就合并、提交或缓存。
    fn retain_job(&mut self, id: u64, departing: Option<u64>) -> bool {
        let Some(job) = self.jobs.get_mut(&id) else { return false };
        job.waiters.retain(|waiter| Some(waiter.id) != departing && !waiter.signal.is_aborted());
        // 系统线程可能在调用方恢复轮询之前补位。合并查询的各个等待者有各自的期限，
        // 不能因第一个人已超时而跳过仍有人需要的查询，也不能丢弃已完成的结果。
        if !job.started {
            let now = Tick::now();
            for waiter in job.waiters.extract_if(.., |w| w.deadline.is_some_and(|deadline| deadline <= now)) {
                let _ = waiter.done.send(Err(Fault::timed_out("DNS 解析超时")));
            }
        }
        if !job.waiters.is_empty() {
            return true;
        }
        self.remove_job(id);
        false
    }

    // 移除登记不归还已提交的名额，必须等系统查询返回。
    fn remove_job(&mut self, id: u64) -> Job {
        let job = self.jobs.remove(&id).expect("已登记的查询");
        if self.merged.get(&job.key) == Some(&id) {
            self.merged.remove(&job.key);
        }
        job
    }

    fn finish(&mut self, id: u64, result: &Result<Addresses>, ttl: Duration) {
        if !self.retain_job(id, None) {
            return;
        }
        let job = self.remove_job(id);
        let keep = match result {
            Ok(_) => ttl,
            Err(fault) if fault.is("ENOTFOUND") && !ttl.is_zero() => NEGATIVE_TTL,
            Err(_) => Duration::ZERO,
        };
        if !keep.is_zero() {
            if !self.cache.contains_key(&job.key) {
                if self.order.len() >= MAX_ENTRIES
                    && let Some(oldest) = self.order.pop_front()
                {
                    self.cache.remove(&oldest);
                }
                self.order.push_back(job.key.clone());
            }
            self.cache.insert(job.key, (result.clone(), SystemTime::now() + keep));
        }
        for waiter in job.waiters {
            let _ = waiter.done.send(result.clone());
        }
    }
}

struct Ticket {
    resolver: Resolver,
    job: u64,
    waiter: u64,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut state = self.resolver.state.lock().expect("解析队列锁");
        state.retain_job(self.job, Some(self.waiter));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{Condvar, mpsc},
        task::{Context, Poll, Waker},
    };

    fn address(last: u8) -> Addresses {
        vec![SocketAddr::from(([127, 0, 0, last], 0))]
    }

    /// 只推进到登记，模拟取消后尚未被重新调度的调用方。
    fn register<'a>(
        resolver: &'a Resolver,
        host: &'a str,
        signal: &'a Abort,
    ) -> impl Future<Output = Result<Addresses>> + 'a {
        let mut query = Box::pin(resolver.lookup(host, true, signal, None));
        assert_eq!(query.as_mut().poll(&mut Context::from_waker(Waker::noop())), Poll::Pending, "{host}");
        query
    }

    /// 由测试逐个放行的查询，并记录实际提交的名称。
    fn gated(ttl: Duration) -> (Resolver, mpsc::Receiver<String>, mpsc::Sender<Result<Addresses>>) {
        let (submitted, seen) = mpsc::channel();
        let (release, gate) = mpsc::channel::<Result<Addresses>>();
        let gate = Mutex::new(gate);
        let submitted = Mutex::new(submitted);
        let resolver = Resolver::with_lookup(ttl, move |host, _| {
            submitted.lock().unwrap().send(host.to_owned()).unwrap();
            gate.lock().unwrap().recv().unwrap()
        });
        (resolver, seen, release)
    }

    #[test]
    fn resolves_localhost_and_reports_missing_names() {
        assert!(system_lookup("localhost", false).unwrap().iter().all(|found| found.ip().is_loopback()));
        let fault = system_lookup("name.invalid", true).unwrap_err();
        assert!(matches!(fault.code(), "ENOTFOUND" | "EAI_AGAIN"), "{fault:?}");
    }

    #[tokio::test]
    async fn merges_and_caches_successes_and_missing_names_only() {
        let (resolver, seen, release) = gated(Duration::from_secs(60));
        let signal = Abort::new();
        for (result, repeats) in [
            (Ok(address(1)), false),
            (Err(Fault::new("ENOTFOUND", "x")), false),
            (Err(Fault::new("EAI_AGAIN", "x")), true),
        ] {
            let host = format!("h{repeats}{}", result.is_ok());
            // 三者按书写次序首次推进，放行时两个查询都已登记。
            let (first, second, ()) = tokio::join!(
                resolver.lookup(&host, true, &signal, None),
                resolver.lookup(&host, true, &signal, None),
                async {
                    release.send(result.clone()).unwrap();
                }
            );
            assert_eq!((&first, &second), (&result, &result));
            assert_eq!(seen.recv().unwrap(), host);
            if repeats {
                release.send(result.clone()).unwrap();
            }
            assert_eq!(resolver.lookup(&host, true, &signal, None).await, result);
            assert_eq!(seen.try_recv().is_ok(), repeats);
        }
    }

    #[tokio::test]
    async fn expired_entries_are_resolved_again() {
        let (resolver, seen, release) = gated(Duration::from_secs(60));
        let signal = Abort::new();
        let missing = Err(Fault::new("ENOTFOUND", "x"));
        // 让已有条目提前到期，相当于经过了这么长时间。
        let pass = |elapsed: Duration| {
            for (_, until) in resolver.state.lock().unwrap().cache.values_mut() {
                *until -= elapsed;
            }
        };
        for (result, keep) in
            [(missing, NEGATIVE_TTL), (Ok(address(1)), Duration::from_secs(60)), (Ok(address(2)), Duration::ZERO)]
        {
            release.send(result.clone()).unwrap();
            assert_eq!(resolver.lookup("origin.test", true, &signal, None).await, result);
            assert_eq!(seen.recv().unwrap(), "origin.test");
            pass(keep.saturating_sub(Duration::from_secs(2)));
            assert_eq!(resolver.lookup("origin.test", true, &signal, None).await, result);
            assert!(seen.try_recv().is_err(), "有效期内不再提交");
            pass(Duration::from_secs(2));
        }
    }

    #[tokio::test]
    async fn without_a_ttl_every_query_is_independent() {
        let (resolver, seen, release) = gated(Duration::ZERO);
        let signal = Abort::new();
        for result in [Ok(address(1)), Err(Fault::new("ENOTFOUND", "x"))] {
            let lookup = || resolver.lookup("origin.test", true, &signal, None);
            let (first, second, ()) = tokio::join!(lookup(), lookup(), async {
                for _ in 0..2 {
                    release.send(result.clone()).unwrap();
                }
            });
            assert_eq!((&first, &second), (&result, &result));
            assert_eq!((seen.recv().unwrap(), seen.recv().unwrap()), ("origin.test".into(), "origin.test".into()));
        }
    }

    #[tokio::test]
    async fn a_new_caller_cannot_join_a_cancelled_batch_before_its_waiter_resumes() {
        let (resolver, seen, release) = gated(Duration::from_secs(60));
        let (left, live) = (Abort::new(), Abort::new());
        let first = register(&resolver, "origin.test", &left);
        assert_eq!(seen.recv().unwrap(), "origin.test");
        left.abort(Fault::aborted("离开"));
        let second = register(&resolver, "origin.test", &live);
        for _ in 0..2 {
            release.send(Ok(address(1))).unwrap();
        }
        assert_eq!(second.await, Ok(address(1)));
        assert_eq!(seen.try_recv().as_deref(), Ok("origin.test"));
        assert_eq!(first.await, Err(Fault::aborted("离开")));
    }

    #[tokio::test]
    async fn a_late_result_is_not_cached_before_cancelled_waiters_resume() {
        let (resolver, seen, release) = gated(Duration::from_secs(60));
        let (left, live) = (Abort::new(), Abort::new());
        let hosts: Vec<_> = (0..CONCURRENCY).map(|index| format!("busy{index}")).collect();
        let running: Vec<_> = hosts.iter().map(|host| register(&resolver, host, &left)).collect();
        for _ in 0..CONCURRENCY {
            seen.recv().unwrap();
        }
        left.abort(Fault::aborted("离开"));
        let next = register(&resolver, "next", &live);
        assert!(seen.try_recv().is_err(), "已提交的查询仍占用名额");
        // 下一批开始意味着恰好一个迟到结果已处理，不依赖系统查询的返回顺序。
        release.send(Ok(address(1))).unwrap();
        assert_eq!(seen.recv().unwrap(), "next");
        let fresh: Vec<_> = hosts.iter().map(|host| register(&resolver, host, &live)).collect();
        for _ in 0..2 * CONCURRENCY {
            release.send(Ok(address(2))).unwrap();
        }
        assert_eq!(next.await, Ok(address(2)));
        for lookup in fresh {
            assert_eq!(lookup.await, Ok(address(2)));
        }
        for lookup in running {
            assert_eq!(lookup.await, Err(Fault::aborted("离开")));
        }
    }

    /// 系统线程会自行补充空出的名额，不应等到任务再次轮询、丢弃 Ticket 才发现拨号已过期。
    #[tokio::test]
    async fn queued_dials_cannot_start_a_system_query_after_the_deadline() {
        use crate::{Target, clock::Timer, dial::Dial};

        let (resolver, seen, release) = gated(Duration::ZERO);
        let signal = Abort::new();
        let hosts: Vec<_> = (0..CONCURRENCY).map(|index| format!("busy{index}")).collect();
        let busy: Vec<_> = hosts.iter().map(|host| register(&resolver, host, &signal)).collect();
        for _ in 0..CONCURRENCY {
            seen.recv().unwrap();
        }
        let target = Target::new("expired.test", 443);
        let timeout = Duration::from_millis(50);
        let dial = Dial { target: &target, timeout, resolver: &resolver, avoid: None, signal: &signal };
        let mut expired = std::pin::pin!(dial.connect());
        assert!(expired.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
        let live = register(&resolver, "live.test", &signal);
        Timer::after(timeout).expired().await;
        release.send(Ok(address(1))).unwrap();
        let first = seen.recv_timeout(Duration::from_secs(3)).unwrap();
        for _ in 0..CONCURRENCY {
            release.send(Ok(address(1))).unwrap();
        }
        assert_eq!(first, "live.test", "不应提交过期的查询");
        let fault = expired.await.unwrap_err();
        assert_eq!((fault.code(), fault.stage.as_deref()), ("ETIMEDOUT", Some("DNS")));
        assert_eq!(live.await, Ok(address(1)));
        for lookup in busy {
            assert_eq!(lookup.await, Ok(address(1)));
        }
    }

    #[tokio::test]
    async fn an_expired_waiter_does_not_cancel_a_shared_lookup_with_time_left() {
        let (resolver, seen, release) = gated(Duration::from_secs(60));
        let signal = Abort::new();
        let hosts: Vec<_> = (0..CONCURRENCY).map(|index| format!("busy{index}")).collect();
        let busy: Vec<_> = hosts.iter().map(|host| register(&resolver, host, &signal)).collect();
        for _ in 0..CONCURRENCY {
            seen.recv().unwrap();
        }
        let mut limit = crate::clock::Timer::after(Duration::from_millis(50));
        let mut first = std::pin::pin!(resolver.resolve("shared", &signal, limit.deadline()));
        assert!(first.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
        let second = register(&resolver, "shared", &signal);
        limit.expired().await;
        release.send(Ok(address(1))).unwrap();
        assert_eq!(seen.recv_timeout(Duration::from_secs(3)).unwrap(), "shared");
        for _ in 0..CONCURRENCY {
            release.send(Ok(address(1))).unwrap();
        }
        assert_eq!(first.await.unwrap_err().code(), "ETIMEDOUT");
        assert_eq!(second.await, Ok(address(1)));
        for lookup in busy {
            assert_eq!(lookup.await, Ok(address(1)));
        }
        assert!(seen.try_recv().is_err());
    }

    #[tokio::test]
    async fn leaving_a_merged_query_keeps_it_for_the_others_and_queued_names_start_in_order() {
        let (resolver, seen, release) = gated(Duration::from_secs(60));
        let live = Abort::new();
        let hosts: Vec<_> = (0..CONCURRENCY).map(|index| format!("busy{index}")).collect();
        let busy: Vec<_> = hosts.iter().map(|host| register(&resolver, host, &live)).collect();
        for _ in 0..CONCURRENCY {
            seen.recv().unwrap();
        }
        let (cancelled, leave) = (Abort::new(), Abort::new());
        let skipped = register(&resolver, "skipped", &cancelled);
        let merged = register(&resolver, "first", &cancelled);
        let leaving = register(&resolver, "first", &leave);
        let staying = register(&resolver, "first", &live);
        let second = register(&resolver, "second", &live);
        leave.abort(Fault::aborted("离开"));
        assert_eq!(leaving.await, Err(Fault::aborted("离开")));
        cancelled.abort(Fault::aborted("离开"));
        assert!(seen.try_recv().is_err(), "名额占满时不提交");
        for expected in ["first", "second"] {
            release.send(Ok(address(1))).unwrap();
            assert_eq!(seen.recv().unwrap(), expected);
        }
        for _ in 0..CONCURRENCY {
            release.send(Ok(address(1))).unwrap();
        }
        for lookup in busy.into_iter().chain([staying, second]) {
            assert_eq!(lookup.await, Ok(address(1)));
        }
        assert_eq!(skipped.await, Err(Fault::aborted("离开")));
        assert_eq!(merged.await, Err(Fault::aborted("离开")));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cancelled_queries_never_reach_the_system_and_late_results_are_discarded() {
        let submitted = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let resolver = {
            let (submitted, gate) = (submitted.clone(), gate.clone());
            // 每次提交得到不同地址，用来区分结果来自哪一次查询。
            Resolver::with_lookup(Duration::from_secs(60), move |host, _| {
                let index = {
                    let mut submitted = submitted.lock().unwrap();
                    submitted.push(host.to_owned());
                    submitted.len() as u8
                };
                drop(gate.1.wait_while(gate.0.lock().unwrap(), |open| !*open).unwrap());
                Ok(address(index))
            })
        };
        let start = |host: String| {
            let (resolver, signal) = (resolver.clone(), Abort::new());
            let own = signal.clone();
            (signal, tokio::spawn(async move { resolver.lookup(&host, true, &own, None).await }))
        };
        let running: Vec<_> = (0..CONCURRENCY).map(|index| start(format!("busy{index}"))).collect();
        while submitted.lock().unwrap().len() < CONCURRENCY {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let skipped = start("skipped".into());
        tokio::time::sleep(Duration::from_millis(20)).await;
        for (signal, task) in running.into_iter().chain([skipped]) {
            signal.abort(Fault::aborted("离开"));
            assert_eq!(task.await.unwrap().unwrap_err().code(), "ABORT_ERR");
        }
        let (_signal, again) = start("busy0".into());
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        assert_eq!(again.await.unwrap(), Ok(address(CONCURRENCY as u8 + 1)));
        let submitted = submitted.lock().unwrap();
        assert_eq!(submitted.last().unwrap(), "busy0");
        assert!(!submitted.contains(&"skipped".to_owned()));
    }
}
