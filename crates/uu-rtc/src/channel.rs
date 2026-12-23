// SPDX-License-Identifier: GPL-3.0-or-later

//! Reliable, ordered channels for liveness checks and TCP mapping frames.
//! Both peers verify the channel layout and protocol before accepting traffic.
use crate::{Error, Side};
use bytes::Bytes;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Notify, mpsc};
use tokio::time::{MissedTickBehavior, interval, timeout};
use uu_wire::{Frame, MAX_MESSAGE, PROTOCOL};
use webrtc_data::{
    data_channel::{Config, DataChannel},
    message::message_channel_open::ChannelType,
};
use webrtc_sctp::association::Association;

const CONTROL: &str = "CONTROL_DATA_CHANNEL";
const MAPPING: &str = "FILE_DATA_CHANNEL";
const HIGH: usize = 1024 * 1024;
const READY: &[u8] = b"uu-transport/2 ready";
const ALIVE: &[u8] = b"uu-transport/2 alive";
const LIVENESS: Duration = Duration::from_secs(30);

pub struct Channels {
    control: DataChannel,
    data: DataChannel,
    drain: Arc<Notify>,
}

fn config(label: &str) -> Config {
    Config {
        label: label.to_owned(),
        channel_type: ChannelType::Reliable,
        max_message_size: MAX_MESSAGE as u32,
        protocol: PROTOCOL.into(),
        ..Default::default()
    }
}

async fn send(dc: &DataChannel, message: Bytes) -> Result<(), Error> {
    let n = dc.write(&message).await.map_err(|_| Error::Channel)?;
    if n != message.len() {
        return Err(Error::Channel);
    }
    Ok(())
}

async fn expect(dc: &DataChannel, expected: &[u8]) -> Result<(), Error> {
    let mut buffer = [0; 128];
    match dc.read_message(&mut buffer).await {
        Ok(Some((n, false))) if &buffer[..n] == expected => Ok(()),
        _ => Err(Error::Channel),
    }
}

impl Channels {
    pub async fn open(assoc: &Arc<Association>, side: Side) -> Result<Self, Error> {
        let (control, data) = if side == Side::Client {
            let control = DataChannel::dial(assoc, 0, config(CONTROL))
                .await
                .map_err(|_| Error::Channel)?;
            let data = DataChannel::dial(assoc, 2, config(MAPPING))
                .await
                .map_err(|_| Error::Channel)?;
            (control, data)
        } else {
            let mut channels = Vec::new();
            for _ in 0..2 {
                let dc = DataChannel::accept(assoc, config(""), &channels)
                    .await
                    .map_err(|_| Error::Channel)?;
                channels.push(dc);
            }
            channels.sort_by_key(DataChannel::stream_identifier);
            let mut it = channels.into_iter();
            (it.next().unwrap(), it.next().unwrap())
        };
        for (dc, id, label) in [(&control, 0, CONTROL), (&data, 2, MAPPING)] {
            if dc.stream_identifier() != id || dc.config != config(label) {
                return Err(Error::Channel);
            }
            send(dc, Bytes::from_static(READY)).await?;
            expect(dc, READY).await?;
        }
        let drain = Arc::new(Notify::new());
        let notify = drain.clone();
        data.set_buffered_amount_low_threshold(HIGH / 2);
        data.on_buffered_amount_low(Box::new(move || {
            notify.notify_one();
            Box::pin(async {})
        }));
        Ok(Self {
            control,
            data,
            drain,
        })
    }

    async fn read(&self, tx: mpsc::Sender<Frame>) -> Result<(), Error> {
        let mut buf = vec![0; MAX_MESSAGE];
        for sequence in 1..=u64::MAX {
            let Ok(Some((n, false))) = self.data.read_message(&mut buf).await else {
                return Err(Error::Channel);
            };
            let frame = Frame::decode(&buf[..n], sequence)?;
            tx.send(frame).await.map_err(|_| Error::Closed)?;
        }
        Err(Error::Closed)
    }

    async fn write(&self, mut rx: mpsc::Receiver<Frame>) -> Result<(), Error> {
        for sequence in 1..=u64::MAX {
            let Some(frame) = rx.recv().await else {
                // Mapping quiesced after queuing its final FinAck. Wait for SCTP's
                // acknowledgement, not just for the last local write to return.
                self.data.set_buffered_amount_low_threshold(0);
                return timeout(LIVENESS, async {
                    while self.data.buffered_amount() != 0 {
                        self.drain.notified().await;
                    }
                })
                .await
                .map_err(|_| Error::Stall);
            };
            let data = frame.encode(sequence)?;
            timeout(LIVENESS, async {
                while self.data.buffered_amount() >= HIGH {
                    self.drain.notified().await;
                }
                send(&self.data, data).await
            })
            .await
            .map_err(|_| Error::Stall)??;
        }
        Err(Error::Closed)
    }

    async fn heartbeat(&self) -> Result<(), Error> {
        let mut tick = interval(LIVENESS / 3);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            timeout(LIVENESS, send(&self.control, Bytes::from_static(ALIVE)))
                .await
                .map_err(|_| Error::Stall)??;
        }
    }

    async fn watch(&self) -> Result<(), Error> {
        loop {
            timeout(LIVENESS, expect(&self.control, ALIVE))
                .await
                .map_err(|_| Error::Stall)??;
        }
    }

    pub async fn drive(
        &self,
        tx: mpsc::Sender<Frame>,
        rx: mpsc::Receiver<Frame>,
    ) -> Result<(), Error> {
        let writer = self.write(rx);
        tokio::pin!(writer);
        tokio::select! {
            result=self.read(tx)=>match result {
                // Quiescing drops the mapping inbox and the final outbound sender
                // together. A late inbound open must not cancel the last FinAck.
                Err(Error::Closed)=>timeout(LIVENESS, writer).await.map_err(|_|Error::Stall)?,
                other=>other,
            },
            result=&mut writer=>result,
            result=self.heartbeat()=>result,
            result=self.watch()=>result,
        }
    }
}
