// SPDX-License-Identifier: GPL-3.0-or-later
use crate::Limits;
use crate::relay::{Relay, Socket};
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::net::TcpStream;
use tokio::time::Instant;
use uu_wire::{Kind, Reason};

type Dial = Pin<Box<dyn Future<Output = io::Result<TcpStream>> + Send>>;

/// 拨号 future、TCP 和流状态同寿命。移除 Flow 就回收未完成拨号，不会有脱离的任务
/// 在 Reset 或会话退出后重新登记同一条连接。
pub(crate) enum Flow {
    Client {
        socket: Socket,
        service: Option<String>,
        deadline: Instant,
    },
    Dialing {
        dial: Dial,
        window: u32,
        deadline: Instant,
    },
    Announcing {
        socket: Socket,
        window: u32,
        deadline: Instant,
    },
    Live(Relay),
    Reset(Reason),
    Closed(Reason),
}

impl Flow {
    pub fn client(socket: Socket, service: String, limits: Limits) -> Self {
        Self::Client {
            socket,
            service: Some(service),
            deadline: Instant::now() + limits.connect_timeout,
        }
    }

    pub fn dialing(dial: Dial, window: u32, limits: Limits) -> Self {
        Self::Dialing {
            dial,
            window,
            deadline: Instant::now() + limits.connect_timeout,
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        match self {
            Self::Client { deadline, .. }
            | Self::Dialing { deadline, .. }
            | Self::Announcing { deadline, .. } => Some(*deadline),
            Self::Live(relay) => relay.deadline(),
            Self::Reset(_) | Self::Closed(_) => None,
        }
    }

    pub fn reset(&mut self, reason: Reason) {
        *self = if self.unsent_open() {
            Self::Closed(reason)
        } else {
            Self::Reset(reason)
        };
    }

    pub fn unsent_open(&self) -> bool {
        matches!(
            self,
            Self::Client {
                service: Some(_),
                ..
            }
        )
    }

    pub fn has_output(&self) -> bool {
        match self {
            Self::Live(relay) => relay.has_output(),
            Self::Announcing { .. } | Self::Reset(_) => true,
            _ => self.unsent_open(),
        }
    }

    pub fn poll(&mut self, cx: &mut Context<'_>, scratch: &mut [u8]) -> Poll<Result<(), Reason>> {
        match self {
            Self::Client { socket, .. } | Self::Announcing { socket, .. } => {
                if socket.failed(cx) {
                    return Poll::Ready(Err(Reason::Cancelled));
                }
                Poll::Pending
            }
            Self::Dialing {
                dial,
                window,
                deadline,
            } => match dial.as_mut().poll(cx) {
                Poll::Ready(Ok(stream)) => {
                    let socket = Socket::new(stream);
                    if socket.stream.set_nodelay(true).is_err() {
                        return Poll::Ready(Err(Reason::Io));
                    }
                    *self = Self::Announcing {
                        socket,
                        window: *window,
                        deadline: *deadline,
                    };
                    Poll::Ready(Ok(()))
                }
                Poll::Ready(Err(e)) => Poll::Ready(Err(match e.kind() {
                    io::ErrorKind::ConnectionRefused => Reason::Refused,
                    io::ErrorKind::TimedOut => Reason::Timeout,
                    _ => Reason::Io,
                })),
                Poll::Pending => Poll::Pending,
            },
            Self::Live(relay) => relay.poll(cx, scratch),
            _ => Poll::Pending,
        }
    }

    pub fn receive(&mut self, kind: Kind, limits: Limits) -> Result<(), Reason> {
        match kind {
            Kind::Reset(reason) => *self = Self::Closed(reason),
            _ if matches!(self, Self::Reset(_)) => {
                // 已知对端可能仍在等待我们的 Reset，其在途 DATA 不得恢复该流。
            }
            Kind::Ready { window } if window != 0 => {
                let Self::Client {
                    socket,
                    service: None,
                    ..
                } = self
                else {
                    return Err(Reason::Protocol);
                };
                if !matches!(socket.stream.take_error(), Ok(None)) {
                    return Err(Reason::Cancelled);
                }
                let Self::Client { socket, .. } =
                    std::mem::replace(self, Self::Closed(Reason::Cancelled))
                else {
                    unreachable!()
                };
                *self = Self::Live(Relay::new(socket, window, limits));
            }
            _ => match self {
                Self::Live(relay) => relay.receive(kind)?,
                _ => return Err(Reason::Protocol),
            },
        }
        Ok(())
    }

    pub fn take_output(&mut self, limits: Limits) -> Option<Kind> {
        match self {
            Self::Client { service, .. } => service.take().map(|service| Kind::Open {
                service,
                window: limits.window,
            }),
            Self::Announcing { .. } => {
                let Self::Announcing { socket, window, .. } =
                    std::mem::replace(self, Self::Closed(Reason::Io))
                else {
                    unreachable!()
                };
                if !matches!(socket.stream.take_error(), Ok(None)) {
                    return Some(Kind::Reset(Reason::Io));
                }
                *self = Self::Live(Relay::new(socket, window, limits));
                Some(Kind::Ready {
                    window: limits.window,
                })
            }
            Self::Live(relay) => relay.take_output(),
            Self::Reset(reason) => {
                let reset = Kind::Reset(*reason);
                *self = Self::Closed(*reason);
                Some(reset)
            }
            _ => None,
        }
    }
}
