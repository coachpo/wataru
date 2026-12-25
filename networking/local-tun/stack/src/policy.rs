//! Transport for the single, unprivileged policy engine. Decisions may finish
//! out of order (e.g. while the OS resolves process ownership).
use crate::events::Events;
use crate::invalid;
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Duration, Instant, timeout};
use tokio_util::codec::{FramedRead, FramedWrite, LinesCodec};

#[derive(Deserialize, PartialEq)]
struct Entry {
    id: String,
    port: u16,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Interfaces {
    #[serde(default)]
    pub activity: bool,
    pub physical4: Option<NonZeroU32>,
    pub physical6: Option<NonZeroU32>,
    pub lease_path: Option<PathBuf>,
    #[serde(default)]
    protect_forwarders: bool,
    worker_proof: Option<Vec<serde::de::IgnoredAny>>,
    entries: Vec<Entry>,
    active_path: Option<PathBuf>,
}

impl Interfaces {
    // A listener can disappear between policy evaluation and dialing a
    // fallback. The runtime list can only narrow the original selection.
    pub fn allows(&self, port: u16) -> bool {
        let Some(expected) = self.entries.iter().find(|e| e.port == port) else {
            return false;
        };
        let Some(path) = self.active_path.as_ref() else {
            return true;
        };
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Vec<Entry>>(&bytes).ok())
            .is_some_and(|active| active.contains(expected))
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum Action {
    Proxy {
        port: u16,
        target: String,
        #[serde(default)]
        alternatives: Vec<u16>,
    },
    Direct {
        target: std::net::IpAddr,
    },
    Dns {
        packet: String,
    },
    Reject,
    Verified,
}

struct Message {
    data: Value,
    answer: Option<oneshot::Sender<Action>>,
}

#[derive(Clone)]
pub struct Policy {
    pub events: Events,
    pub interfaces: Arc<Interfaces>,
    next: Arc<AtomicU64>,
    tx: mpsc::Sender<Message>,
}

impl Policy {
    pub async fn attach(
        input: ChildStdin,
        output: ChildStdout,
        interfaces: Interfaces,
        events: Events,
    ) -> io::Result<(Self, impl Future<Output = io::Result<()>>)> {
        let mut lines = FramedRead::new(output, LinesCodec::new_with_max_length(16384));
        let mut writer = FramedWrite::new(input, LinesCodec::new());
        let hello = lines
            .next()
            .await
            .ok_or_else(invalid)?
            .map_err(|_| invalid())?;
        if serde_json::from_str::<Value>(&hello)? != json!({"ready":true}) {
            return Err(invalid());
        }
        let (tx, mut rx) = mpsc::channel::<Message>(1024);
        let policy = Self {
            events: events.clone(),
            interfaces: Arc::new(interfaces),
            tx,
            next: Arc::new(AtomicU64::new(1)),
        };
        let pump = async move {
            let mut pending = HashMap::<u64, oneshot::Sender<Action>>::new();
            loop {
                tokio::select! {
                    message = rx.recv() => {
                        let message = message.ok_or_else(invalid)?;
                        if let Some(answer) = message.answer {
                            pending.retain(|_, old| !old.is_closed());
                            let id = message.data["id"].as_u64().ok_or_else(invalid)?;
                            pending.insert(id, answer);
                        }
                        timeout(Duration::from_secs(5), writer.send(message.data.to_string()))
                            .await.map_err(|_| invalid())?.map_err(|_| invalid())?;
                    }
                    line = lines.next() => {
                        let line = line.ok_or_else(invalid)?.map_err(|_| invalid())?;
                        let data: Value = serde_json::from_str(&line)?;
                        let id = data["id"].as_u64().ok_or_else(invalid)?;
                        if data.get("event").is_some() {
                            events.report(&data, id);
                        } else if let Some(reply) = pending.remove(&id) {
                            let _ = reply.send(serde_json::from_value(data)?);
                        }
                    }
                }
            }
        };
        Ok((policy, pump))
    }

    async fn request(&self, mut data: Value) -> io::Result<(u64, Action)> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        data["id"] = id.into();
        let (tx, rx) = oneshot::channel();
        self.tx
            .try_send(Message {
                data,
                answer: Some(tx),
            })
            .map_err(|_| invalid())?;
        let result = timeout(Duration::from_secs(15), rx)
            .await
            .map_err(|_| invalid())?
            .map_err(|_| invalid())?;
        Ok((id, result))
    }

    pub async fn dns(&self, query: &[u8]) -> io::Result<Vec<u8>> {
        if !(12..=4096).contains(&query.len()) {
            return Err(invalid());
        }
        let (_, Action::Dns { packet }) = self
            .request(json!({"type":"dns","packet":hex::encode(query)}))
            .await?
        else {
            return Err(invalid());
        };
        let reply = hex::decode(packet).map_err(|_| invalid())?;
        if !(12..=4096).contains(&reply.len()) || reply[..2] != query[..2] {
            return Err(invalid());
        }
        Ok(reply)
    }

    pub async fn decide(&self, src: SocketAddr, dst: SocketAddr) -> io::Result<(u64, Action)> {
        self.request(json!({
            "type":"tcp", "srcIP":src.ip(), "srcPort":src.port(), "ip":dst.ip(), "port":dst.port()
        }))
        .await
    }

    pub async fn verify(&self, port: u16, peer_port: u16) -> io::Result<()> {
        if self.interfaces.protect_forwarders || self.interfaces.worker_proof.is_some() {
            let (_, answer) = self
                .request(json!({
                    "type":"verify", "port":port, "peerPort":peer_port
                }))
                .await?;
            if !matches!(answer, Action::Verified) || !self.interfaces.allows(port) {
                return Err(invalid());
            }
        }
        Ok(())
    }

    pub fn result(&self, id: u64, port: u16, start: Instant, success: bool, unavailable: bool) {
        let _ = self.tx.try_send(Message {
            data: json!({"type":"result","id":id,"port":port,"success":success,
                "latencyMs":start.elapsed().as_millis(),"unavailable":unavailable}),
            answer: None,
        });
    }
}
