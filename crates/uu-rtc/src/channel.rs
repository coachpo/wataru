// SPDX-License-Identifier: GPL-3.0-or-later

//! The viewer opens channels via DCEP. Dispatch by label, never by stream ID.
use crate::Error;
use bytes::Bytes;
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Notify, mpsc, oneshot},
    task::JoinSet,
    time::timeout,
};
use uu_wire::{Frame, MAX_MESSAGE, Reply, Request, echo_reply, initialization, metrics};
use webrtc_data::{
    data_channel::{Config, DataChannel},
    message::message_channel_open::ChannelType,
};
use webrtc_sctp::association::Association;

const CONTROL: &str = "CONTROL_DATA_CHANNEL";
const TEXT: &str = "TEXT_DATA_CHANNEL";
const FILE: &str = "FILE_DATA_CHANNEL";
const HIGH: usize = 1024 * 1024;
const STALL: Duration = Duration::from_secs(30);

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

pub struct Channels {
    data: DataChannel,
    seq: Sequence,
    drain: Arc<Notify>,
    send_limit: usize,
    // The JoinSet cancels DCEP and all its readers on teardown, including
    // when the outer setup deadline interrupts open().
    background: JoinSet<Result<(), Error>>,
}

impl Channels {
    pub async fn open(assoc: Arc<Association>, send_limit: usize) -> Result<Self, Error> {
        let seq = Arc::new(AtomicU64::new(1));
        let (ready, rx) = oneshot::channel();
        let mut background = JoinSet::new();
        background.spawn(supervise(assoc, seq.clone(), ready));
        let data = rx.await.map_err(|_| Error::Channel)?;
        let drain = Arc::new(Notify::new());
        let notify = drain.clone();
        data.set_buffered_amount_low_threshold(HIGH / 2);
        data.on_buffered_amount_low(Box::new(move || {
            notify.notify_one();
            Box::pin(async {})
        }));
        Ok(Self {
            data,
            seq,
            drain,
            send_limit,
            background,
        })
    }

    async fn read(&self, tx: mpsc::Sender<Frame<Request>>) -> Result<(), Error> {
        let mut buf = vec![0; MAX_MESSAGE];
        while let Some((n, text)) = self
            .data
            .read_message(&mut buf)
            .await
            .map_err(|_| Error::Channel)?
        {
            if !text && let Some(frame) = Frame::decode(&buf[..n])? {
                tx.send(frame).await.map_err(|_| Error::Closed)?;
            }
        }
        Err(Error::Channel)
    }

    async fn transmit(&self, frame: &Frame<Reply>) -> Result<(), Error> {
        let data = frame.encode(next(&self.seq));
        if data.len() > self.send_limit {
            return Err(Error::Channel);
        }
        timeout(STALL, async {
            while self.data.buffered_amount() >= HIGH {
                self.drain.notified().await;
            }
            send(&self.data, data).await
        })
        .await
        .map_err(|_| Error::Stall)?
    }

    async fn write(&self, mut rx: mpsc::Receiver<Frame<Reply>>) -> Result<(), Error> {
        while let Some(frame) = rx.recv().await {
            if let Reply::Data(data) = &frame.kind
                && self.send_limit < uu_wire::CHUNK + 256
            {
                // A smaller peer receive limit applies to the whole message,
                // including the viewer's opaque IDs and varint lengths.
                let mut part = Frame {
                    key: frame.key,
                    kind: Reply::Data(Bytes::new()),
                };
                let overhead = part.encode(u64::MAX).len() + 8;
                let chunk = self.send_limit.saturating_sub(overhead);
                if chunk == 0 {
                    return Err(Error::Channel);
                }
                for bytes in data.chunks(chunk) {
                    part.kind = Reply::Data(Bytes::copy_from_slice(bytes));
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

    pub async fn drive(
        &mut self,
        tx: mpsc::Sender<Frame<Request>>,
        rx: mpsc::Receiver<Frame<Reply>>,
    ) -> Result<(), Error> {
        let mut background = std::mem::take(&mut self.background);
        let writer = self.write(rx);
        tokio::pin!(writer);
        tokio::select! {
            _=background.join_next()=>Err(Error::Channel),
            result=self.read(tx)=>match result {
                Err(Error::Closed)=>writer.await,
                other=>other,
            },
            result=&mut writer=>result,
        }
    }
}
