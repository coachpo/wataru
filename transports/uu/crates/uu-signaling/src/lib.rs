//! 已授权设备间的一次性数据会话。心跳、SDP 和撤销事件共用一个 WSS 连接；
//! 房间断开后必须重新申请票据，不能把描述或业务数据重放到下一条连接。

mod engine;
mod packet;
mod room;
mod soac;

use engine::Engine;
use packet::{Kind, Packet};
use room::{Direct, Renewal};
use serde_json::Value;
use soac::Route;
use std::{net::IpAddr, path::Path, time::Duration};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::timeout,
};
use uu_identity::{Controller, Room};

/// Local SDP, then its candidate events for the BUNDLE transport it names.
pub struct Description {
    pub sdp: String,
    pub mid: String,
    pub index: usize,
    pub candidates: mpsc::Receiver<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum Error {
    #[error("invalid WSS signaling endpoint or ticket")]
    InvalidTicket,
    #[error("signaling identity expired")]
    LoginRequired,
    #[error("signaling room ticket expired")]
    RoomExpired,
    #[error("signaling authorization denied")]
    Denied,
    #[error("control request rejected (code {0})")]
    Rejected(i64),
    #[error("signaling TLS verification failed")]
    Tls,
    #[error("signaling protocol error")]
    Protocol,
    #[error("signaling disconnected")]
    Disconnected,
    #[error("signaling timeout")]
    Timeout,
    #[error("session released")]
    Released,
}

impl Error {
    pub fn requires_login(&self) -> bool {
        *self == Self::LoginRequired
    }

    /// 仅表示控制面暂时不可达。撤销、身份失效和协议错误均不能继续使用该会话。
    pub fn disconnected(&self) -> bool {
        matches!(self, Self::Disconnected | Self::Timeout)
    }
}

type SendRequest = (Description, oneshot::Sender<()>);

enum Event {
    Description(String),
    Candidate(String),
}

/// A single authorized room connection. ICE credentials and SDP are ephemeral.
pub struct Signal {
    ice: Value,
    peer_ip: Option<IpAddr>,
    candidates: Option<mpsc::Receiver<String>>,
    send: Option<oneshot::Sender<SendRequest>>,
    receive: Option<oneshot::Receiver<String>>,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<Error>,
    outcome: Option<Error>,
}

impl Signal {
    /// Addresses advertised by this ticket, for bootstrap before WSS connects.
    /// Never return the URL path, port, userinfo, ticket or query parameters.
    pub fn bootstrap(room: &Room) -> Vec<String> {
        use tokio_tungstenite::tungstenite::http::Uri;
        room.signaling_list
            .iter()
            .filter_map(|base| {
                let uri: Uri = base.parse().ok()?;
                let authority = uri.authority()?;
                (uri.scheme_str() == Some("wss") && !authority.as_str().contains('@'))
                    .then(|| authority.host().trim_matches(['[', ']']).to_owned())
            })
            .collect()
    }

    /// Actual remote IP of the established, authenticated WSS transport.
    pub fn peer_ip(&self) -> Option<IpAddr> {
        self.peer_ip
    }

    /// Direct account room. ICE policy is available only after control is granted.
    /// A host calls `published` on a successful room_info acknowledgement while
    /// still waiting for its peer. This is not a data-channel readiness signal.
    pub async fn connect_room(
        room: Room,
        ca_file: Option<&Path>,
        loopback_only: bool,
        published: impl FnOnce(),
    ) -> Result<Self, Error> {
        let engine = room::enter(&room, ca_file, loopback_only).await?;
        Ok(Self::start(room::host(engine, published).await?))
    }

    /// Ask the host in a joined room for the port mapping tool. ICE policy is
    /// available once the host's side of the room has granted the request.
    pub async fn control_room(
        room: Room,
        controller: &Controller,
        ca_file: Option<&Path>,
        loopback_only: bool,
    ) -> Result<Self, Error> {
        let engine = room::enter(&room, ca_file, loopback_only).await?;
        Ok(Self::start(room::viewer(engine, controller).await?))
    }

    /// May contain temporary relay credentials. Do not log or persist the value.
    pub fn ice(&self) -> &Value {
        &self.ice
    }

    /// One receiver per direct session. The returned strings omit the SDP prefix.
    pub fn take_candidates(&mut self) -> Option<mpsc::Receiver<String>> {
        self.candidates.take()
    }

    fn start(
        Direct {
            mut engine,
            route,
            ice,
            renew,
            early,
        }: Direct,
    ) -> Self {
        let (send, requests) = oneshot::channel();
        let (responses, receive) = oneshot::channel();
        let (stop, stopped) = oneshot::channel();
        let (candidate_tx, rx) = mpsc::channel(256);
        let session = Session {
            route,
            renew,
            candidate_tx,
            description: Some(responses),
        };
        let peer_ip = engine.peer_ip();
        let task = tokio::spawn(async move {
            let result = run(&mut engine, session, early, requests, stopped).await;
            result.err().unwrap_or(Error::Released)
        });
        Self {
            ice,
            peer_ip,
            candidates: Some(rx),
            send: Some(send),
            receive: Some(receive),
            stop: Some(stop),
            task,
            outcome: None,
        }
    }

    /// 仅在本地 WSS 写入完成后返回；不表示对端已接受该会话。
    pub async fn send_description(&mut self, local: Description) -> Result<(), Error> {
        let send = self.send.take().ok_or(Error::Protocol)?;
        let (tx, rx) = oneshot::channel();
        if send.send((local, tx)).is_err() || rx.await.is_err() {
            return Err(self.terminal().await);
        }
        Ok(())
    }

    /// 只接受本次配对的描述。证书与实际 DTLS 对端的绑定由 RTC 层检查。
    pub async fn recv_description(&mut self) -> Result<String, Error> {
        let receive = self.receive.as_mut().ok_or(Error::Protocol)?;
        let result = receive.await;
        self.receive.take();
        match result {
            Ok(description) => Ok(description),
            Err(_) => Err(self.terminal().await),
        }
    }

    /// 由运行层与业务任务并行等待。可取消；不会停止后台心跳。关闭后立即返回已缓存的终态。
    pub async fn monitor(&mut self) -> Result<(), Error> {
        Err(self.terminal().await)
    }

    async fn terminal(&mut self) -> Error {
        if let Some(result) = self.outcome {
            return result;
        }
        let error = (&mut self.task).await.unwrap_or(Error::Disconnected);
        self.outcome = Some(error);
        error
    }

    pub async fn close(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if timeout(Duration::from_secs(2), self.terminal())
            .await
            .is_err()
        {
            self.task.abort();
            self.terminal().await;
        }
    }
}

impl Drop for Signal {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Session {
    route: Route,
    /// Only a published room is renewed. A viewer's admission is not.
    renew: Option<Renewal>,
    candidate_tx: mpsc::Sender<String>,
    description: Option<oneshot::Sender<String>>,
}

impl Session {
    fn dispatch(&mut self, packet: Packet) -> Result<(), Error> {
        let name = match &packet.kind {
            Kind::Ack(id) => {
                return match &mut self.renew {
                    Some(renew) => renew.ack(*id, &packet),
                    None => Ok(()),
                };
            }
            Kind::Event(name) => name,
        };
        match self.route.receive(name, &packet)? {
            Some(Event::Description(desc)) => {
                self.description
                    .take()
                    .ok_or(Error::Protocol)?
                    .send(desc)
                    .map_err(|_| Error::Released)?;
            }
            Some(Event::Candidate(value)) => {
                // The RTC owner drops the receiver after nomination. Prior to
                // nomination a full queue is a failure, never silent loss.
                if let Err(mpsc::error::TrySendError::Full(_)) = self.candidate_tx.try_send(value) {
                    return Err(Error::Protocol);
                }
            }
            None => {}
        }
        Ok(())
    }
}

// RTC 握手和候选收集可能阻塞较久；不能要求调用方不断 poll 才能发送心跳。
async fn run(
    engine: &mut Engine,
    mut session: Session,
    early: Vec<Packet>,
    mut send: oneshot::Receiver<SendRequest>,
    mut stop: oneshot::Receiver<()>,
) -> Result<(), Error> {
    for packet in early {
        session.dispatch(packet)?;
    }
    let mut sent = false;
    let mut local: Option<Description> = None;
    loop {
        tokio::select! {
            biased;
            _ = &mut stop => {
                engine.close().await;
                return Ok(());
            }
            request = &mut send, if !sent => {
                let (description, done) = request.map_err(|_| Error::Released)?;
                session.route.send(engine, &description).await?;
                local=Some(description);
                let _ = done.send(());
                sent = true;
            }
            candidate = async {
                match &mut local {
                    Some(description) => description.candidates.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                if let (Some(description), Some(line)) = (&local, candidate) {
                    session.route.candidate(engine, description, line).await?;
                } else {
                    local = None;
                }
            }
            _=Renewal::wait(session.renew.as_ref())=>{
                if let Some(renew)=&mut session.renew {renew.refresh(engine).await?;}
            }
            message = engine.read() => {
                if let Some(packet)=engine.handle(message?).await? {session.dispatch(packet)?;}
            }
        }
    }
}
