//! Measure successful writes, not bytes read ahead of a slow or failed peer.
//! The existing proxy core owns all counters for SOCKS flows.
use crate::events::Events;
use serde_json::{Value, json};
use std::cell::Cell;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf, copy_bidirectional};
use tokio::time::{Duration, Instant, MissedTickBehavior, interval_at};

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub enum Link {
    Direct(IpAddr),
    Socks { proxy: u16, peer: u16 },
}

pub struct Flow {
    events: Events,
    key: Value,
    direct: bool,
    up: Cell<u64>,
    down: Cell<u64>,
}

impl Flow {
    pub fn open(
        events: &Events,
        id: u64,
        src: SocketAddr,
        dst: SocketAddr,
        link: Link,
    ) -> Option<Self> {
        if !events.activity {
            return None;
        }
        let mut key = json!({"event":"flow", "id":id, "openedAtMs":now_ms(),
            "ip":dst.ip(), "port":dst.port(), "sourceIP":src.ip(), "sourcePort":src.port()});
        match link {
            Link::Direct(ip) => key["realIP"] = ip.to_string().into(),
            Link::Socks { proxy, peer } => {
                key["proxyPort"] = proxy.into();
                key["peerPort"] = peer.into();
            }
        }
        let flow = Self {
            events: events.clone(),
            key,
            direct: matches!(link, Link::Direct(_)),
            up: Cell::new(0),
            down: Cell::new(0),
        };
        flow.emit("open");
        Some(flow)
    }

    fn emit(&self, phase: &str) {
        let mut event = self.key.clone();
        event["phase"] = phase.into();
        event["sampledAtMs"] = now_ms().into();
        event["upBytes"] = self.up.get().into();
        event["downBytes"] = self.down.get().into();
        self.events.send(event);
    }
}

// Also emit the final sample when an I/O error or session cancellation drops
// the copy future before Tokio can return its normal end-of-stream totals.
impl Drop for Flow {
    fn drop(&mut self) {
        self.emit("close");
    }
}

struct Counted<'a, T> {
    stream: &'a mut T,
    written: &'a Cell<u64>,
}

impl<T: AsyncRead + Unpin> AsyncRead for Counted<'_, T> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.get_mut().stream).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Counted<'_, T> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let result = Pin::new(&mut *this.stream).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = result {
            this.written.set(this.written.get() + n as u64);
        }
        result
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.get_mut().stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.get_mut().stream).poll_shutdown(cx)
    }
}

pub async fn copy<A, B>(client: &mut A, upstream: &mut B, active: Option<Flow>) -> io::Result<()>
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let Some(flow) = active.as_ref().filter(|flow| flow.direct) else {
        return copy_bidirectional(client, upstream).await.map(|_| ());
    };
    let mut client = Counted {
        stream: client,
        written: &flow.down,
    };
    let mut upstream = Counted {
        stream: upstream,
        written: &flow.up,
    };
    let transfer = copy_bidirectional(&mut client, &mut upstream);
    tokio::pin!(transfer);
    let period = Duration::from_secs(1);
    let mut ticks = interval_at(Instant::now() + period, period);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            result = &mut transfer => return result.map(|_| ()),
            _ = ticks.tick() => flow.emit("sample"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

    #[tokio::test]
    async fn clean_half_close_counts_each_direction_once() {
        let (events, mut rx) = Events::test_channel();
        let dst = "[2001:db8::1]:443".parse::<SocketAddr>().unwrap();
        let src = "[fd00::2]:30000".parse().unwrap();
        let flow = Flow::open(&events, 1, src, dst, Link::Direct(dst.ip()));
        let (mut client, mut a) = duplex(16);
        let (mut b, mut server) = duplex(16);
        let peers = async {
            client.write_all(b"upload").await.unwrap();
            client.shutdown().await.unwrap();
            let mut request = Vec::new();
            server.read_to_end(&mut request).await.unwrap();
            assert_eq!(request, b"upload");
            server.write_all(b"complete").await.unwrap();
            server.shutdown().await.unwrap();
            let mut reply = Vec::new();
            client.read_to_end(&mut reply).await.unwrap();
            assert_eq!(reply, b"complete");
        };
        let (result, ()) = tokio::join!(copy(&mut a, &mut b, flow), peers);
        result.unwrap();
        assert_eq!(rx.recv().await.unwrap()["phase"], "open");
        let close = rx.recv().await.unwrap();
        assert_eq!(close["phase"], "close");
        assert_eq!(close["upBytes"], 6);
        assert_eq!(close["downBytes"], 8);
        assert_eq!(close["realIP"], "2001:db8::1");
    }

    #[tokio::test]
    async fn direct_samples_and_final_partial_write_are_exact() {
        let (events, mut rx) = Events::test_channel();
        let dst = "192.0.2.3:443".parse::<SocketAddr>().unwrap();
        let src = "10.0.0.2:30000".parse().unwrap();
        let flow = Flow::open(&events, 1, src, dst, Link::Direct(dst.ip()));
        let (mut client, mut a) = duplex(16);
        let (mut b, mut server) = duplex(4);
        let transfer = copy(&mut a, &mut b, flow);
        let monitor = async move {
            let opened = rx.recv().await.unwrap();
            assert_eq!(opened["phase"], "open");
            assert_eq!(opened["realIP"], "192.0.2.3");
            client.write_all(b"upload").await.unwrap();
            server.write_all(b"down").await.unwrap();
            let mut buf = [0; 4];
            client.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"down");
            let sample = rx.recv().await.unwrap();
            assert_eq!(sample["phase"], "sample");
            assert_eq!(sample["upBytes"], 4);
            assert_eq!(sample["downBytes"], 4);
            drop(server);
            let close = rx.recv().await.unwrap();
            assert_eq!(close["phase"], "close");
            assert_eq!(close["openedAtMs"], opened["openedAtMs"]);
            assert_eq!(close["upBytes"], 4);
            assert_eq!(close["downBytes"], 4);
        };
        let (result, ()) = tokio::join!(transfer, monitor);
        assert!(result.is_err());
    }
}
