// SPDX-License-Identifier: GPL-3.0-or-later

//! The viewer opens channels via DCEP. Dispatch by label, never by stream ID.
use crate::{
    Error, Progress,
    sctp::{LegacyUpload, MAX_QUEUED},
    session::DtlsRole,
};
use bytes::Bytes;
use std::{
    future::pending,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Notify, mpsc, oneshot, watch},
    task::JoinSet,
    time::{Instant, timeout, timeout_at},
};
use uu_wire::{
    ControlKind, Frame, Incoming, MAX_MESSAGE, Outgoing, control_kind, echo_reply, echo_request,
    initialization, metrics,
};
use webrtc_data::{
    data_channel::{Config, DataChannel},
    message::{Message, message_channel_open::ChannelType},
};
use webrtc_sctp::{
    association::Association, chunk::chunk_payload_data::PayloadProtocolIdentifier,
    stream::ReliabilityType,
};
use webrtc_util::marshal::Unmarshal;

const CONTROL: &str = "CONTROL_DATA_CHANNEL";
const TEXT: &str = "TEXT_DATA_CHANNEL";
const FILE: &str = "FILE_DATA_CHANNEL";
const STALL: Duration = Duration::from_secs(30);
/// How long a viewer hears nothing before it asks for a sign of life.
const QUIET: Duration = Duration::from_secs(10);

type Sequence = Arc<AtomicU64>;
fn next(seq: &Sequence) -> u64 {
    seq.fetch_add(1, Ordering::Relaxed)
}

async fn send(dc: &DataChannel, message: Bytes) -> Result<(), Error> {
    let n = dc.write(&message).await.map_err(|_| Error::Channel)?;
    if n != message.len() {
        return Err(Error::Channel);
    }
    Ok(())
}

async fn auxiliary(dc: DataChannel, seq: Sequence) -> Result<(), Error> {
    let label = dc.config.label.as_str();
    if label == TEXT {
        send(&dc, metrics(next(&seq))).await?;
    }
    // All channels share SCTP's receive window. Drain unused channels, but
    // never dispatch file, desktop, clipboard, input or terminal operations.
    let mut buffer = vec![0; MAX_MESSAGE];
    while let Some((n, text)) = dc
        .read_message(&mut buffer)
        .await
        .map_err(|_| Error::Channel)?
    {
        if !text
            && matches!(label, CONTROL | TEXT)
            && let Some(reply) = echo_reply(&buffer[..n], next(&seq))
        {
            send(&dc, reply).await?;
        }
    }
    if label == CONTROL {
        Err(Error::Channel)
    } else {
        Ok(())
    }
}

async fn supervise(
    assoc: Arc<Association>,
    seq: Sequence,
    ready: oneshot::Sender<DataChannel>,
) -> Result<(), Error> {
    let mut handlers = JoinSet::new();
    let mut ready = Some(ready);
    let mut control = false;
    let mut file = None;
    loop {
        // accept consumes the stream before awaiting DCEP OPEN. Keep the
        // future alive if another channel closes midway through that read.
        let accept = DataChannel::accept::<DataChannel>(
            &assoc,
            Config {
                max_message_size: MAX_MESSAGE as u32,
                ..Default::default()
            },
            &[],
        );
        tokio::pin!(accept);
        let dc = loop {
            tokio::select! {
                incoming=&mut accept=>break incoming.map_err(|_|Error::Channel)?,
                result=handlers.join_next(),if !handlers.is_empty()=>{
                    result.unwrap().map_err(|_|Error::Channel)??;
                }
            }
        };
        match dc.config.label.as_str() {
            FILE => {
                if ready.is_none()
                    || file.is_some()
                    || dc.config.channel_type != ChannelType::Reliable
                {
                    return Err(Error::Channel);
                }
                file = Some(dc);
            }
            CONTROL => {
                if control {
                    return Err(Error::Channel);
                }
                control = true;
                for message in initialization(|| next(&seq)) {
                    send(&dc, message).await?;
                }
                handlers.spawn(auxiliary(dc, seq.clone()));
            }
            _ => {
                handlers.spawn(auxiliary(dc, seq.clone()));
            }
        }
        if control && let Some(data) = file.take() {
            ready
                .take()
                .ok_or(Error::Channel)?
                .send(data)
                .map_err(|_| Error::Closed)?;
        }
    }
}

/// DataChannel::dial only writes OPEN; read_message consumes ACK internally.
/// Both channels are reliable and ordered. Confirm the peer's ACK on each
/// stream before exposing the session to the TCP listener.
async fn open_channel(
    assoc: &Arc<Association>,
    id: u16,
    label: &str,
    progress: &Progress,
) -> Result<DataChannel, Error> {
    let stream = assoc
        .open_stream(id, PayloadProtocolIdentifier::Binary)
        .await
        .map_err(|_| Error::Channel)?;
    let config = Config {
        label: label.into(),
        channel_type: ChannelType::Reliable,
        max_message_size: MAX_MESSAGE as u32,
        ..Default::default()
    };
    let channel = DataChannel::client(stream.clone(), config)
        .await
        .map_err(|_| Error::Channel)?;
    let mut buf = [0; 1];
    let (n, ppi) = stream
        .read_sctp(&mut buf)
        .await
        .map_err(|_| Error::Channel)?;
    if ppi != PayloadProtocolIdentifier::Dcep
        || n != 1
        || !matches!(
            Message::unmarshal(&mut &buf[..]),
            Ok(Message::DataChannelAck(_))
        )
    {
        return Err(Error::Channel);
    }
    stream.set_reliability_params(false, ReliabilityType::Reliable, 0);
    progress.update(|s| match label {
        CONTROL => s.control_ack = true,
        FILE => s.file_ack = true,
        _ => {}
    });
    Ok(channel)
}

/// Ignore unrelated traffic for readiness. An echo reply or initialization
/// message confirms CONTROL traffic, not permission or a target connection.
async fn greeted(
    dc: Arc<DataChannel>,
    ready: oneshot::Sender<()>,
    heard: Arc<watch::Sender<Instant>>,
    seq: Sequence,
    progress: Progress,
) -> Result<(), Error> {
    let mut ready = Some(ready);
    let mut buffer = vec![0; MAX_MESSAGE];
    while let Ok(Some((n, text))) = dc.read_message(&mut buffer).await {
        heard.send_replace(Instant::now());
        let kind = if text {
            ControlKind::Other
        } else {
            control_kind(&buffer[..n])
        };
        progress.control(&kind);
        if kind == ControlKind::Other {
            continue;
        }
        if kind == ControlKind::EchoRequest {
            if let Some(reply) = echo_reply(&buffer[..n], next(&seq)) {
                send(&dc, reply).await?;
            }
            continue;
        }
        if let Some(ready) = ready.take() {
            let _ = ready.send(());
        }
    }
    Err(Error::Channel)
}

/// Returns when the host stays silent although it was asked. The pinned SCTP
/// implementation, which runs on both ends, stops sending for good if the
/// system clock is set back while a packet is under way. Neither ICE nor the
/// host notices, unless much data is waiting.
async fn silence(mut heard: watch::Receiver<Instant>, ask: &Notify) {
    loop {
        let last = *heard.borrow_and_update();
        if timeout_at(last + QUIET, heard.changed()).await.is_ok() {
            continue;
        }
        ask.notify_one();
        if timeout_at(last + STALL, heard.changed()).await.is_err() {
            return;
        }
    }
}

pub struct Channels {
    data: DataChannel,
    progress: Option<Progress>,
    seq: Sequence,
    drain: Arc<Notify>,
    send_limit: usize,
    legacy: Option<LegacyUpload>,
    /// When the last message arrived.
    heard: Arc<watch::Sender<Instant>>,
    /// Only a viewer asks its host for an echo.
    ask: Option<Arc<Notify>>,
    // The JoinSet cancels DCEP and all its readers on teardown, including
    // when the outer setup deadline interrupts accept() or dial().
    background: JoinSet<Result<(), Error>>,
}

impl Channels {
    /// Wait for the viewer's CONTROL and FILE channels.
    pub async fn accept(assoc: Arc<Association>, send_limit: usize) -> Result<Self, Error> {
        let seq = Arc::new(AtomicU64::new(1));
        let (ready, rx) = oneshot::channel();
        let mut background = JoinSet::new();
        background.spawn(supervise(assoc, seq.clone(), ready));
        let data = rx.await.map_err(|_| Error::Channel)?;
        Ok(Self::new(data, seq, send_limit, background))
    }

    /// Start both DCEP exchanges before waiting for the host's greeting.
    pub async fn dial(
        assoc: Arc<Association>,
        send_limit: usize,
        legacy: Option<LegacyUpload>,
        role: DtlsRole,
        progress: Progress,
    ) -> Result<Self, Error> {
        // RFC 8832 §4 assigns outgoing stream IDs by DTLS role, not ICE role.
        let first = match role {
            DtlsRole::Client => 0,
            DtlsRole::Server => 1,
        };
        let (control, data) = tokio::try_join!(
            biased;
            open_channel(&assoc, first, CONTROL, &progress),
            open_channel(&assoc, first + 2, FILE, &progress),
        )?;
        let seq = Arc::new(AtomicU64::new(1));
        let mut channels = Self::new(data, seq.clone(), send_limit, JoinSet::new());
        channels.legacy = legacy;
        channels.progress = Some(progress.clone());
        let (ready, greeting) = oneshot::channel();
        let control = Arc::new(control);
        send(&control, echo_request(next(&seq))).await?;
        let greeted = greeted(
            control.clone(),
            ready,
            channels.heard.clone(),
            seq.clone(),
            progress,
        );
        channels.background.spawn(greeted);
        let ask = Arc::new(Notify::new());
        channels.ask = Some(ask.clone());
        // A task of its own, because a message must not be given up halfway.
        channels.background.spawn(async move {
            loop {
                ask.notified().await;
                send(&control, echo_request(next(&seq))).await?;
            }
        });
        greeting.await.map_err(|_| Error::Channel)?;
        Ok(channels)
    }

    fn new(
        data: DataChannel,
        seq: Sequence,
        send_limit: usize,
        background: JoinSet<Result<(), Error>>,
    ) -> Self {
        let drain = Arc::new(Notify::new());
        let notify = drain.clone();
        data.set_buffered_amount_low_threshold(MAX_QUEUED / 2);
        data.on_buffered_amount_low(Box::new(move || {
            notify.notify_one();
            Box::pin(async {})
        }));
        Self {
            data,
            progress: None,
            seq,
            drain,
            send_limit,
            legacy: None,
            heard: Arc::new(watch::Sender::new(Instant::now())),
            ask: None,
            background,
        }
    }

    async fn read<T: Incoming>(&self, tx: mpsc::Sender<Frame<T>>) -> Result<(), Error> {
        let mut buf = vec![0; MAX_MESSAGE];
        while let Some((n, text)) = self
            .data
            .read_message(&mut buf)
            .await
            .map_err(|_| Error::Channel)?
        {
            self.heard.send_replace(Instant::now());
            if text {
                if let Some(progress) = &self.progress {
                    progress.update(|s| {
                        s.file_text += 1;
                        s.ignored += 1;
                    });
                }
                continue;
            }
            let (kind, frame) = Frame::<T>::classify(&buf[..n]).inspect_err(|_| {
                if let Some(progress) = &self.progress {
                    progress.update(|s| s.invalid += 1);
                }
            })?;
            if let Some(progress) = &self.progress {
                progress.received(kind);
            }
            if let Some(frame) = frame {
                if let Some(legacy) = &self.legacy
                    && let Some(credit) = frame.kind.upload_credit()
                {
                    legacy.negotiated(credit);
                }
                tx.send(frame).await.map_err(|_| Error::Closed)?;
            }
        }
        Err(Error::Channel)
    }

    pub async fn ended(&self) {
        let mut buffer = vec![0; MAX_MESSAGE];
        while let Ok(Some(_)) = self.data.read_message(&mut buffer).await {}
    }

    async fn transmit<T: Outgoing>(&self, frame: &Frame<T>) -> Result<(), Error> {
        let data = frame.encode(next(&self.seq));
        if data.len() > self.send_limit {
            return Err(Error::Channel);
        }
        timeout(STALL, async {
            // Install the matching wakeup threshold before checking the
            // queue. The same bound applies to each fragment of a split DATA.
            let high = self.legacy.as_ref().map_or(MAX_QUEUED, LegacyUpload::high);
            if self.data.buffered_amount_low_threshold() != high / 2 {
                self.data.set_buffered_amount_low_threshold(high / 2);
            }
            while self.data.buffered_amount() >= high {
                self.drain.notified().await;
            }
            send(&self.data, data).await?;
            if frame.kind.is_syn()
                && let Some(progress) = &self.progress
            {
                progress.update(|s| s.syn_written += 1);
            }
            Ok(())
        })
        .await
        .map_err(|_| Error::Stall)?
    }

    async fn write<T: Outgoing>(&self, mut rx: mpsc::Receiver<Frame<T>>) -> Result<(), Error> {
        while let Some(frame) = rx.recv().await {
            if let Some(data) = frame.kind.data()
                && self.send_limit < uu_wire::CHUNK + 256
            {
                // A smaller peer receive limit applies to the whole message,
                // including the viewer's opaque IDs and varint lengths.
                let mut part = Frame {
                    key: frame.key.clone(),
                    kind: T::from(Bytes::new()),
                };
                let overhead = part.encode(u64::MAX).len() + 8;
                let chunk = self.send_limit.saturating_sub(overhead);
                if chunk == 0 {
                    return Err(Error::Channel);
                }
                for bytes in data.chunks(chunk) {
                    part.kind = Bytes::copy_from_slice(bytes).into();
                    self.transmit(&part).await?;
                }
            } else {
                self.transmit(&frame).await?;
            }
        }
        self.data.set_buffered_amount_low_threshold(0);
        timeout(STALL, async {
            while self.data.buffered_amount() != 0 {
                self.drain.notified().await;
            }
        })
        .await
        .map_err(|_| Error::Stall)
    }

    pub async fn drive<I: Incoming, O: Outgoing>(
        &mut self,
        tx: mpsc::Sender<Frame<I>>,
        rx: mpsc::Receiver<Frame<O>>,
    ) -> Result<(), Error> {
        let mut background = std::mem::take(&mut self.background);
        let writer = self.write(rx);
        tokio::pin!(writer);
        let silent = async {
            match &self.ask {
                Some(ask) => silence(self.heard.subscribe(), ask).await,
                None => pending().await,
            }
        };
        tokio::select! {
            _=background.join_next()=>Err(Error::Channel),
            _=silent=>Err(Error::Stall),
            result=self.read(tx)=>match result {
                Err(Error::Closed)=>writer.await,
                other=>other,
            },
            result=&mut writer=>result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::{advance, pause};

    #[tokio::test]
    async fn a_silent_host_is_asked_before_its_session_is_given_up() {
        pause();
        let heard = watch::Sender::new(Instant::now());
        let ask = Notify::new();
        let silence = silence(heard.subscribe(), &ask);
        tokio::pin!(silence);
        let mut waits = async |seconds| {
            let elapsed = timeout(Duration::from_secs(seconds), &mut silence).await;
            assert!(elapsed.is_err(), "gave up a host that answers");
        };
        let asked = async || timeout(Duration::ZERO, ask.notified()).await.is_ok();
        // Any message will do while there is traffic.
        for _ in 0..5 {
            waits(9).await;
            heard.send_replace(Instant::now());
        }
        assert!(!asked().await);
        waits(11).await;
        assert!(asked().await);
        waits(18).await;
        heard.send_replace(Instant::now());
        waits(29).await;
        assert!(asked().await);
        advance(Duration::from_secs(1)).await;
        timeout(Duration::from_millis(1), silence).await.unwrap();
    }
}
