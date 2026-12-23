// SPDX-License-Identifier: GPL-3.0-or-later

use crate::flow::Flow;
use crate::relay::Socket;
use crate::{Limits, Pipe, Snapshot, Stats};
use std::collections::BTreeMap;
use std::future::poll_fn;
use std::io;
use std::net::SocketAddr;
use std::ops::Bound::{Excluded, Included, Unbounded};
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;
use uu_wire::{CHUNK, Frame, Kind, Reason};

pub(crate) enum Role {
    Client(Vec<(Arc<TcpListener>, String)>),
    Host(BTreeMap<String, SocketAddr>),
}

impl Role {
    fn poll_accept(
        &self,
        cx: &mut Context<'_>,
        next: &mut usize,
    ) -> Poll<io::Result<(Socket, String)>> {
        let Self::Client(listeners) = self else {
            return Poll::Pending;
        };
        for _ in 0..listeners.len() {
            let (listener, service) = &listeners[*next];
            *next = (*next + 1) % listeners.len();
            match listener.poll_accept(cx) {
                Poll::Ready(Ok((stream, _))) => {
                    return Poll::Ready(Ok((Socket::new(stream), service.clone())));
                }
                Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::ConnectionAborted => {
                    cx.waker().wake_by_ref();
                }
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => {}
            }
        }
        Poll::Pending
    }
}

struct Session {
    limits: Limits,
    flows: BTreeMap<u64, Flow>,
    last_id: u64,
    io_cursor: u64,
    send_cursor: u64,
    rejection: Option<Frame>,
    reject_first: bool,
    totals: Snapshot,
    stats: Arc<Stats>,
}

struct Work {
    pending_open: bool,
    output: bool,
    deadline: Option<Instant>,
}

impl Snapshot {
    fn record_failure(&mut self, reason: Reason) {
        self.failed += 1;
        self.last_failure = Some(reason);
    }
}

impl Session {
    fn new(limits: Limits, stats: Arc<Stats>) -> Self {
        Self {
            limits,
            flows: BTreeMap::new(),
            last_id: 0,
            io_cursor: 0,
            send_cursor: 0,
            rejection: None,
            reject_first: true,
            totals: stats.snapshot(),
            stats,
        }
    }

    fn survey(&mut self, now: Instant) -> Work {
        let mut work = Work {
            pending_open: false,
            output: self.rejection.is_some(),
            deadline: None,
        };
        let mut view = self.totals;
        self.flows.retain(|_, flow| {
            if matches!(flow, Flow::Live(relay) if relay.complete()) {
                return false;
            }
            if let Some(deadline) = flow.deadline() {
                if now >= deadline {
                    flow.reset(Reason::Timeout);
                } else {
                    work.deadline = Some(work.deadline.map_or(deadline, |d| d.min(deadline)));
                }
            }
            match flow {
                Flow::Closed(reason) => {
                    self.totals.record_failure(*reason);
                    return false;
                }
                Flow::Live(relay) if !relay.draining() => view.active += 1,
                Flow::Live(_) | Flow::Reset(_) => view.draining += 1,
                _ => view.connecting += 1,
            }
            work.pending_open |= flow.unsent_open();
            work.output |= flow.has_output();
            true
        });
        view.failed = self.totals.failed;
        view.last_failure = self.totals.last_failure;
        *self.stats.0.lock().unwrap() = view;
        work
    }

    fn accept(&mut self, socket: Socket, service: String) -> io::Result<()> {
        if self.flows.len() >= self.limits.max_streams {
            self.totals.record_failure(Reason::Busy);
            return Ok(());
        }
        if socket.stream.set_nodelay(true).is_err() {
            self.totals.record_failure(Reason::Io);
            return Ok(());
        }
        self.last_id = self
            .last_id
            .checked_add(1)
            .ok_or_else(|| io::Error::other("stream IDs exhausted"))?;
        self.flows
            .insert(self.last_id, Flow::client(socket, service, self.limits));
        Ok(())
    }

    fn open(
        &mut self,
        id: u64,
        service: String,
        window: u32,
        services: &BTreeMap<String, SocketAddr>,
        quiescing: bool,
    ) {
        let stale = id <= self.last_id;
        self.last_id = self.last_id.max(id);
        let reason = if stale || window == 0 {
            Reason::Protocol
        } else if quiescing || self.flows.len() >= self.limits.max_streams {
            Reason::Busy
        } else if let Some(&target) = services.get(&service) {
            let pending = Flow::dialing(Box::pin(TcpStream::connect(target)), window, self.limits);
            self.flows.insert(id, pending);
            return;
        } else {
            Reason::NotAllowed
        };
        self.rejection = Some(Frame {
            id,
            kind: Kind::Reset(reason),
        });
        self.totals.record_failure(reason);
    }

    fn receive(&mut self, frame: Frame, role: &Role, quiescing: bool) -> io::Result<()> {
        let Frame { id, kind } = frame;
        if let Some(flow) = self.flows.get_mut(&id) {
            let bytes = data_bytes(&kind);
            let ready = matches!(kind, Kind::Ready { .. });
            if let Err(reason) = flow.receive(kind, self.limits) {
                flow.reset(reason);
            } else if matches!(flow, Flow::Live(_)) {
                self.totals.bytes_received += bytes;
                self.totals.opened += u64::from(ready);
            }
        } else if let (Kind::Open { service, window }, Role::Host(services)) = (kind, role) {
            self.open(id, service, window, services, quiescing);
        } else if id > self.last_id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "frame before Open",
            ));
        }
        // 对端还未收到 Reset 时可能有在途帧。流 ID 在本代会话内不复用。
        Ok(())
    }

    fn poll_io(&mut self, cx: &mut Context<'_>, scratch: &mut [u8]) -> Poll<()> {
        for range in rotation(self.io_cursor) {
            for (&id, flow) in self.flows.range_mut(range) {
                if let Poll::Ready(result) = flow.poll(cx, scratch) {
                    self.io_cursor = id;
                    if let Err(reason) = result {
                        flow.reset(reason);
                    }
                    return Poll::Ready(());
                }
            }
        }
        Poll::Pending
    }

    fn next_frame(&mut self) -> Frame {
        if self.reject_first
            && let Some(rejection) = self.rejection.take()
        {
            self.reject_first = false;
            return rejection;
        }
        for range in rotation(self.send_cursor) {
            for (&id, flow) in self.flows.range_mut(range) {
                if let Some(kind) = flow.take_output(self.limits) {
                    self.send_cursor = id;
                    self.reject_first = true;
                    self.totals.bytes_sent += data_bytes(&kind);
                    self.totals.opened += u64::from(matches!(kind, Kind::Ready { .. }));
                    return Frame { id, kind };
                }
            }
        }
        self.rejection
            .take()
            .expect("next_frame requires pending output")
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        for flow in self.flows.values() {
            self.totals.record_failure(match flow {
                Flow::Closed(reason) | Flow::Reset(reason) => *reason,
                _ => Reason::Cancelled,
            });
        }
        self.flows.clear();
        *self.stats.0.lock().unwrap() = self.totals;
    }
}

fn data_bytes(kind: &Kind) -> u64 {
    match kind {
        Kind::Data(b) => b.len() as u64,
        _ => 0,
    }
}

/// 每次从上次有进展的流之后开始，单次读、写、发送均不超过一个块。
fn rotation(cursor: u64) -> [impl std::ops::RangeBounds<u64>; 2] {
    [(Excluded(cursor), Unbounded), (Unbounded, Included(cursor))]
}

async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(instant) => sleep_until(instant).await,
        None => std::future::pending().await,
    }
}

fn disconnected(stop: &CancellationToken) -> io::Result<()> {
    // 在同一个 stop 上下线的管道另一端可能已经先退出，不能随机报作断流。
    if stop.is_cancelled() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "mapping transport closed",
        ))
    }
}

pub(crate) async fn run(
    mut role: Role,
    mut pipe: Pipe,
    limits: Limits,
    stats: Arc<Stats>,
    stop: CancellationToken,
) -> io::Result<()> {
    limits.check()?;
    let mut session = Session::new(limits, stats);
    let mut scratch = vec![0u8; CHUNK];
    let mut next = 0;
    let mut blocked = None;
    loop {
        let now = Instant::now();
        let work = session.survey(now);
        if stop.is_cancelled() {
            return Ok(());
        }
        let quiescing = pipe.quiesce.is_cancelled();
        if quiescing {
            if let Role::Client(listeners) = &mut role {
                listeners.clear();
            }
            if session.flows.is_empty() && session.rejection.is_none() {
                return Ok(());
            }
        }
        let mut deadline = work.deadline;
        if work.output {
            let at = *blocked.get_or_insert(now + limits.stall_timeout);
            if now >= at {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "mapping send stalled",
                ));
            }
            deadline = Some(deadline.map_or(at, |d| d.min(at)));
        } else {
            blocked = None;
        }
        // 无共享回调等待特定流。只保留一个尚未发出的 Open，轮转也不会打乱流 ID
        // 分配顺序。拒绝没有流表项的 Open 时也只占一格，管道满则暂停读取下一帧。
        tokio::select! {
            _ = stop.cancelled() => return Ok(()),
            _ = pipe.quiesce.cancelled(), if !quiescing => {}
            _ = pipe.outgoing.closed() => {
                // 对端排空完成后可能先关闭自己的接收端。不能因此丢掉已发送的最终确认。
                if pipe.quiesce.is_cancelled() && !work.output && let Ok(frame) = pipe.incoming.try_recv() {
                    session.receive(frame, &role, true)?;
                } else {
                    return disconnected(&stop);
                }
            }
            _ = wait_until(deadline) => {}
            next_frame = pipe.incoming.recv(), if session.rejection.is_none() => {
                let Some(frame) = next_frame else { return disconnected(&stop); };
                session.receive(frame, &role, pipe.quiesce.is_cancelled())?;
            }
            permit = pipe.outgoing.reserve(), if work.output => {
                let Ok(permit) = permit else { return disconnected(&stop); };
                permit.send(session.next_frame());
                blocked = None;
            }
            accepted = poll_fn(|cx| role.poll_accept(cx, &mut next)), if !quiescing && !work.pending_open => {
                let (socket, service) = accepted?;
                if !pipe.quiesce.is_cancelled() {
                    session.accept(socket, service)?;
                }
            }
            _ = poll_fn(|cx| session.poll_io(cx, &mut scratch)) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn cancellation_releases_a_dial_before_its_result_can_arrive() {
        let limits = Limits::default();
        let mut session = Session::new(limits, Arc::default());
        let (tx, rx) = oneshot::channel::<io::Result<TcpStream>>();
        let waiting = Flow::dialing(Box::pin(async move { rx.await.unwrap() }), 64, limits);
        session.flows.insert(1, waiting);
        let role = Role::Host(BTreeMap::new());
        let mut scratch = vec![0; CHUNK];
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(session.poll_io(&mut cx, &mut scratch).is_pending());
        assert!(!tx.is_closed());
        session
            .receive(
                Frame {
                    id: 1,
                    kind: Kind::Reset(Reason::Cancelled),
                },
                &role,
                false,
            )
            .unwrap();
        assert!(tx.is_closed());
        assert!(!session.survey(Instant::now()).output);
        assert!(session.flows.is_empty());
        assert_eq!(session.stats.snapshot().failed, 1);
    }
}
