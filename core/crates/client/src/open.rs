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
    task::{Context, Poll, ready},
};
use wataru_base::{
    Abort, Fault, Result, Target,
    clock::{Tick, until},
    log::log,
};
use wataru_routing::{Destination, Limits, Path, Purpose, Ready, Router, Watch};
use wataru_tunnel::{Channel, open::stage, proto::connect_status};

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

/// 唤醒通知不保证已经覆盖本轮轮询内发生的复位。取走待决错误即放弃这条本地连接。
pub(crate) trait Applicant: Sync {
    fn connected(&self) -> bool;
}

/// 发起建链的本地连接。
pub struct Origin<'a> {
    /// 应用的地址，只用于日志。
    pub peer: &'a str,
    /// 见 [`Addresses::ends`]。
    pub ends: Option<Ends>,
    pub check: Option<&'a Arc<Check>>,
    pub protocol: Protocol,
    pub(crate) applicant: &'a dyn Applicant,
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
    applicant: &dyn Applicant,
    mut gone: Pin<&mut impl Future>,
    mut work: Pin<&mut impl Future<Output = T>>,
) -> Option<T> {
    poll_fn(|cx| {
        let mut present = |cx: &mut Context<'_>| applicant.connected() && gone.as_mut().poll(cx).is_pending();
        if !present(cx) {
            return Poll::Ready(None);
        }
        let result = ready!(work.as_mut().poll(cx));
        Poll::Ready(present(cx).then_some(result))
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
    let Origin { peer, ends, check, protocol, applicant } = origin;
    let target = &destination.target;
    let trace = Trace::begin(&entry.metrics, check, target, protocol);
    let limit = entry.limits().connect;
    let deadline = Tick::now() + limit;
    let (signal, deadline) = match check {
        Some(check) => check.pending(deadline),
        None => (Abort::new(), deadline),
    };
    let outcome = {
        let opening = Opening { trace: &trace, applicant, signal: &signal };
        let work = pin!(until(deadline, connect(entry, destination, check.is_some(), deadline, &opening)));
        match before_departure(applicant, pin!(gone), work).await {
            Some(Some(result)) => result,
            Some(None) => Err(Fault::timed_out(format!("建链超时（{}ms）", limit.as_millis()))),
            None => {
                let fault = departed();
                signal.abort(fault.clone());
                Err(fault)
            }
        }
    };
    match signal.check().and(outcome).and_then(Ready::hand_over) {
        Ok(channel) => {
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

fn departed() -> Fault {
    Fault::aborted("本地连接已关闭，取消建链")
}

struct Opening<'a> {
    trace: &'a Trace,
    applicant: &'a dyn Applicant,
    signal: &'a Abort,
}

impl Watch for Opening<'_> {
    fn stage(&self, stage: &'static str) {
        self.trace.stage(stage);
        // AUTH 与提交目标之间不一定让出线程。进度通知返回后仍要在 OPEN 之前撤销。
        if stage == stage::OPEN && !self.applicant.connected() {
            self.signal.abort(departed());
        }
    }

    fn path(&self, path: Path) {
        self.trace.path(path);
    }
}

async fn connect(
    entry: &Entry,
    destination: &Destination,
    checking: bool,
    deadline: Tick,
    opening: &Opening<'_>,
) -> Result<Ready> {
    let business = Entry::purpose(entry.target.is_some(), entry.unfiltered);
    let purpose = if checking { Purpose::Check } else { business };
    entry.router.tcp(destination, purpose, opening.signal, deadline, opening).await
}
