//! 协议栈一侧的选路：向引擎提问，并核对答复能否采用。

use super::events::Events;
use super::invalid;
use crate::engine::{Action, Config, Engine, Listeners, Report};
use std::io;
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::sync::Arc;
use tokio::time::Instant;

/// 一次接管使用的物理接口和本机入口。
pub struct Interfaces {
    pub physical4: Option<NonZeroU32>,
    pub physical6: Option<NonZeroU32>,
    /// 交付目标之前，是否核对入口的监听进程。
    guarded: bool,
    listeners: Listeners,
}

impl Interfaces {
    pub fn new(config: &Config) -> Self {
        Self {
            physical4: config.physical4,
            physical6: config.physical6,
            guarded: config.protect_forwarders || config.worker_proof.is_some(),
            listeners: Listeners::new(config),
        }
    }

    // A listener can disappear between policy evaluation and dialing a
    // fallback. The runtime list can only narrow the original selection.
    pub fn allows(&self, port: u16) -> bool {
        self.listeners.allows(port)
    }
}

#[derive(Clone)]
pub struct Policy {
    pub events: Events,
    pub interfaces: Arc<Interfaces>,
    engine: Engine,
}

impl Policy {
    pub fn new(engine: Engine, interfaces: Interfaces, events: Events) -> Self {
        Self { events, interfaces: Arc::new(interfaces), engine }
    }

    pub async fn dns(&self, query: &[u8]) -> io::Result<Vec<u8>> {
        let bounds = 12..=4096;
        if !bounds.contains(&query.len()) {
            return Err(invalid());
        }
        let reply = self.engine.dns(query).await.ok_or_else(invalid)?;
        if !bounds.contains(&reply.len()) || reply[..2] != query[..2] {
            return Err(invalid());
        }
        Ok(reply)
    }

    pub async fn decide(&self, src: SocketAddr, dst: SocketAddr) -> io::Result<(u64, Action)> {
        self.engine.tcp(src, dst).await.ok_or_else(invalid)
    }

    pub async fn verify(&self, port: u16, peer_port: u16) -> io::Result<()> {
        let is_trusted =
            !self.interfaces.guarded || self.engine.verify(port, peer_port).await && self.interfaces.allows(port);
        if is_trusted { Ok(()) } else { Err(invalid()) }
    }

    pub fn result(&self, id: u64, port: u16, start: Instant, success: bool, unavailable: bool) {
        let latency_ms = start.elapsed().as_millis() as u64;
        self.engine.report(Report { id, port, success, latency_ms, unavailable });
    }
}

#[cfg(test)]
mod tests {
    use super::super::activity;
    use super::*;
    use serde_json::json;
    use std::cell::Cell;
    use std::fs;
    use std::sync::mpsc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
    use tokio::sync::mpsc::unbounded_channel;

    /// 引擎线程停在热更新里多久，都不影响已经建立的连接：协议栈的线程从不等待它的计算。
    #[tokio::test]
    async fn established_flows_keep_moving_while_the_engine_recompiles() {
        let profile = std::env::temp_dir().join(format!("tun-reload-{}", std::process::id()));
        fs::write(&profile, r#"{"mode":"proxy","rules":[]}"#).unwrap();
        let config: Config = serde_json::from_value(json!({
            "entries": [{ "id": "a", "port": 12001 }], "defaultEntry": "a", "networks": ["192.0.2.0/24"],
            "profilePath": profile,
        }))
        .unwrap();
        let interfaces = Interfaces::new(&config);
        let (entered, mut busy) = unbounded_channel();
        let (release, gate) = mpsc::channel::<()>();
        // 更新的结果在引擎线程上同步报告，停在这里与编译尚未完成没有区别。
        let (engine, thread) = Engine::start(config, move |event| {
            if event["event"] == "profile" {
                entered.send(()).unwrap();
                let _ = gate.recv();
            }
        })
        .unwrap();
        thread.ready.await.unwrap();
        let (events, _reader) = Events::test_channel();
        let policy = Policy::new(engine, interfaces, events);

        let decided = Cell::new(false);
        let deciding = async {
            let action = policy.decide("192.0.2.1:52000".parse().unwrap(), "192.0.2.2:443".parse().unwrap()).await;
            decided.set(true);
            action.unwrap().1
        };
        let (mut app, mut near) = duplex(16 * 1024);
        let (mut far, mut server) = duplex(16 * 1024);
        let transferring = async {
            busy.recv().await.unwrap();
            let body: Vec<u8> = (0..4 << 20).map(|index: u32| (index / 7) as u8).collect();
            for _ in 0..4 {
                let mut received = vec![0; body.len()];
                let (sent, read) = tokio::join!(app.write_all(&body), server.read_exact(&mut received));
                sent.unwrap();
                read.unwrap();
                assert!(received == body);
            }
            assert!(!decided.get(), "引擎仍停在热更新里");
            drop(release);
            drop(app);
            drop(server);
        };
        let (action, copied, ()) = tokio::join!(deciding, activity::copy(&mut near, &mut far, None), transferring);
        assert_eq!(action, Action::Proxy { port: 12001, target: "192.0.2.2".to_owned(), alternatives: vec![] });
        copied.unwrap();
        fs::remove_file(profile).unwrap();
    }
}
