// SPDX-License-Identifier: GPL-3.0-or-later

//! 主控侧映射：一个常驻的本地监听，每条连接在主机侧打开同一个 TCP 目标。
//!
//! 会话可以中断和更换，监听、等待中的连接和已由主机结束的连接都不受影响；已经打开
//! 的流从不跨会话。基础协议没有半关闭、授信或按流暂停：FIN 同时结束两个方向，主机
//! 收到后丢弃尚未发出的下行，因此本地 EOF 不能立即转成 FIN；目标读得快、本地读得慢
//! 时，只能由本端缓存，直至停止接收整条通道。

use crate::{
    MappingFailure, MappingSnapshot, Snapshot, Stats,
    local::Local,
    relay::Socket,
    session::{rotation, wait_until},
};
use std::{
    collections::{BTreeMap, VecDeque},
    future::{pending, poll_fn},
    io,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::mpsc,
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use uu_wire::{CHUNK, Command, Frame, Key, Reason, Reply, Target};

const RULE: u64 = 1;
/// 主机答复繁忙后，隔这么久再试探一条。
const RETRY: Duration = Duration::from_secs(1);
/// 主机连续这么久不接受新流，而它持有的流又明显不到上限，说明它已停止接入。
const REFUSED: Duration = Duration::from_secs(3);
/// 本端发出 FIN 后，主机可能仍在向目标写出余下的上行。它不报告何时写完，因此这段
/// 时间内都当作仍被主机持有。
const PARTING: Duration = Duration::from_secs(15);
/// 主机的上限不会低于这个数。用于还没有更高并发可以参照的时候。
const PLAUSIBLE: usize = 8;
/// 名额用满时，应用已关闭写方向的流静止这么久才让出名额。
const IDLE: Duration = Duration::from_secs(5);
/// 积压已满时，每个 `pause` 之内至少还要收到这么多。主机要求发送缓冲在 30 秒内
/// 减少 512 KiB。
const STEADY: usize = 256 * 1024;

/// 会话的到来与离开。
pub enum Link {
    /// 两个方向各一条有界 FIFO。传输层中断时关闭它们。`refused` 在主机不再接受新流时
    /// 取消，由传输层结束这个会话。
    Up {
        incoming: mpsc::Receiver<Frame<Reply>>,
        outgoing: mpsc::Sender<Frame<Command>>,
        refused: CancellationToken,
    },
    /// 没有会话。`hold` 之前连接继续等待，之后立即复位。
    Down { hold: Instant },
}

#[derive(Clone, Copy, Debug)]
pub struct ViewerLimits {
    /// 主机侧同时存在的流。主机把排空中的流也计入自己的上限（默认 128），这里要
    /// 为其留出余量；主机的上限更低时按它的答复收紧。
    pub max_streams: usize,
    /// 本地连接总数，还包括等待会话和只剩尾部要交付的连接。
    pub max_connections: usize,
    /// 从接入到主机确认目标已连接，包括等待会话和重新请求。
    pub open_timeout: Duration,
    /// 等待本地应用读取的下行总量。达到后停止接收，所有流随之停顿。
    pub backlog: usize,
    /// 积压已满时，这么久没有腾出足够的空间就复位积压最多的流。必须远小于主机的
    /// 30 秒发送期限，超过后主机会结束整个会话。
    pub pause: Duration,
    /// 同上，但有新连接正在等待主机应答。
    pub starve: Duration,
    /// 有积压却一直没有字节被本地接收的最长时间。
    pub stall_timeout: Duration,
    /// 一侧已经结束且没有积压时，等待另一侧数据或结束的最长时间。
    pub half_closed: Duration,
}

impl Default for ViewerLimits {
    fn default() -> Self {
        Self {
            max_streams: 120,
            max_connections: 512,
            open_timeout: Duration::from_secs(14),
            backlog: 64 * 1024 * 1024,
            pause: Duration::from_secs(10),
            starve: Duration::from_secs(3),
            stall_timeout: Duration::from_secs(300),
            half_closed: Duration::from_secs(300),
        }
    }
}

enum Flow {
    /// 主机确认之前不发送 DATA，也不读取本地输入，因此可以向下一个会话重新请求。
    Opening {
        socket: Socket,
        accepted: Instant,
        asked: Option<Instant>,
    },
    Live(Local),
    /// 本地连接已释放，还欠主机一个 FIN。
    Closing,
    Closed,
}

impl Flow {
    /// 主机已经接受，而且还没有结束。
    fn accepted(&self) -> bool {
        matches!(self, Self::Live(local) if !local.host_ended)
    }

    /// 占用主机的一个名额，或者正在请求。
    fn hosted(&self) -> bool {
        match self {
            Self::Opening { asked, .. } => asked.is_some(),
            Self::Live(local) => !local.host_ended,
            Self::Closing => true,
            Self::Closed => false,
        }
    }

    fn charge(&self) -> usize {
        match self {
            Self::Live(local) => local.charge(),
            _ => 0,
        }
    }

    fn deadline(&self, limits: &ViewerLimits) -> Option<Instant> {
        match self {
            Self::Opening { accepted, .. } => Some(*accepted + limits.open_timeout),
            Self::Live(local) if local.waiting() => Some(local.progress + limits.stall_timeout),
            Self::Live(local) if local.ended || local.host_ended => {
                Some(local.progress + limits.half_closed)
            }
            _ => None,
        }
    }
}

struct Table<'a> {
    limits: ViewerLimits,
    target: Target,
    /// 跨会话单调分配。重连时重新排队的未确认请求也必须换流号。
    last_stream: u64,
    flows: BTreeMap<Key, Flow>,
    /// 没有会话时，连接最多等到此刻。
    down: Option<Instant>,
    /// 主机同时持有过的最多的流。它的上限不低于此数，更换会话后仍然成立。
    accepted: usize,
    limited: Option<Limited>,
    /// 主机连续答复繁忙的开始和最近一次的时间。
    refused: Option<(Instant, Instant)>,
    /// 上次因主机不接受新流而更换会话时，它持有的流。新会话在同样多时又被拒绝，说明
    /// 这就是主机的上限。
    ceiling: Option<usize>,
    /// 本端结束而主机可能仍在排空的流，按结束的时间排列。
    parted: VecDeque<Instant>,
    congested: Option<Instant>,
    /// 停顿期间最近一次收满 STEADY 的时间，以及此后收到的字节。
    steady: (Instant, usize),
    io_cursor: Key,
    send_cursor: Key,
    totals: Snapshot,
    stats: Arc<Stats>,
    answered: &'a (dyn Fn(Result<(), Reason>) + Sync),
}

/// 主机答复繁忙后，逐步试探它还能接受多少。
struct Limited {
    /// 当时主机持有的流。
    streams: usize,
    /// 从此刻起可以再多请求 `probes` 条。
    retry: Instant,
    probes: usize,
    /// 上次被拒的 SYN 发出时，主机可能还没处理完 FIN。先等下一次试探再回收。
    retry_before_reclaim: bool,
}

struct Work {
    output: bool,
    receive: bool,
    deadline: Option<Instant>,
}

impl MappingSnapshot {
    fn failed(&mut self, cause: MappingFailure) {
        self.first_failure.get_or_insert(cause);
        self.last_failure = Some(cause);
        match cause {
            MappingFailure::WaitingTimeout => self.waiting_timeouts += 1,
            MappingFailure::AckTimeout => self.ack_timeouts += 1,
            MappingFailure::RemoteTimeout | MappingFailure::RemoteRejected => {
                self.ack_rejected += 1;
                if cause == MappingFailure::RemoteTimeout {
                    self.remote_timeouts += 1;
                }
            }
            MappingFailure::Cancelled => self.cancelled += 1,
            _ => {}
        }
    }

    fn stream_failed(&mut self, reason: Reason) {
        self.failed(if reason == Reason::Cancelled {
            MappingFailure::Cancelled
        } else {
            MappingFailure::StreamFailure
        });
    }
}

impl Table<'_> {
    fn attach(&mut self) {
        self.totals.mapping.last_target_failure = None;
        self.down = None;
        self.limited = None;
        self.refused = None;
        self.parted.clear();
        self.congested = None;
    }

    /// 会话中断不能伪装成目标的正常 EOF：复位仍由主机持有的流。主机已经结束的流
    /// 全部数据都在本地，继续交付。
    fn detach(&mut self, hold: Instant) {
        self.down = Some(hold);
        for (key, flow) in std::mem::take(&mut self.flows) {
            match flow {
                Flow::Opening {
                    socket, accepted, ..
                } => self.wait(socket, accepted),
                Flow::Live(local) if local.host_ended => {
                    self.flows.insert(key, Flow::Live(local));
                }
                Flow::Live(_) => {
                    self.totals.mapping.failed(MappingFailure::Cancelled);
                    self.totals.record_failure(Reason::Cancelled);
                }
                Flow::Closing | Flow::Closed => {}
            }
        }
    }

    fn wait(&mut self, socket: Socket, accepted: Instant) {
        self.last_stream += 1;
        let key = Key::mapping_v1(RULE, self.last_stream);
        let flow = Flow::Opening {
            socket,
            accepted,
            asked: None,
        };
        self.flows.insert(key, flow);
    }

    fn accept(&mut self, stream: TcpStream) {
        let now = Instant::now();
        let _ = stream.set_nodelay(true);
        let socket = Socket::new(stream);
        if self.flows.len() >= self.limits.max_connections {
            self.totals.mapping.failed(MappingFailure::LocalBusy);
            self.totals.record_failure(Reason::Busy);
        } else if self.down.is_some_and(|hold| now >= hold) {
            self.totals.mapping.failed(MappingFailure::Cancelled);
            self.totals.record_failure(Reason::Cancelled);
        } else {
            self.wait(socket, now);
        }
    }

    /// 复位本地连接并释放主机侧的流。
    fn abort(&mut self, key: &Key, reason: Reason) {
        self.totals.mapping.stream_failed(reason);
        self.close_failed(key, reason);
    }

    fn close_failed(&mut self, key: &Key, reason: Reason) {
        let flow = self.flows.get_mut(key).unwrap();
        let hosted = flow.hosted();
        *flow = if hosted { Flow::Closing } else { Flow::Closed };
        self.totals.record_failure(reason);
    }

    /// 发出目标状态变更前先发布其原因；取消其他流不得覆盖这次回执。
    fn answer(&mut self, result: Result<(), (Reason, MappingFailure)>) {
        let mapping = &mut self.totals.mapping;
        mapping.last_target_failure = result.err().map(|(_, cause)| cause);
        if let Some(cause) = mapping.last_target_failure {
            mapping.failed(cause);
        } else {
            mapping.ack_matched += 1;
        }
        self.stats.0.lock().unwrap().mapping = *mapping;
        (self.answered)(result.map_err(|(reason, _)| reason));
    }

    fn expire(&mut self, now: Instant) {
        let full = self.down.is_none() && !self.vacant();
        let due: Vec<_> = self
            .flows
            .iter()
            .filter_map(|(key, flow)| {
                let reason = match flow {
                    Flow::Opening { .. } if self.down.is_some_and(|hold| now >= hold) => {
                        Reason::Cancelled
                    }
                    _ if flow.deadline(&self.limits).is_none_or(|at| now < at) => return None,
                    Flow::Live(local) if !local.waiting() => Reason::Cancelled,
                    _ => Reason::Timeout,
                };
                Some((key.clone(), reason))
            })
            .collect();
        for (key, reason) in due {
            let flow = self.flows.get_mut(&key).unwrap();
            match flow {
                // 主机已经结束，尾部也已写出，只是应用一直没有关闭。
                Flow::Live(local) if local.host_ended && !local.waiting() => *flow = Flow::Closed,
                Flow::Opening { asked, .. } => {
                    let answer = asked.map(|_| reason).or(full.then_some(Reason::Busy));
                    let cause = if reason == Reason::Cancelled {
                        MappingFailure::Cancelled
                    } else if asked.is_some() {
                        MappingFailure::AckTimeout
                    } else {
                        MappingFailure::WaitingTimeout
                    };
                    self.close_failed(&key, reason);
                    if let Some(reason) = answer {
                        self.answer(Err((reason, cause)));
                    } else {
                        self.totals.mapping.failed(cause);
                    }
                }
                _ => self.abort(&key, reason),
            }
        }
    }

    /// 停止接收会拖住所有流，因此不能无限等待读得慢的那一条。
    /// 返回下一次需要重新判断的时刻。
    fn relieve(&mut self, now: Instant) -> Option<Instant> {
        let charge = self.flows.values().map(Flow::charge).sum::<usize>();
        if charge < self.limits.backlog {
            // 恢复接收后立即又满仍是同一次停顿。
            if charge < self.limits.backlog / 8 * 7 {
                self.congested = None;
            }
            return None;
        }
        let since = *self.congested.get_or_insert_with(|| {
            self.steady = (now, 0);
            now
        });
        let paused = self.steady.0 + self.limits.pause;
        let starved = self
            .flows
            .values()
            .filter_map(|flow| match flow {
                Flow::Opening { asked, .. } => *asked,
                _ => None,
            })
            .min()
            .map(|asked| since.max(asked) + self.limits.starve);
        let limit = starved.map_or(paused, |at| at.min(paused));
        if now < limit {
            return Some(limit);
        }
        let (key, _) = self
            .flows
            .iter()
            .max_by_key(|(_, flow)| flow.charge())
            .expect("a backlog belongs to some stream");
        self.abort(&key.clone(), Reason::Overflow);
        self.congested = None;
        self.relieve(now)
    }

    /// 应用关闭写方向后，可能已经离开，也可能还在等响应。静止最久的一条让出名额。
    /// 返回下一条可以让出的时刻。
    fn reclaim(&mut self, now: Instant) -> Option<Instant> {
        if self
            .limited
            .as_ref()
            .is_some_and(|limit| limit.retry_before_reclaim)
        {
            return None;
        }
        let (at, key) = self
            .flows
            .iter()
            .filter_map(|(key, flow)| match flow {
                Flow::Live(local) if local.ended && !local.host_ended && !local.waiting() => {
                    Some((local.progress + IDLE, key))
                }
                _ => None,
            })
            .min()?;
        if now < at {
            return Some(at);
        }
        self.abort(&key.clone(), Reason::Cancelled);
        None
    }

    fn hosted(&self) -> usize {
        self.flows.values().filter(|flow| flow.hosted()).count()
    }

    fn accepted(&self) -> usize {
        self.flows.values().filter(|flow| flow.accepted()).count()
    }

    fn vacant(&self) -> bool {
        let allowed = match &self.limited {
            Some(known) if Instant::now() < known.retry => known.streams,
            Some(known) => known.streams + known.probes,
            None => self.limits.max_streams,
        };
        self.hosted() < allowed.min(self.limits.max_streams)
    }

    /// 主机答复繁忙。返回 false 表示它不是满员，而是不再接受新流：信令断开后主机停止
    /// 接入，直到已有的流全部结束，最长 300 秒。更换会话会中断已有的流，所以只在新
    /// 连接持续无法建立、且主机持有的流明显不到上限时才这样做。
    fn busy(&mut self, asked: Option<Instant>) -> bool {
        let now = Instant::now();
        let hosted = self.accepted();
        self.limited = Some(Limited {
            streams: hosted,
            retry: now + RETRY,
            probes: 1,
            retry_before_reclaim: self
                .parted
                .back()
                .zip(asked)
                .is_some_and(|(fin, syn)| syn < *fin + RETRY),
        });
        let since = match self.refused {
            Some((since, last)) if now < last + RETRY * 2 => since,
            _ => now,
        };
        self.refused = Some((since, now));
        let parted = self.parted.iter().filter(|at| now < **at + PARTING).count();
        let usable = now < since + REFUSED
            || hosted + parted >= self.accepted.max(PLAUSIBLE)
            || self.ceiling.is_some_and(|ceiling| hosted >= ceiling);
        if !usable {
            self.ceiling = Some(hosted);
        }
        usable
    }

    fn survey(&mut self, now: Instant) -> Work {
        self.expire(now);
        let up = self.down.is_none();
        let relief = if up { self.relieve(now) } else { None };
        let mut deadline = relief;
        let mut earliest = |at: Instant| deadline = Some(deadline.map_or(at, |d| d.min(at)));
        let waits = |flow: &Flow| matches!(flow, Flow::Opening { asked: None, .. });
        if up && !self.vacant() && self.flows.values().any(waits) {
            let limited = self.limited.as_ref().map(|known| known.retry);
            if let Some(retry) = limited.filter(|at| now < *at) {
                earliest(retry);
            }
            // 主机收到 FIN 后要过一会儿才腾出名额，先等下一次试探的结果。
            let parting = self.parted.back().map(|at| *at + RETRY);
            if let Some(at) = parting.filter(|at| limited.is_some() && now < *at) {
                earliest(at);
            } else if !self.flows.values().any(|f| matches!(f, Flow::Closing))
                && let Some(at) = self.reclaim(now)
            {
                earliest(at);
            }
        }
        let vacant = self.vacant();
        let mut view = Snapshot {
            connecting: 0,
            active: 0,
            draining: 0,
            ..self.totals
        };
        let mut output = false;
        self.flows.retain(|_, flow| {
            match flow {
                Flow::Closed => return false,
                Flow::Closing => view.draining += 1,
                Flow::Opening { .. } => {
                    view.connecting += 1;
                    if let Some(hold) = self.down {
                        earliest(hold);
                    }
                }
                Flow::Live(local) if local.ended || local.host_ended => view.draining += 1,
                Flow::Live(_) => view.active += 1,
            }
            if let Some(at) = flow.deadline(&self.limits) {
                earliest(at);
            }
            output |= match flow {
                Flow::Opening { asked, .. } => asked.is_none() && vacant,
                Flow::Live(local) => local.has_output(),
                Flow::Closing => true,
                Flow::Closed => false,
            };
            true
        });
        *self.stats.0.lock().unwrap() = view;
        Work {
            output: up && output,
            receive: up && relief.is_none(),
            deadline,
        }
    }

    /// 返回 false 表示主机不再接受新流，应当换一个会话。
    fn receive(&mut self, Frame { key, kind }: Frame<Reply>) -> bool {
        if let Reply::Data(data) = &kind {
            self.steady.1 += data.len();
            if self.steady.1 >= STEADY {
                self.steady = (Instant::now(), 0);
            }
        }
        if matches!(kind, Reply::Malformed) {
            self.totals.mapping.malformed += 1;
        }
        if matches!(kind, Reply::SynAck(_) | Reply::Window(_))
            && !matches!(
                self.flows.get(&key),
                Some(Flow::Opening { asked: Some(_), .. })
            )
        {
            let counters = &mut self.totals.mapping;
            counters.ack_unmatched += 1;
            if matches!(kind, Reply::SynAck(Ok(())) | Reply::Window(_)) {
                counters.unmatched_success += 1;
            }
            let mut pending = self.flows.iter().filter_map(|(key, flow)| {
                matches!(flow, Flow::Opening { asked: Some(_), .. }).then_some(key)
            });
            match (pending.next(), pending.next()) {
                (None, _) => counters.unmatched_no_pending += 1,
                (Some(sent), None) => {
                    for (count, differs) in counters
                        .unmatched_fields
                        .iter_mut()
                        .zip(key.differences(sent))
                    {
                        *count += u64::from(differs);
                    }
                }
                _ => {}
            }
        }
        // 超时或已取消的流仍可能有在途帧。不按“仅有一条待确认流”猜测归属。
        let Some(flow) = self.flows.get_mut(&key) else {
            return true;
        };
        match (&mut *flow, kind) {
            // After a target's terminal message, an upload already in flight
            // can still elicit the host's standard FIN for an unknown key.
            (Flow::Live(local), _) if local.host_ended => {}
            (Flow::Live(local), Reply::Data(data)) => {
                self.totals.bytes_received += data.len() as u64;
                local.receive(data);
            }
            (Flow::Live(local), Reply::Written(total)) => {
                if let Err(reason) = local.written(total) {
                    self.abort(&key, reason);
                }
            }
            (Flow::Live(local), end @ (Reply::Fin | Reply::End(_))) => {
                let outcome = if let Reply::End(result) = end {
                    Some(result)
                } else {
                    None
                };
                match local.finish(outcome) {
                    Ok(n) => self.totals.unconfirmed_bytes += n,
                    Err(Reason::Protocol) if matches!(outcome, Some(Ok(_))) => {
                        self.abort(&key, Reason::Protocol);
                    }
                    Err(reason) => {
                        *flow = Flow::Closed;
                        self.totals.mapping.stream_failed(reason);
                        self.totals.record_failure(reason);
                    }
                }
            }
            (
                Flow::Opening { asked: Some(_), .. },
                ack @ (Reply::SynAck(Ok(())) | Reply::Window(_)),
            ) => {
                let Flow::Opening { socket, .. } = std::mem::replace(flow, Flow::Closed) else {
                    unreachable!()
                };
                let window = if let Reply::Window(bytes) = ack {
                    self.totals.credited += 1;
                    Some(bytes)
                } else {
                    None
                };
                *flow = Flow::Live(Local::new(socket, window));
                let hosted = self.accepted();
                self.accepted = self.accepted.max(hosted);
                self.ceiling = self.ceiling.filter(|ceiling| hosted <= *ceiling);
                self.refused = None;
                self.limited = self.limited.take().and_then(|known| {
                    let probes = known.probes * 2;
                    (hosted + probes < self.limits.max_streams).then(|| Limited {
                        streams: hosted,
                        retry: Instant::now(),
                        probes,
                        retry_before_reclaim: false,
                    })
                });
                self.totals.opened += 1;
                self.answer(Ok(()));
            }
            (Flow::Opening { asked, .. }, Reply::SynAck(Err(reason))) => {
                // 主机没有留下这条流，不欠它 FIN。
                let asked = asked.take();
                let cause = if asked.is_none() {
                    MappingFailure::UnexpectedReply
                } else if reason == Reason::Timeout {
                    MappingFailure::RemoteTimeout
                } else {
                    MappingFailure::RemoteRejected
                };
                self.answer(Err((reason, cause)));
                if reason == Reason::Busy {
                    return self.busy(asked);
                }
                self.close_failed(&key, reason);
            }
            (Flow::Closing, Reply::Fin | Reply::End(_) | Reply::SynAck(Err(_))) => {
                *flow = Flow::Closed
            }
            (Flow::Closing | Flow::Closed, _) => {}
            (Flow::Opening { asked: Some(_), .. }, reply) => {
                // A malformed ACK may follow a successful target dial. Keep
                // the claim until the cancellation is placed on FILE.
                let cause = if matches!(reply, Reply::Malformed) {
                    MappingFailure::Malformed
                } else {
                    MappingFailure::UnexpectedReply
                };
                self.answer(Err((Reason::Protocol, cause)));
                self.close_failed(&key, Reason::Protocol);
            }
            _ => self.abort(&key, Reason::Protocol),
        }
        true
    }

    fn poll_io(&mut self, cx: &mut Context<'_>, scratch: &mut [u8]) -> Poll<()> {
        for range in rotation(&self.io_cursor) {
            for (key, flow) in self.flows.range_mut::<Key, _>(range) {
                let result = match flow {
                    Flow::Opening { socket, .. } => {
                        if !socket.failed(cx) {
                            continue;
                        }
                        Err(Reason::Cancelled)
                    }
                    Flow::Live(local) => match local.poll(cx, scratch) {
                        Poll::Ready(result) => result,
                        Poll::Pending => continue,
                    },
                    _ => continue,
                };
                self.io_cursor = key.clone();
                match result {
                    Ok(true) => *flow = Flow::Closed,
                    Ok(false) => {}
                    Err(reason) => {
                        let key = key.clone();
                        self.abort(&key, reason);
                    }
                }
                return Poll::Ready(());
            }
        }
        Poll::Pending
    }

    fn next_frame(&mut self) -> Frame<Command> {
        let vacant = self.vacant();
        for range in rotation(&self.send_cursor) {
            for (key, flow) in self.flows.range_mut::<Key, _>(range) {
                let kind = match flow {
                    Flow::Opening { asked, .. } if asked.is_none() && vacant => {
                        *asked = Some(Instant::now());
                        self.totals.mapping.syn_queued += 1;
                        Command::SynWithCredit(self.target.clone())
                    }
                    Flow::Live(local) => {
                        let Some(data) = local.take_output() else {
                            continue;
                        };
                        self.totals.bytes_sent += data.len() as u64;
                        Command::Data(data)
                    }
                    Flow::Closing => {
                        *flow = Flow::Closed;
                        let now = Instant::now();
                        while self.parted.front().is_some_and(|at| *at + PARTING <= now) {
                            self.parted.pop_front();
                        }
                        self.parted.push_back(now);
                        Command::Fin
                    }
                    _ => continue,
                };
                self.send_cursor = key.clone();
                return Frame {
                    key: key.clone(),
                    kind,
                };
            }
        }
        unreachable!("next_frame requires pending output")
    }
}

impl Drop for Table<'_> {
    fn drop(&mut self) {
        for flow in self.flows.values() {
            if matches!(flow, Flow::Opening { .. }) || flow.accepted() {
                self.totals.mapping.failed(MappingFailure::Cancelled);
            }
        }
        *self.stats.0.lock().unwrap() = Snapshot {
            connecting: 0,
            active: 0,
            draining: 0,
            ..self.totals
        };
    }
}

async fn accept(listener: &TcpListener) -> io::Result<TcpStream> {
    loop {
        match listener.accept().await {
            Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => {}
            // macOS 把接入前已被复位的 IPv6 连接当作成功返回，却不给地址。mio 随即关闭它，
            // 报告不带系统错误码的 InvalidInput。系统自己的 EINVAL 带错误码，仍要上报。
            Err(e) if e.kind() == io::ErrorKind::InvalidInput && e.raw_os_error().is_none() => {}
            accepted => return accepted.map(|(stream, _)| stream),
        }
    }
}

/// 为 `listener` 接入的每条连接在主机侧打开 `target`，直到停止或监听失败。
///
/// `links` 交来会话，并说明没有会话时新连接等到何时。主机答复打开请求、逾期未答，或
/// 连接因名额用满排队到期时，`answered` 收到结果。
pub async fn viewer(
    listener: TcpListener,
    target: Target,
    limits: ViewerLimits,
    mut links: mpsc::Receiver<Link>,
    stats: Arc<Stats>,
    answered: &(dyn Fn(Result<(), Reason>) + Sync),
    stop: CancellationToken,
) -> io::Result<()> {
    let now = Instant::now();
    let mut table = Table {
        limits,
        target,
        last_stream: 0,
        flows: BTreeMap::new(),
        down: Some(now + limits.open_timeout),
        accepted: 0,
        limited: None,
        refused: None,
        ceiling: None,
        parted: VecDeque::new(),
        congested: None,
        steady: (now, 0),
        io_cursor: Key::numeric(0, 0, 0),
        send_cursor: Key::numeric(0, 0, 0),
        totals: stats.snapshot(),
        stats,
        answered,
    };
    let mut pipe: Option<(mpsc::Receiver<_>, mpsc::Sender<_>, CancellationToken)> = None;
    let mut scratch = vec![0u8; CHUNK];
    loop {
        let work = table.survey(Instant::now());
        if stop.is_cancelled() {
            return Ok(());
        }
        let (incoming, outgoing, refused) = match &mut pipe {
            Some((incoming, outgoing, refused)) => {
                (Some(incoming), Some(&*outgoing), Some(&*refused))
            }
            None => (None, None, None),
        };
        let grace = Instant::now() + limits.open_timeout;
        let change = tokio::select! {
            _ = stop.cancelled() => return Ok(()),
            link = links.recv() => match link {
                None => return Ok(()),
                link => link,
            },
            _ = wait_until(work.deadline) => None,
            frame = async {
                match incoming {
                    Some(incoming) => incoming.recv().await,
                    None => pending().await,
                }
            }, if work.receive => match frame {
                None => Some(Link::Down { hold: grace }),
                Some(frame) => {
                    if !table.receive(frame) && let Some(refused) = refused {
                        refused.cancel();
                    }
                    None
                }
            },
            permit = async {
                match outgoing {
                    Some(outgoing) => outgoing.reserve().await,
                    None => pending().await,
                }
            }, if work.output => match permit {
                Ok(permit) => {
                    permit.send(table.next_frame());
                    None
                }
                Err(_) => Some(Link::Down { hold: grace }),
            },
            _ = async {
                match outgoing {
                    Some(outgoing) => outgoing.closed().await,
                    None => pending().await,
                }
            } => Some(Link::Down { hold: grace }),
            stream = accept(&listener) => {
                table.accept(stream?);
                None
            }
            _ = poll_fn(|cx| table.poll_io(cx, &mut scratch)) => None,
        };
        let Some(change) = change else { continue };
        // 已经收到的帧里可能有某条流的尾部和 FIN。
        if let Some((mut incoming, ..)) = pipe.take() {
            while let Ok(frame) = incoming.try_recv() {
                table.receive(frame);
            }
        }
        match change {
            Link::Down { hold } => table.detach(hold),
            Link::Up {
                incoming,
                outgoing,
                refused,
            } => {
                table.detach(grace);
                table.attach();
                pipe = Some((incoming, outgoing, refused));
            }
        }
    }
}
