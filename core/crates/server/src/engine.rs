//! 可以反复启动和停止的出口。

use crate::{
    Config, Server,
    connections::{Connection, Totals},
};
use serde::Serialize;
use serde_json::json;
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
};
use wataru_base::{
    Abort, Fault, Result,
    clock::{iso_now, within},
    events::{Subscription, event},
    listener::address_text,
    service::{Slots, listen, serve},
    sock::LINGER,
    tasks::Tasks,
};
use wataru_tunnel::packet::Capabilities;

/// 出口引擎。不改变宿主进程的状态，也不结束它；丢弃时停止监听并断开全部会话。
///
/// 所有方法都须在 tokio 运行时内调用。
pub struct Engine {
    server: Arc<Server>,
    /// 启动和停止依次进行。
    turn: tokio::sync::Mutex<()>,
    running: Mutex<Option<Running>>,
}

struct Running {
    tasks: Tasks,
    /// 停止时触发：不再接入，已接通的业务按中断关闭。
    stopping: Abort,
    address: SocketAddr,
    since: String,
}

/// 出口此刻的状态。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    /// 没有监听时为空。
    pub listening: Option<Listening>,
    #[serde(flatten)]
    pub capabilities: Capabilities,
    pub totals: Totals,
    pub active: Vec<Connection>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Listening {
    pub address: String,
    pub port: u16,
    pub since: String,
}

impl Engine {
    pub fn new(config: Config) -> Result<Self> {
        config.check()?;
        Ok(Self::with_server(Server::new(config)))
    }

    /// 使用已经组装好的出口，供测试替换名称解析。
    pub fn with_server(server: Server) -> Self {
        Self { server: Arc::new(server), turn: tokio::sync::Mutex::default(), running: Mutex::default() }
    }

    pub fn config(&self) -> &Config {
        &self.server.config
    }

    /// 开始监听，返回实际绑定的地址。已经在监听时返回 `ERR_STATE`。
    pub async fn start(&self) -> Result<SocketAddr> {
        let _turn = self.turn.lock().await;
        if self.running.lock().expect("出口状态锁").is_some() {
            return Err(Fault::new("ERR_STATE", "出口已在运行"));
        }
        let common = &self.config().common;
        let listening = listen(&common.host, common.port).await?;
        let address = listening.address;
        let (tasks, slots) = (Tasks::new(), Slots::new(common.max_connections));
        let stopping = Abort::new();
        let (server, sessions, closing) = (self.server.clone(), tasks.clone(), stopping.clone());
        tasks.spawn(async move {
            let publisher = server.connections.publisher.clone();
            let dropped = move |count| {
                publisher.publish(event(json!({
                    "source": "server", "kind": "exit.dropped", "level": "WARN", "message": "连接数已达上限",
                    "count": count,
                })));
            };
            let accept = |stream, peer: SocketAddr, slot| {
                let (server, closing) = (server.clone(), closing.clone());
                sessions.spawn(async move {
                    server.serve(stream, &format!("{}:{}", address_text(&peer), peer.port()), &closing).await;
                    drop(slot);
                });
            };
            tokio::select! {
                never = serve(&listening, &slots, dropped, accept) => match never {},
                _ = closing.aborted() => {}
            }
        });
        *self.running.lock().expect("出口状态锁") = Some(Running { tasks, stopping, address, since: iso_now() });
        Ok(address)
    }

    /// 停止监听并断开全部会话，返回时端口和连接都已释放。没有运行时直接返回。中途放弃等待时，剩下的会话
    /// 立即断开。
    pub async fn stop(&self) {
        let _turn = self.turn.lock().await;
        let running = self.running.lock().expect("出口状态锁").take();
        if let Some(Running { tasks, stopping, .. }) = running {
            let _abandoned = tasks.cancel_on_drop(Fault::aborted("出口已停止"));
            stopping.abort(Fault::aborted("出口已停止"));
            // 对端可能停止读取，中断和礼貌关闭都有期限，不能因此停不下来。
            within(LINGER, self.server.connections.idle()).await;
            tasks.finish(Fault::aborted("出口已停止"), LINGER * 2).await;
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        let listening = self.running.lock().expect("出口状态锁").as_ref().map(|running| Listening {
            address: address_text(&running.address),
            port: running.address.port(),
            since: running.since.clone(),
        });
        let (totals, active) = (self.server.connections.totals(), self.server.connections.list());
        Snapshot { listening, capabilities: self.config().grant().capabilities, totals, active }
    }

    /// 从此刻起的会话记录。
    pub fn subscribe(&self) -> Subscription {
        self.server.connections.publisher.subscribe()
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if let Some(Running { tasks, stopping, .. }) = self.running.get_mut().expect("出口状态锁").take() {
            stopping.abort(Fault::aborted("出口已释放"));
            tasks.cancel(Fault::aborted("出口已释放"));
        }
    }
}
