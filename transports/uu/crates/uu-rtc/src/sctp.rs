// SPDX-License-Identifier: GPL-3.0-or-later

//! What a viewer corrects on the wire between its SCTP association and DTLS.
//! The pinned SCTP implementation runs on both ends and the host cannot be
//! changed, so two of its limits are met here, for both directions:
//!
//! Delayed acknowledgement works once. After its timer has fired, the next
//! lone packet is never acknowledged, and the sender's window collapses to one
//! packet when it retransmits. Every DATA chunk therefore asks for an
//! immediate acknowledgement (RFC 7053): outgoing ones from the host, incoming
//! ones from this end.
//!
//! After a loss, only one packet is repaired per round trip. A slow start that
//! overruns the slowest link loses hundreds and stalls every stream for
//! seconds. The window that acknowledgements advertise therefore bounds the
//! data in flight. It grows quickly only until a round trip shows that packets
//! queue up on the path, and shrinks after a loss.

use crate::link::Transport;
use async_trait::async_trait;
use crc::{CRC_32_ISCSI, Crc};
use std::{
    any::Any,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use webrtc_util::{Conn, Result};

static CHECKSUM: Crc<u32> = Crc::<u32>::new(&CRC_32_ISCSI);
const HEADER: usize = 12;
const DATA: u8 = 0;
const DATA_HEADER: usize = 16;
const IMMEDIATE: u8 = 8;
const SACK: u8 = 3;
/// Payload of a full packet.
const PACKET: u32 = 1163;
const QUEUE_GRANULARITY: Duration = Duration::from_millis(6);
pub(crate) const MAX_QUEUED: usize = Window::MAX as usize;

fn after(a: u32, b: u32) -> bool {
    a.wrapping_sub(b) as i32 > 0
}

/// Limit for the data in flight in one direction.
struct Window {
    limit: u32,
    cumulative: Option<u32>,
    /// Acknowledgements in a row that report the same missing packet.
    missing: u32,
    /// Losses up to this packet belong to the last reduction.
    recovery: Option<u32>,
    reduced: bool,
}

impl Window {
    const MIN: u32 = 32 * 1024;
    const START: u32 = 64 * 1024;
    /// Neither end queues more than this for the network.
    const MAX: u32 = 1024 * 1024;

    fn new() -> Self {
        Self {
            limit: Self::START,
            cumulative: None,
            missing: 0,
            recovery: None,
            reduced: false,
        }
    }

    /// An acknowledgement passes. `highest` is the last packet that arrived,
    /// beyond any gap.
    fn acknowledged(&mut self, cumulative: u32, highest: u32) {
        let previous = *self.cumulative.get_or_insert(cumulative);
        if after(cumulative, previous) {
            self.cumulative = Some(cumulative);
            self.missing = 0;
            self.recovery = self.recovery.filter(|end| after(*end, cumulative));
        }
        if highest != cumulative && self.recovery.is_none() {
            // Reordering alone also reports a gap, but not for long.
            self.missing += 1;
            if self.missing > 3 {
                self.limit = (self.limit / 10 * 7).max(Self::MIN);
                self.recovery = Some(highest);
                self.reduced = true;
            }
        }
    }

    /// A round trip has used the whole window. Whatever overruns the path
    /// costs a round trip per packet, so probe in small steps once it queues
    /// or has lost anything.
    fn filled(&mut self, queues: bool) {
        if self.recovery.is_none() {
            self.limit += if queues || self.reduced {
                2 * PACKET
            } else {
                (self.limit / 4).min(Self::START)
            };
            self.limit = self.limit.min(Self::MAX);
        }
    }

    fn missing_any(&self) -> bool {
        self.missing != 0 || self.recovery.is_some()
    }
}

/// The shortest recent round trip, which had the least to wait for. A machine
/// that changes networks forgets the old path after a while.
struct Shortest {
    past: Duration,
    current: Duration,
    since: Instant,
}

impl Shortest {
    const PERIOD: Duration = Duration::from_secs(10);

    fn add(&mut self, sample: Duration, now: Instant) {
        if now - self.since > Self::PERIOD {
            self.past = std::mem::replace(&mut self.current, sample);
            self.since = now;
        }
        self.current = self.current.min(sample);
    }

    fn get(&self) -> Duration {
        self.past.min(self.current)
    }
}

/// One FILE channel per association. Do not pace it until the host has
/// accepted a stream without upload credit. Never change the wire format.
#[derive(Clone, Default)]
pub(crate) struct LegacyUpload(Arc<AtomicUsize>);

impl LegacyUpload {
    pub fn negotiated(&self, credit: bool) {
        // A subsequent SYN_ACK cannot reset a learned bandwidth estimate.
        let initial = if credit { MAX_QUEUED } else { uu_wire::CHUNK };
        self.0.fetch_max(initial, Ordering::Relaxed);
    }

    pub fn high(&self) -> usize {
        match self.0.load(Ordering::Relaxed) {
            0 => MAX_QUEUED,
            limit => limit,
        }
    }
}

/// Both directions share the path and with it the shortest round trip.
struct Path {
    base: Shortest,
    upload: Window,
    download: Window,
    /// A packet on its way to the host: its number, when it left and whether
    /// the window was full.
    sent: Option<(u32, Instant, bool)>,
    /// The payload total that completes one window from the host, and when
    /// the acknowledgement that allowed it left.
    awaited: Option<(u64, Instant)>,
    received: u64,
    legacy: LegacyUpload,
    sample: Option<(u32, Instant)>,
}

impl Path {
    fn new(now: Instant) -> Self {
        Self {
            base: Shortest {
                past: Duration::MAX,
                current: Duration::MAX,
                since: now,
            },
            upload: Window::new(),
            download: Window::new(),
            sent: None,
            awaited: None,
            received: 0,
            legacy: LegacyUpload::default(),
            sample: None,
        }
    }

    fn queues(&self, elapsed: Duration) -> bool {
        let base = self.base.get();
        elapsed > base + (base / 6).max(QUEUE_GRANULARITY)
    }

    /// Bound bursts into a legacy host without imposing a fixed upload rate.
    /// SACKs measure transport delivery, not bytes consumed by the TCP target.
    /// Average at least one RTT and avoid treating compressed local ACKs as
    /// sustained bandwidth. A high/low pair of 2 BDP / 1 BDP allows refilling
    /// the channel while a round trip's worth of bytes is still in flight.
    fn sample_upload(&mut self, cumulative: u32, now: Instant) {
        if self.legacy.high() == MAX_QUEUED {
            return;
        }
        let (previous, since) = *self.sample.get_or_insert((cumulative, now));
        let rtt = self.base.get();
        let elapsed = now - since;
        if elapsed < rtt.max(QUEUE_GRANULARITY) || !after(cumulative, previous) {
            return;
        }
        self.sample = Some((cumulative, now));
        let bytes = u128::from(cumulative.wrapping_sub(previous)) * u128::from(PACKET);
        let burst = 2 * bytes * rtt.as_micros() / elapsed.as_micros();
        self.legacy
            .0
            .fetch_max(burst.min(MAX_QUEUED as u128) as usize, Ordering::Relaxed);
    }

    fn data(&mut self, number: u32, size: usize, outgoing: bool, now: Instant) {
        if outgoing {
            if self.sent.is_none() && !self.upload.missing_any() {
                let ahead = number.wrapping_sub(self.upload.cumulative.unwrap_or(number));
                let full =
                    u64::from(ahead) * u64::from(PACKET) >= u64::from(self.upload.limit) / 4 * 3;
                self.sent = Some((number, now, full));
            }
            return;
        }
        self.received += size as u64;
        if let Some((total, since)) = self.awaited
            && self.received >= total
        {
            self.awaited = None;
            let elapsed = now - since;
            // Shorter than the path allows: this was no full window.
            if elapsed >= self.base.get() / 10 * 9 {
                self.download.filled(self.queues(elapsed));
            }
        }
    }

    /// The window to state in an acknowledgement.
    fn acknowledgement(
        &mut self,
        cumulative: u32,
        highest: u32,
        outgoing: bool,
        now: Instant,
    ) -> u32 {
        if outgoing {
            self.download.acknowledged(cumulative, highest);
            if self.download.missing_any() {
                self.awaited = None;
            } else if self.awaited.is_none() {
                let window = self.download.limit - 2 * PACKET;
                self.awaited = Some((self.received + u64::from(window), now));
            }
            return self.download.limit;
        }
        self.upload.acknowledged(cumulative, highest);
        self.sample_upload(cumulative, now);
        if self.upload.missing_any() {
            // The answer to a repaired packet says nothing about the path.
            self.sent = None;
        } else if let Some((number, since, full)) = self.sent
            && !after(number, cumulative)
        {
            self.sent = None;
            let elapsed = now - since;
            self.base.add(elapsed, now);
            if full {
                self.upload.filled(self.queues(elapsed));
            }
        }
        self.upload.limit
    }
}

fn read<const N: usize>(bytes: &[u8], at: usize) -> Option<[u8; N]> {
    bytes.get(at..at + N)?.try_into().ok()
}

/// Apply both corrections to one packet and keep its checksum valid.
fn tune(packet: &mut [u8], path: &mut Path, outgoing: bool, now: Instant) {
    let mut at = HEADER;
    let mut changed = false;
    while let Some([kind, flags, a, b]) = read(packet, at) {
        let length = usize::from(u16::from_be_bytes([a, b]));
        // The packet number of DATA, or the last one before any gap.
        let number = read(packet, at + 4).map(u32::from_be_bytes);
        if kind == DATA
            && let Some(number) = number
        {
            path.data(number, length.saturating_sub(DATA_HEADER), outgoing, now);
            changed |= flags & IMMEDIATE == 0;
            packet[at + 1] |= IMMEDIATE;
        }
        if kind == SACK
            && let Some(cumulative) = number
            && let Some(stated) = read(packet, at + 8).map(u32::from_be_bytes)
            && let Some(gaps) = read(packet, at + 12).map(u16::from_be_bytes)
        {
            // The last gap block ends with the highest packet that arrived.
            let end = at + 14 + 4 * usize::from(gaps);
            let beyond = match gaps {
                0 => 0,
                _ => read(packet, end).map_or(0, u16::from_be_bytes),
            };
            let highest = cumulative.wrapping_add(beyond.into());
            let limit = path.acknowledgement(cumulative, highest, outgoing, now);
            if limit < stated {
                packet[at + 8..at + 12].copy_from_slice(&limit.to_be_bytes());
                changed = true;
            }
        }
        at += length.max(4).next_multiple_of(4);
    }
    if changed {
        packet[8..HEADER].fill(0);
        let sum = CHECKSUM.checksum(packet);
        packet[8..HEADER].copy_from_slice(&sum.to_le_bytes());
    }
}

pub(crate) struct Tuned {
    transport: Transport,
    path: Mutex<Path>,
}

impl Tuned {
    pub fn with_upload_queue(transport: Transport) -> (Self, LegacyUpload) {
        let path = Path::new(Instant::now());
        let legacy = path.legacy.clone();
        let tuned = Self {
            transport,
            path: Mutex::new(path),
        };
        (tuned, legacy)
    }
}

#[async_trait]
impl Conn for Tuned {
    async fn connect(&self, addr: SocketAddr) -> Result<()> {
        self.transport.connect(addr).await
    }
    async fn recv(&self, buf: &mut [u8]) -> Result<usize> {
        let n = self.transport.recv(buf).await?;
        tune(
            &mut buf[..n],
            &mut self.path.lock().unwrap(),
            false,
            Instant::now(),
        );
        Ok(n)
    }
    async fn recv_from(&self, buf: &mut [u8]) -> Result<(usize, SocketAddr)> {
        self.transport.recv_from(buf).await
    }
    async fn send(&self, buf: &[u8]) -> Result<usize> {
        let mut packet = buf.to_vec();
        tune(
            &mut packet,
            &mut self.path.lock().unwrap(),
            true,
            Instant::now(),
        );
        self.transport.send(&packet).await
    }
    async fn send_to(&self, buf: &[u8], target: SocketAddr) -> Result<usize> {
        self.transport.send_to(buf, target).await
    }
    fn local_addr(&self) -> Result<SocketAddr> {
        self.transport.local_addr()
    }
    fn remote_addr(&self) -> Option<SocketAddr> {
        self.transport.remote_addr()
    }
    async fn close(&self) -> Result<()> {
        self.transport.close().await
    }
    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRIP: Duration = Duration::from_millis(40);

    fn packet(chunks: &[u8]) -> Vec<u8> {
        [&b"\x13\x88\x13\x88vtagSUM!"[..], chunks].concat()
    }

    #[test]
    fn data_asks_for_an_immediate_answer_and_acknowledgements_state_the_limit() {
        // The bytes follow RFC 4960 and RFC 7053: a SACK with one gap block
        // and a window of 4 MiB, a padded DATA chunk, and one already marked.
        let chunks =
            b"\x03\x00\x00\x14\x00\x00\x00\x09\x00\x40\x00\x00\x00\x01\x00\x00\x00\x02\x00\x05\
            \x00\x03\x00\x12TTTTSSSSPPPPxy\x00\x00\x00\x0b\x00\x10TTTTSSSSPPPP";
        let mut sent = packet(chunks);
        let mut path = Path::new(Instant::now());
        tune(&mut sent, &mut path, true, Instant::now());
        let mut expected = chunks.to_vec();
        expected[8..12].copy_from_slice(&Window::START.to_be_bytes());
        expected[21] |= IMMEDIATE;
        assert_eq!(sent[12..], expected);
        let stated = u32::from_le_bytes(sent[8..12].try_into().unwrap());
        sent[8..12].fill(0);
        assert_eq!(stated, CHECKSUM.checksum(&sent));
        assert_eq!(path.download.missing, 1);
        // Nothing to correct: a smaller window, other chunks, truncated input.
        for other in [
            &b"\x03\x00\x00\x10\x00\x00\x00\x09\x00\x00\x01\x00\x00\x00\x00\x00"[..],
            b"\x0b\x00\x00\x04",
            b"\x03\x00\x00\x10\x00",
            b"\x00\x00\x00\x10\x00",
            b"\x0a\x00\x00\x00",
            b"",
        ] {
            let mut same = packet(other);
            tune(&mut same, &mut path, true, Instant::now());
            assert_eq!(same, packet(other));
        }
    }

    /// One window each way over a path that takes `trip`.
    fn exchange(path: &mut Path, number: &mut u32, now: &mut Instant, trip: Duration) {
        // Sequence numbers wrap around during a long session.
        let packets = path.download.limit.max(path.upload.limit) / PACKET + 1;
        path.acknowledgement(*number, *number, true, *now);
        path.acknowledgement(*number, *number, false, *now);
        for n in 1..=packets {
            path.data(number.wrapping_add(n), PACKET as usize, true, *now);
        }
        // Only a packet that leaves with the window already full counts.
        path.sent = Some((number.wrapping_add(packets), *now, true));
        *now += trip;
        for n in 1..=packets {
            path.data(number.wrapping_add(n), PACKET as usize, false, *now);
        }
        *number = number.wrapping_add(packets);
        path.acknowledgement(*number, *number, false, *now);
    }

    #[test]
    fn the_window_opens_fast_on_an_idle_path_and_carefully_on_a_queueing_one() {
        let (mut number, mut now) = (u32::MAX - 100, Instant::now());
        let mut path = Path::new(now);
        exchange(&mut path, &mut number, &mut now, TRIP);
        assert_eq!(path.base.get(), TRIP);
        assert_eq!(path.upload.limit, Window::START / 4 * 5);
        for _ in 0..5 {
            exchange(&mut path, &mut number, &mut now, TRIP);
        }
        assert!(
            path.download.limit > 3 * Window::START,
            "{}",
            path.download.limit
        );
        let (up, down) = (path.upload.limit, path.download.limit);
        exchange(&mut path, &mut number, &mut now, TRIP * 2);
        assert_eq!(path.upload.limit, up + 2 * PACKET);
        assert_eq!(path.download.limit, down + 2 * PACKET);
        for _ in 0..20 {
            exchange(&mut path, &mut number, &mut now, TRIP);
        }
        assert_eq!(
            (path.upload.limit, path.download.limit),
            (Window::MAX, Window::MAX)
        );
        // Data the application sends slowly says nothing about the path.
        let mut quiet = Path::new(now);
        quiet.data(1, 100, true, now);
        quiet.acknowledgement(1, 1, false, now + TRIP);
        quiet.acknowledgement(1, 1, true, now);
        quiet.data(1, 100, false, now + TRIP);
        assert_eq!(
            (quiet.upload.limit, quiet.download.limit),
            (Window::START, Window::START)
        );
    }

    #[test]
    fn only_a_plain_ack_enables_burst_control_for_this_association() {
        let now = Instant::now();
        let mut path = Path::new(now);
        let queue = path.legacy.clone();
        let start = u32::MAX - 10;
        let ack = |path: &mut Path, count: u32, at| {
            let n = start.wrapping_add(count);
            path.acknowledgement(n, n, false, at);
        };
        assert_eq!(queue.high(), MAX_QUEUED);
        queue.negotiated(false);
        path.base.add(Duration::from_micros(20), now);
        ack(&mut path, 0, now);
        // A compressed batch of SACKs spans only a few microseconds and
        // must not be extrapolated to a sustained delivery rate.
        ack(&mut path, 90, now + Duration::from_micros(20));
        ack(&mut path, 100, now + QUEUE_GRANULARITY);
        assert_eq!(queue.high(), uu_wire::CHUNK);

        let mut long = Path::new(now);
        let distant = long.legacy.clone();
        distant.negotiated(false);
        long.base.add(TRIP, now);
        ack(&mut long, 0, now);
        ack(&mut long, 64, now + TRIP);
        assert!(distant.high() >= Window::START as usize);
        let estimate = distant.high();
        distant.negotiated(false);
        ack(&mut long, 63, now + 2 * TRIP);
        ack(&mut long, 64, now + 2 * TRIP);
        assert_eq!(distant.high(), estimate);
        ack(&mut long, 4096, now + 3 * TRIP);
        assert_eq!(distant.high(), MAX_QUEUED);
        assert_eq!(queue.high(), uu_wire::CHUNK);

        let credited = LegacyUpload::default();
        credited.negotiated(true);
        assert_eq!(credited.high(), MAX_QUEUED);
    }

    #[test]
    fn a_new_network_replaces_the_shortest_round_trip() {
        let now = Instant::now();
        let mut path = Path::new(now);
        path.base.add(TRIP, now);
        let mut later = now;
        while path.base.get() == TRIP {
            later += Duration::from_secs(1);
            path.base.add(TRIP * 5, later);
        }
        assert_eq!(path.base.get(), TRIP * 5);
        assert!(later - now <= 3 * Shortest::PERIOD);
        assert!(!path.queues(TRIP * 5 + TRIP / 2));
    }

    #[test]
    fn a_loss_shrinks_the_window_once_and_reordering_does_not() {
        let mut window = Window::new();
        window.limit = Window::MAX;
        let at = u32::MAX - 2;
        for beyond in 2..5 {
            window.acknowledged(at, at.wrapping_add(beyond));
        }
        window.acknowledged(at.wrapping_add(4), at.wrapping_add(4));
        assert_eq!(window.limit, Window::MAX);
        // The same gap keeps being reported: two packets of forty are gone.
        let at = at.wrapping_add(4);
        for beyond in 2..=40 {
            window.acknowledged(at, at.wrapping_add(beyond));
        }
        let shrunk = Window::MAX / 10 * 7;
        assert_eq!(window.limit, shrunk);
        // The second belongs to the same loss, whatever is sent meanwhile.
        for beyond in 41..50 {
            window.acknowledged(at.wrapping_add(2), at.wrapping_add(beyond));
            window.filled(false);
        }
        assert_eq!(window.limit, shrunk);
        window.acknowledged(at.wrapping_add(50), at.wrapping_add(50));
        window.filled(false);
        assert_eq!(window.limit, shrunk + 2 * PACKET);
        for _ in 0..40 {
            let at = window.cumulative.unwrap();
            for beyond in 2..10 {
                window.acknowledged(at, at.wrapping_add(beyond));
            }
            window.acknowledged(at.wrapping_add(9), at.wrapping_add(9));
        }
        assert_eq!(window.limit, Window::MIN);
    }
}
