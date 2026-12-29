//! 为一条本地业务建链。
//!
//! 一个期限覆盖直连尝试、TLS、认证和目标状态。本地应用离开会立即取消，不会再提交目标。

use crate::{
    checks::Check,
    connection::Ends,
    metrics::{Addresses, Flow, Metrics, Protocol, Trace},
};
use std::{
    future::poll_fn,
    pin::{Pin, pin},
    sync::Arc,
    task::{Poll, ready},
};
use wataru_base::{
    Abort, Fault, Result, Target,
    clock::{Tick, until},
    config::Common,
    log::log,
};
use wataru_routing::{Destination, Network, Purpose, Ready, Watch};
use wataru_tunnel::{
    Channel,
    open::{Exit, open_tcp_until},
    proto::connect_status,
};

/// 入口的运行环境，由全部本地连接共用。
pub struct Entry {
    pub common: Common,
    pub egress: Egress,
    /// 固定 TCP 目标，分流规则不会改变它的去向。
    pub target: Option<Target>,
    pub metrics: Option<Arc<Metrics>>,
}

/// 业务从哪里出去。
pub enum Egress {
    /// 全部交给一个出口。
    Exit(Box<Exit>),
    /// 按规则和线路状态选择。
    Network(Arc<Network>),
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

/// 先检查本地连接再提交工作；最后一次轮询本身也可能触发撤销，交接前再检查一次，不等待。
pub(crate) async fn before_departure<T>(
    mut gone: Pin<&mut impl Future>,
    mut work: Pin<&mut impl Future<Output = T>>,
) -> Option<T> {
    poll_fn(|cx| {
        if gone.as_mut().poll(cx).is_ready() {
            return Poll::Ready(None);
        }
        let result = ready!(work.as_mut().poll(cx));
        Poll::Ready(gone.as_mut().poll(cx).is_pending().then_some(result))
    })
    .await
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
    let trace = Trace::begin(entry.metrics.as_ref(), check, target, protocol);
    let limit = entry.common.connect;
    let deadline = Tick::now() + limit;
    let (signal, deadline) = match check {
        Some(check) => check.pending(deadline),
        None => (Abort::new(), deadline),
    };
    let outcome = {
        let work = pin!(until(deadline, connect(entry, destination, check.is_some(), &signal, deadline, &trace)));
        match before_departure(pin!(gone), work).await {
            Some(Some(result)) => result,
            Some(None) => Err(Fault::timed_out(format!("建链超时（{}ms）", limit.as_millis()))),
            None => {
                let fault = Fault::aborted("本地连接已关闭，取消建链");
                signal.abort(fault.clone());
                Err(fault)
            }
        }
    };
    // 只检查已报告的失败，不读取 TCP、取走复位原因或把合法的半关闭当成断开。
    let outcome = signal.check().and(outcome).and_then(|ready| match ready.channel.refusal() {
        Some(fault) => Err(fault),
        None => Ok(ready),
    });
    match outcome {
        Ok(Ready { channel, learned }) => {
            learned.commit();
            let upstream = match &channel {
                Channel::Tcp(tcp) => tcp.stream().peer_addr().ok(),
                Channel::Tunnel(_) => None,
            };
            if let Some(check) = check {
                check.hand_over(&channel);
            }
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
    deadline: Tick,
    trace: &Trace,
) -> Result<Ready> {
    match &entry.egress {
        Egress::Exit(exit) => {
            let tunnel =
                open_tcp_until(exit, &destination.target, signal, deadline, &|stage| trace.stage(stage)).await?;
            Ok(Ready::from(Channel::Tunnel(tunnel)))
        }
        Egress::Network(network) => {
            let purpose = match entry.target {
                _ if checking => Purpose::Check,
                Some(_) => Purpose::Fixed,
                None => Purpose::Business,
            };
            network.tcp(destination, purpose, signal, deadline, trace).await
        }
    }
}
