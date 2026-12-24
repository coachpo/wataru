// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{
    Limits,
    relay::{Relay, Socket},
};
use std::{
    io,
    pin::Pin,
    task::{Context, Poll, ready},
};
use tokio::{net::TcpStream, time::Instant};
use uu_wire::{Reason, Reply, Request};

type Dial = Pin<Box<dyn Future<Output = io::Result<TcpStream>> + Send>>;

/// Owning the dial here lets an incoming FIN or lost room cancel it without
/// any detached task registering a stale connection under a reused key.
pub(crate) enum Flow {
    Dialing(Dial, Instant, bool),
    Announcing(Socket, bool),
    Live(Relay),
    Closing(Reply, Option<Reason>),
    Closed(Option<Reason>),
}

impl Flow {
    pub fn deadline(&self) -> Option<Instant> {
        match self {
            Self::Dialing(_, deadline, _) => Some(*deadline),
            Self::Live(relay) => relay.deadline,
            _ => None,
        }
    }

    pub fn fail(&mut self, reason: Reason) {
        *self = match self {
            Self::Dialing(..) | Self::Announcing(..) => {
                Self::Closing(Reply::SynAck(Err(reason)), Some(reason))
            }
            Self::Live(relay) if relay.viewer_fin => Self::Closed(Some(reason)),
            Self::Live(relay) => Self::Closing(relay.end(Some(reason)), Some(reason)),
            _ => Self::Closing(Reply::Fin, Some(reason)),
        };
    }

    pub fn receive(&mut self, kind: Request) {
        match (&mut *self, kind) {
            (Self::Live(relay), Request::Data(data)) => {
                if let Err(reason) = relay.receive(data) {
                    self.fail(reason);
                }
            }
            (Self::Live(relay), Request::Fin) => relay.finish(),
            (Self::Dialing(..) | Self::Announcing(..), Request::Fin) => {
                *self = Self::Closed(Some(Reason::Cancelled))
            }
            (Self::Closing(..) | Self::Closed(_), _) => {}
            _ => self.fail(Reason::Protocol),
        }
    }

    pub fn has_output(&self) -> bool {
        match self {
            Self::Announcing(..) | Self::Closing(..) => true,
            Self::Live(relay) => relay.has_output(),
            _ => false,
        }
    }

    pub fn poll(&mut self, cx: &mut Context<'_>, scratch: &mut [u8]) -> Poll<()> {
        match self {
            Self::Dialing(dial, _, credit) => match ready!(dial.as_mut().poll(cx)) {
                Ok(stream) => {
                    if stream.set_nodelay(true).is_ok() {
                        *self = Self::Announcing(Socket::new(stream), *credit);
                    } else {
                        self.fail(Reason::Io);
                    }
                }
                Err(e) => self.fail(match e.kind() {
                    io::ErrorKind::ConnectionRefused => Reason::Refused,
                    io::ErrorKind::TimedOut => Reason::Timeout,
                    _ => Reason::Io,
                }),
            },
            Self::Live(relay) => match ready!(relay.poll(cx, scratch)) {
                Ok(true) if relay.viewer_fin => *self = Self::Closed(None),
                Ok(true) => *self = Self::Closing(relay.end(None), None),
                Ok(false) => {}
                Err(reason) => self.fail(reason),
            },
            _ => return Poll::Pending,
        }
        Poll::Ready(())
    }

    pub fn take_output(&mut self, limits: Limits) -> Option<Reply> {
        match self {
            Self::Live(relay) => relay.take_output(),
            Self::Announcing(..) => {
                let Self::Announcing(socket, credit) = std::mem::replace(self, Self::Closed(None))
                else {
                    unreachable!()
                };
                // The ACK enters the same ordered queue before the target
                // can emit its first byte, even for server-first protocols.
                *self = Self::Live(Relay::new(socket, limits, credit));
                Some(if credit {
                    Reply::Window(limits.buffer_bytes as u64)
                } else {
                    Reply::SynAck(Ok(()))
                })
            }
            Self::Closing(_, reason) => {
                let closed = Self::Closed(*reason);
                let Self::Closing(reply, _) = std::mem::replace(self, closed) else {
                    unreachable!()
                };
                Some(reply)
            }
            _ => None,
        }
    }
}
