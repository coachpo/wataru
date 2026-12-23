//! 已授权设备间的一次性数据会话。心跳、SDP 和撤销事件共用一个 WSS 连接；
//! 房间断开后必须重新申请票据，不能把描述或业务数据重放到下一条连接。

mod engine;
mod packet;
mod room;
mod soac;

use engine::{Authorization, Engine};
use packet::{Kind, Packet};
use room::{Direct, Renewal};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::VecDeque, path::Path, time::Duration};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::timeout,
};
use uu_identity::{Room, Ticket};

/// 只交换完整的 data-only SDP 和公开的端点证书。SDP 中有 ICE 身份材料，不打印。
#[derive(Serialize, Deserialize)]
pub struct Description {
    pub sdp: String,
    pub certificate: String,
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
    Description(Description),
    Candidate(String),
}

enum Route {
    Provider(String),
    Room(soac::Route),
}

fn provider_id(packet: &Packet) -> Result<&str, Error> {
    packet.check()?;
    packet.data["session"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or(Error::Protocol)
}

impl Route {
    async fn send(&self, engine: &mut Engine, description: Description) -> Result<(), Error> {
        match self {
            Self::Provider(session) => {
                let value = json!(["soac", {"session":session,"data":description}]);
                engine.text(format!("42{value}")).await
            }
            Self::Room(route) => route.send(engine, description).await,
        }
    }

    fn receive(
        &self,
        mut packet: Packet,
        renew: Option<&mut Renewal>,
    ) -> Result<Option<Event>, Error> {
        match self {
            Self::Room(route) => match &packet.kind {
                Kind::Ack(id) => {
                    if let Some(renew) = renew {
                        renew.ack(*id, &packet)?;
                    }
                    Ok(None)
                }
                Kind::Event(name) => route.receive(name, &packet),
            },
            Self::Provider(session) => {
                let current = provider_id(&packet)? == session;
                let Kind::Event(name) = &packet.kind else {
                    return Err(Error::Protocol);
                };
                match name.as_str() {
                    "soac" => {
                        let description = serde_json::from_value(packet.data["data"].take())
                            .map_err(|_| Error::Protocol)?;
                        Ok(current.then_some(Event::Description(description)))
                    }
                    "released" | "left" | "leave" if current => Err(Error::Released),
                    "released" | "left" | "leave" => Ok(None),
                    _ => Err(Error::Protocol),
                }
            }
        }
    }
}

/// 一个实例只服务一次配对，允许先收或先发，双方各发送一次描述。
pub struct Signal {
    ice: Value,
    candidates: Option<mpsc::Receiver<String>>,
    send: Option<oneshot::Sender<SendRequest>>,
    receive: Option<oneshot::Receiver<Description>>,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<Error>,
    outcome: Option<Error>,
}

impl Signal {
    /// 握手有独立期限，配对等待可由调用方取消。等待期间仍响应房间心跳。
    pub async fn connect(ticket: Ticket, ca_file: Option<&Path>) -> Result<Self, Error> {
        let mut engine = Engine::open(
            &ticket.signaling_server,
            Authorization::Provider(&ticket.token),
            ca_file,
            None,
        )
        .await?;
        let packet = engine.next_packet().await?;
        let id = provider_id(&packet)?;
        if !matches!(&packet.kind,Kind::Event(name) if name=="paired") {
            return Err(Error::Protocol);
        }
        Ok(Self::start(
            engine,
            Route::Provider(id.into()),
            ticket.ice,
            None,
            VecDeque::new(),
        ))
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
        let Direct {
            engine,
            route,
            ice,
            renew,
            pending,
        } = room::pair(room, ca_file, loopback_only, published).await?;
        Ok(Self::start(engine, Route::Room(route), ice, renew, pending))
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
        mut engine: Engine,
        route: Route,
        ice: Value,
        renew: Option<Renewal>,
        pending: VecDeque<Packet>,
    ) -> Self {
        let (send, requests) = oneshot::channel();
        let (responses, receive) = oneshot::channel();
        let (stop, stopped) = oneshot::channel();
        let (candidate_tx, rx) = mpsc::channel(256);
        let candidates = matches!(route, Route::Room(_)).then_some(rx);
        let session = Session {
            route,
            renew,
            pending,
            candidate_tx,
            description: Some(responses),
        };
        let task = tokio::spawn(async move {
            let result = run(&mut engine, session, requests, stopped).await;
            result.err().unwrap_or(Error::Released)
        });
        Self {
            ice,
            candidates,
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
    pub async fn recv_description(&mut self) -> Result<Description, Error> {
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
    renew: Option<Renewal>,
    pending: VecDeque<Packet>,
    candidate_tx: mpsc::Sender<String>,
    description: Option<oneshot::Sender<Description>>,
}

impl Session {
    fn dispatch(&mut self, packet: Packet) -> Result<(), Error> {
        match self.route.receive(packet, self.renew.as_mut())? {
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
    mut send: oneshot::Receiver<SendRequest>,
    mut stop: oneshot::Receiver<()>,
) -> Result<(), Error> {
    let mut sent = false;
    while let Some(packet) = session.pending.pop_front() {
        session.dispatch(packet)?;
    }
    loop {
        tokio::select! {
            biased;
            _ = &mut stop => {
                engine.close().await;
                return Ok(());
            }
            request = &mut send, if !sent => {
                let (description, done) = request.map_err(|_| Error::Released)?;
                session.route.send(engine, description).await?;
                let _ = done.send(());
                sent = true;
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
