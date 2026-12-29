//! 独立 DNS 代理的应答，以及直连目标的系统解析。
//!
//! 查询先由调用方判定策略，再查缓存，最后按判定的路径执行一次。网络或规则变化时整体失效：在途的查询和
//! 解析立即结束，迟到的结果不会返回，也不会写进缓存。

mod cache;
pub mod wire;

pub use wire::{Question, Transport};

use bytes::Bytes;
use cache::{Cache, Key};
use std::{
    future::Future,
    hash::Hash,
    mem,
    pin::{Pin, pin},
    sync::{Mutex, MutexGuard},
    time::Duration,
};
use wataru_base::{
    Abort, Fault, Result,
    clock::{Tick, within},
    resolve::{Addresses, Lookup, Resolver, UdpLookup},
};

const STAGE: &str = "DNS";

/// 查询的来源。`host` 是原 DNS 服务器，不是被查询的目标。
#[derive(Clone, Copy, Debug)]
pub struct Context<'a> {
    pub host: &'a str,
    pub port: u16,
    pub protocol: Transport,
    /// 发起查询的应用，没有可靠来源时为空。
    pub app: Option<&'a str>,
    /// 是否由自身组件发起，未说明时为空。
    pub component: Option<bool>,
}

/// 一个实例对应一份运行中的网络配置。决策 `D` 是缓存键的一部分，只有相等的决策才共用应答。
pub struct Dns<D> {
    timeout: Duration,
    resolver: Resolver,
    state: Mutex<State<D>>,
}

struct State<D> {
    cache: Cache<D>,
    /// 当前网络配置的有效期，失效时取消并换新。
    epoch: Abort,
}

impl<D: Clone + Eq + Hash> Dns<D> {
    pub fn new(timeout: Duration) -> Self {
        // 系统解析支持 hosts、搜索域和本地名称，但不提供 TTL，因此逐次解析，不缓存。
        Self::with_resolver(timeout, Resolver::new(Duration::ZERO))
    }

    /// 使用给定的系统解析。`timeout` 约束单次查询或解析。
    pub fn with_resolver(timeout: Duration, resolver: Resolver) -> Self {
        Self { timeout, resolver, state: Mutex::new(State { cache: Cache::new(), epoch: Abort::new() }) }
    }

    /// 应答一条不带 TCP 长度前缀的查询，结果采用同样的格式。
    ///
    /// `decide` 每次都执行。`exchange` 只在缓存未命中时执行一次，参数是原始问题、随调用方、失效和期限取消的
    /// 信号以及决策；它的失败原样返回，不重试，也不改用其他路径。报文无效时两者都不执行。
    pub async fn answer<F>(
        &self,
        packet: &[u8],
        context: &Context<'_>,
        signal: &Abort,
        decide: impl FnOnce(&Question) -> Result<D>,
        exchange: impl FnOnce(Bytes, Abort, D) -> F,
    ) -> Result<Bytes>
    where
        F: Future<Output = Result<Bytes>>,
    {
        signal.check()?;
        let query = wire::parse_query(packet)?;
        // 先于判定取得信号：依据旧策略判定的查询，在失效后不能继续执行。
        let current = self.scope(signal);
        let decision = decide(&query.question)?;
        let packet = Bytes::copy_from_slice(packet);
        let key = query.cacheable.then(|| Key::new(&packet, context, decision.clone()));
        if let Some(key) = &key {
            let mut state = self.lock();
            if let Some(hit) = state.cache.get(key, query.id) {
                current.check()?;
                return Ok(hit);
            }
        }
        current.check()?;
        let work = pin!(exchange(packet, current.clone(), decision));
        let received = self.bounded(&current, work).await?;
        let reply = wire::inspect_response(received, &query, context.protocol)?;
        let mut state = self.lock();
        // 与失效互斥：已经取消的查询既不返回，也不能写进清空后的缓存。
        current.check()?;
        if let (Some(key), Some(reuse)) = (key, reply.reuse) {
            state.cache.insert(key, &reply.packet, reuse);
        }
        Ok(reply.packet)
    }

    /// 网络或解析策略已变更：清空缓存，并以 `ERR_DNS_CHANGED` 取消全部在途的查询和解析。
    pub fn invalidate(&self) {
        let mut state = self.lock();
        state.cache.clear();
        mem::take(&mut state.epoch).abort(Fault::new("ERR_DNS_CHANGED", "网络或解析策略已变更").at(STAGE));
    }

    /// 随调用方或失效取消的信号。
    fn scope(&self, signal: &Abort) -> Abort {
        Abort::any(&[signal.clone(), self.lock().epoch.clone()])
    }

    /// 在期限内执行。取消或到期后立即返回，不等已经提交、无法打断的工作。
    ///
    /// `work` 由调用方就地固定：按值传入会让每层 `async fn` 各留一份，建链的 future 本身就很大。
    async fn bounded<T>(&self, current: &Abort, work: Pin<&mut impl Future<Output = Result<T>>>) -> Result<T> {
        let mut work = pin!(current.attempt(work));
        if let Some(result) = within(self.timeout, work.as_mut()).await {
            return result;
        }
        current.abort(Fault::timed_out("DNS 解析超时").at(STAGE));
        work.await
    }

    /// 仅供已判为直连的目标。失败一律标注 `DNS` 阶段，不能被当成建链失败而改走代理；取消时返回取消原因。
    async fn lookup(
        &self,
        current: &Abort,
        work: Pin<&mut impl Future<Output = Result<Addresses>>>,
    ) -> Result<Addresses> {
        let result = self.bounded(current, work).await;
        result.map_err(|fault| current.reason().unwrap_or_else(|| fault.with_stage(STAGE)))
    }

    fn lock(&self) -> MutexGuard<'_, State<D>> {
        self.state.lock().expect("DNS 状态锁")
    }
}

impl<D: Clone + Eq + Hash + Send + Sync> Lookup for Dns<D> {
    async fn resolve(&self, host: &str, signal: &Abort, deadline: Tick) -> Result<Addresses> {
        let current = self.scope(signal);
        let deadline = deadline.min(Tick::now() + self.timeout);
        self.lookup(&current, pin!(self.resolver.resolve(host, &current, deadline))).await
    }
}

impl<D: Clone + Eq + Hash + Send + Sync> UdpLookup for Dns<D> {
    async fn resolve_udp(&self, host: &str, signal: &Abort, deadline: Tick) -> Result<Addresses> {
        let current = self.scope(signal);
        let deadline = deadline.min(Tick::now() + self.timeout);
        self.lookup(&current, pin!(self.resolver.resolve_udp(host, &current, deadline))).await
    }
}
