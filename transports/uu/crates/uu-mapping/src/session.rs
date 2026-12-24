// SPDX-License-Identifier: GPL-3.0-or-later

use crate::flow::Flow;
use crate::{Limits, Pipe, Snapshot, Stats};
use std::collections::BTreeMap;
use std::future::poll_fn;
use std::io;
use std::net::IpAddr;
use std::ops::Bound::{Excluded, Included, Unbounded};
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::net::TcpStream;
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;
use uu_wire::{CHUNK, Frame, Key, Reason, Reply, Request, Target};

struct Session {
    limits: Limits,
    loopback_only: bool,
    flows: BTreeMap<Key, Flow>,
    io_cursor: Key,
    send_cursor: Key,
    rejection: Option<Frame<Reply>>,
    reject_first: bool,
    totals: Snapshot,
    stats: Arc<Stats>,
}

struct Work {
    output: bool,
    deadline: Option<Instant>,
}

impl Snapshot {
    pub(crate) fn record_failure(&mut self, reason: Reason) {
        self.failed += 1;
        self.last_failure = Some(reason);
    }
}

impl Session {
    fn new(limits: Limits, loopback_only: bool, stats: Arc<Stats>) -> Self {
        Self {
            limits,
            loopback_only,
            flows: BTreeMap::new(),
            io_cursor: Key::numeric(0, 0, 0),
            send_cursor: Key::numeric(0, 0, 0),
            rejection: None,
            reject_first: true,
            totals: stats.snapshot(),
            stats,
        }
    }

    fn survey(&mut self, now: Instant) -> Work {
        let mut work = Work {
            output: self.rejection.is_some(),
            deadline: None,
        };
        self.totals.connecting = 0;
        self.totals.active = 0;
        self.totals.draining = 0;
        self.flows.retain(|_, flow| {
            if let Some(deadline) = flow.deadline() {
                if now >= deadline {
                    flow.fail(Reason::Timeout);
                } else {
                    work.deadline = Some(work.deadline.map_or(deadline, |d| d.min(deadline)));
                }
            }
            match flow {
                Flow::Closed(reason) => {
                    if let Some(reason) = reason {
                        self.totals.record_failure(*reason);
                    }
                    return false;
                }
                Flow::Live(relay) if !relay.draining() => self.totals.active += 1,
                Flow::Live(_) | Flow::Closing(..) => self.totals.draining += 1,
                _ => self.totals.connecting += 1,
            }
            work.output |= flow.has_output();
            true
        });
        *self.stats.0.lock().unwrap() = self.totals;
        work
    }

    fn open(
        &mut self,
        key: Key,
        target: Result<Target, Reason>,
        quiescing: bool,
        credit: bool,
    ) -> Result<(), Reason> {
        if quiescing || self.flows.len() >= self.limits.max_streams {
            return Err(Reason::Busy);
        }
        let Target { host, port } = target?;
        // Never consult DNS outside an isolated test issuer's scope. Normal
        // sessions resolve names on the Linux host, not on the viewer.
        let host = host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(&host);
        let dial = if self.loopback_only {
            let ip = host
                .parse::<IpAddr>()
                .ok()
                .filter(IpAddr::is_loopback)
                .ok_or(Reason::InvalidTarget)?;
            Flow::Dialing(
                Box::pin(TcpStream::connect((ip, port))),
                Instant::now() + self.limits.connect_timeout,
                credit,
            )
        } else {
            Flow::Dialing(
                Box::pin(TcpStream::connect((host.to_owned(), port))),
                Instant::now() + self.limits.connect_timeout,
                credit,
            )
        };
        self.flows.insert(key, dial);
        Ok(())
    }

    fn receive(&mut self, Frame { key, kind }: Frame<Request>, quiescing: bool) {
        if let Some(flow) = self.flows.get_mut(&key) {
            if let Request::Data(b) = &kind {
                self.totals.bytes_received += b.len() as u64;
            }
            flow.receive(kind);
            return;
        }
        let (target, credit) = match kind {
            Request::SynWithCredit(target) => (Ok(target), true),
            Request::Syn(target) => (target, false),
            Request::Data(_) => {
                self.rejection = Some(Frame {
                    key,
                    kind: Reply::Fin,
                });
                return;
            }
            Request::Fin => return,
        };
        if let Err(reason) = self.open(key.clone(), target, quiescing, credit) {
            self.totals.record_failure(reason);
            self.rejection = Some(Frame {
                key,
                kind: Reply::SynAck(Err(reason)),
            });
        }
    }

    fn poll_io(&mut self, cx: &mut Context<'_>, scratch: &mut [u8]) -> Poll<()> {
        for range in rotation(&self.io_cursor) {
            for (key, flow) in self.flows.range_mut::<Key, _>(range) {
                if flow.poll(cx, scratch).is_ready() {
                    self.io_cursor = key.clone();
                    return Poll::Ready(());
                }
            }
        }
        Poll::Pending
    }

    fn next_frame(&mut self) -> Frame<Reply> {
        if self.reject_first
            && let Some(rejection) = self.rejection.take()
        {
            self.reject_first = false;
            return rejection;
        }
        for range in rotation(&self.send_cursor) {
            for (key, flow) in self.flows.range_mut::<Key, _>(range) {
                if let Some(kind) = flow.take_output(self.limits) {
                    self.send_cursor = key.clone();
                    self.reject_first = true;
                    match &kind {
                        Reply::Data(b) => self.totals.bytes_sent += b.len() as u64,
                        Reply::SynAck(Ok(())) => self.totals.opened += 1,
                        Reply::Window(_) => {
                            self.totals.opened += 1;
                            self.totals.credited += 1;
                        }
                        _ => {}
                    }
                    return Frame {
                        key: key.clone(),
                        kind,
                    };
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
            match flow {
                Flow::Closed(None) => {}
                Flow::Closed(Some(reason)) | Flow::Closing(_, Some(reason)) => {
                    self.totals.record_failure(*reason)
                }
                _ => self.totals.record_failure(Reason::Cancelled),
            }
        }
        self.totals.active = 0;
        self.totals.draining = 0;
        self.totals.connecting = 0;
        *self.stats.0.lock().unwrap() = self.totals;
    }
}

pub(crate) fn rotation(cursor: &Key) -> [impl std::ops::RangeBounds<Key> + use<>; 2] {
    [
        (Excluded(cursor.clone()), Unbounded),
        (Unbounded, Included(cursor.clone())),
    ]
}

pub(crate) async fn wait_until(deadline: Option<Instant>) {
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
    mut pipe: Pipe,
    limits: Limits,
    loopback_only: bool,
    stats: Arc<Stats>,
    stop: CancellationToken,
) -> io::Result<()> {
    limits.check()?;
    let mut session = Session::new(limits, loopback_only, stats);
    let mut scratch = vec![0u8; CHUNK];
    let mut blocked = None;
    loop {
        let now = Instant::now();
        let work = session.survey(now);
        if stop.is_cancelled() {
            return Ok(());
        }
        let quiescing = pipe.quiesce.is_cancelled();
        if quiescing && session.flows.is_empty() && session.rejection.is_none() {
            return Ok(());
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
        // Keep only one rejection outside the flow budget. Preserve progress
        // of established streams even under a burst of failed SYN requests.
        tokio::select! {
            _ = stop.cancelled() => return Ok(()),
            _ = pipe.quiesce.cancelled(), if !quiescing => {}
            _ = pipe.outgoing.closed() => return disconnected(&stop),
            _ = wait_until(deadline) => {}
            next_frame = pipe.incoming.recv(), if session.rejection.is_none() => {
                let Some(frame) = next_frame else { return disconnected(&stop); };
                session.receive(frame, pipe.quiesce.is_cancelled());
            }
            permit = pipe.outgoing.reserve(), if work.output => {
                let Ok(permit) = permit else { return disconnected(&stop); };
                permit.send(session.next_frame());
                blocked = None;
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
        let mut session = Session::new(limits, true, Arc::default());
        let (tx, rx) = oneshot::channel::<io::Result<TcpStream>>();
        let key = Key::numeric(1, 1, 1);
        let waiting = Flow::Dialing(
            Box::pin(async move { rx.await.unwrap() }),
            Instant::now() + limits.connect_timeout,
            false,
        );
        session.flows.insert(key.clone(), waiting);
        let mut scratch = vec![0; CHUNK];
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(session.poll_io(&mut cx, &mut scratch).is_pending());
        assert!(!tx.is_closed());
        session.receive(
            Frame {
                key,
                kind: Request::Fin,
            },
            false,
        );
        assert!(tx.is_closed());
        assert!(!session.survey(Instant::now()).output);
        assert!(session.flows.is_empty());
        assert_eq!(session.stats.snapshot().failed, 1);
    }
}
