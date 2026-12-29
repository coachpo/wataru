//! 为一条本地业务建链。
//!
//! 一个期限覆盖直连尝试、TLS、认证和目标状态。本地应用离开会立即取消，不会再提交目标。

use crate::{
    checks::Check,
    connection::Ends,
    metrics::{Addresses, Flow, Metrics, Protocol, Trace},
};
use std::{pin::pin, sync::Arc, time::Duration};
use wataru_base::{
    Abort, Fault, Result, Target,
    clock::{Tick, within},
    log::log,
};
use wataru_routing::{Destination, Limits, Purpose, Ready, Router};
use wataru_tunnel::{Channel, proto::connect_status};

/// 入口的运行环境，由全部本地连接共用。
pub struct Entry {
    pub router: Arc<Router>,
    /// 固定 TCP 目标，分流规则不会改变它的去向。
    pub target: Option<Target>,
    /// 不做分流，包括回环在内的全部目标都按默认出口处理。
    pub unfiltered: bool,
    pub metrics: Arc<Metrics>,
}

impl Entry {
    /// 普通业务按什么用途建链。
    pub(crate) fn purpose(fixed: bool, unfiltered: bool) -> Purpose {
        match (fixed, unfiltered) {
            (true, _) => Purpose::Fixed,
            (false, true) => Purpose::Unfiltered,
            (false, false) => Purpose::Business,
        }
    }

    /// 此刻生效的期限。换配置后只影响之后的等待。
    pub fn limits(&self) -> Limits {
        self.router.current().limits()
    }
}

/// 发起建链的本地连接。
pub struct Origin<'a> {
    /// 应用的地址，只用于日志。
    pub peer: &'a str,
    /// 见 [`Addresses::ends`]。
    pub ends: Option<Ends>,
    pub check: Option<&'a Arc<Check>>,
    pub protocol: Protocol,
}

/// 已交接的业务通道。`flow` 丢弃时视为业务结束，须与通道一起保留到两端都关闭。
pub struct Opened {
    pub channel: Channel,
    pub flow: Flow,
}

/// 建链失败时应答给本地应用的结果。
#[derive(Debug, PartialEq, Eq)]
pub struct Refused {
    pub status: u8,
    pub code: String,
}

/// 建立一条业务通道。`gone` 在本地连接已不可用时完成。
pub async fn open(
    entry: &Entry,
    origin: Origin<'_>,
    destination: &Destination,
    gone: impl Future<Output = Fault>,
) -> Result<Opened, Refused> {
    let Origin { peer, ends, check, protocol } = origin;
    let target = &destination.target;
    let trace = Trace::begin(&entry.metrics, check, target, protocol);
    let signal = Abort::new();
    let limit = entry.limits().connect;
    let outcome = {
        let mut work = pin!(within(limit, connect(entry, destination, check.is_some(), &signal, limit, &trace)));
        tokio::select! {
            biased;
            _ = gone => {
                signal.abort(Fault::aborted("本地连接已关闭，取消建链"));
                work.await
            }
            result = &mut work => result,
        }
    };
    let expired = || Err(Fault::timed_out(format!("建链超时（{}ms）", limit.as_millis())));
    match outcome.unwrap_or_else(expired) {
        Ok(Ready { channel, learned }) => {
            learned.commit();
            let upstream = match &channel {
                Channel::Tcp(tcp) => tcp.stream().peer_addr().ok(),
                Channel::Tunnel(_) => None,
            };
            let flow = trace.hand_over(channel.meter(), Addresses { ends, upstream });
            Ok(Opened { channel, flow })
        }
        Err(fault) => {
            let stage = trace.failed(&fault);
            let label = protocol.label();
            log(format_args!("失败 [{label}/{stage}] {peer} → {target}: {} {fault}", fault.code()));
            let status = fault.status.unwrap_or_else(|| connect_status(&fault));
            Err(Refused { status, code: fault.code().to_owned() })
        }
    }
}

async fn connect(
    entry: &Entry,
    destination: &Destination,
    checking: bool,
    signal: &Abort,
    limit: Duration,
    trace: &Trace,
) -> Result<Ready> {
    let business = Entry::purpose(entry.target.is_some(), entry.unfiltered);
    let purpose = if checking { Purpose::Check } else { business };
    entry.router.tcp(destination, purpose, signal, Tick::now() + limit, trace).await
}
