//! 已授权设备间的一次性数据会话。心跳、SDP 和撤销事件共用一个 WSS 连接；
//! 房间断开后必须重新申请票据，不能把描述或业务数据重放到下一条连接。

mod engine;

use engine::{Engine, Event};
use serde::{Deserialize, Serialize};
use std::{path::Path, time::Duration};
use tokio::{sync::oneshot, task::JoinHandle, time::timeout};
use uu_identity::Ticket;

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

/// 一个实例只服务一次配对，允许先收或先发，双方各发送一次描述。
pub struct Signal {
    send: Option<oneshot::Sender<SendRequest>>,
    receive: Option<oneshot::Receiver<Description>>,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<Error>,
    outcome: Option<Error>,
}

impl Signal {
    /// 握手有独立期限，配对等待可由调用方取消。等待期间仍响应房间心跳。
    pub async fn connect(ticket: Ticket, ca_file: Option<&Path>) -> Result<Self, Error> {
        let mut engine = Engine::open(ticket, ca_file).await?;
        let session = engine.wait_pair().await?;
        let (send, requests) = oneshot::channel();
        let (responses, receive) = oneshot::channel();
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(async move {
            let result = run(&mut engine, session, requests, responses, stopped).await;
            result.err().unwrap_or(Error::Released)
        });
        Ok(Self {
            send: Some(send),
            receive: Some(receive),
            stop: Some(stop),
            task,
            outcome: None,
        })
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

    /// 由运行层与业务任务并行等待。可取消；不会停止后台心跳。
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

// RTC 握手和候选收集可能阻塞较久；不能要求调用方不断 poll 才能发送心跳。
async fn run(
    engine: &mut Engine,
    session: String,
    mut send: oneshot::Receiver<SendRequest>,
    receive: oneshot::Sender<Description>,
    mut stop: oneshot::Receiver<()>,
) -> Result<(), Error> {
    let mut sent = false;
    let mut reply = Some(receive);
    loop {
        tokio::select! {
            biased;
            _ = &mut stop => {
                engine.close().await;
                return Ok(());
            }
            request = &mut send, if !sent => {
                let (description, done) = request.map_err(|_| Error::Released)?;
                engine.send(&session, description).await?;
                let _ = done.send(());
                sent = true;
            }
            message = engine.read() => match engine.handle(message?).await? {
                Some(Event::Description(id, description)) if id == session => {
                    reply.take().ok_or(Error::Protocol)?
                        .send(description).map_err(|_| Error::Released)?;
                }
                Some(Event::Released(id)) if id == session => return Err(Error::Released),
                Some(Event::Paired(_)) => return Err(Error::Protocol),
                _ => {} // 旧配对的迟到消息不能取消新会话或充当其应答。
            }
        }
    }
}
