//! AUTH：在身份与应用协议都已核对的 TLS 通道内交换凭据和存活期限。
//!
//! 出口在凭据通过之前不解析任何目标，客户端在 TLS 核对完成之前不发送凭据。

use crate::{
    link::{Framing, Lifetime, Tunnel},
    proto::idle_fault,
};
use aws_lc_rs::constant_time::verify_slices_are_equal;
use bytes::BytesMut;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use twinferry_base::{
    Fault, Result,
    cli::MAX_TIMEOUT_MS,
    clock::within,
    config::{TOKEN_LENGTH, Token},
};
use twinferry_tls::{Protocol, TlsStream, finish, received};

const ACCEPTED: u8 = 0;
const REJECTED: u8 = 1;
/// 出口拒绝了客户端凭据。
pub const REFUSED: &str = "ERR_TUNNEL_AUTH";

const fn version(protocol: Protocol) -> u8 {
    match protocol {
        Protocol::Tcp => 6,
        Protocol::Packet => 7,
        Protocol::Bridge => panic!("本机桥不使用凭据认证"),
    }
}

fn refused() -> Fault {
    Fault::new(REFUSED, "客户端凭据认证失败")
}

/// 提交凭据，返回可以发送 OPEN 的隧道。总期限由调用方控制。
pub async fn login(tls: TlsStream, protocol: Protocol, token: &Token, own: Duration) -> Result<Tunnel> {
    let mut held = Courtesy(Some(tls));
    let mut early = BytesMut::new();
    let peer = offer(held.0.as_mut().expect("刚放入的通道"), &mut early, protocol, token, own).await;
    let tls = held.0.take().expect("未被取消");
    Tunnel::start(tls, &early, Framing::Frames, Lifetime { own, peer: peer? })
}

async fn offer(
    tls: &mut TlsStream,
    early: &mut BytesMut,
    protocol: Protocol,
    token: &Token,
    own: Duration,
) -> Result<Duration> {
    let hello = [&[version(protocol)][..], token.expose(), &encode(own)].concat();
    tls.write_all(&hello).await?;
    tls.flush().await?;
    if read(tls, early, None).await? != [ACCEPTED] {
        return Err(refused());
    }
    decode(read(tls, early, None).await?)
}

/// 校验客户端凭据。`idle` 是等待对端下一段数据的最长时间。
pub async fn admit(
    mut tls: TlsStream,
    protocol: Protocol,
    token: &Token,
    own: Duration,
    idle: Duration,
) -> Result<Tunnel> {
    let mut early = BytesMut::new();
    match verify(&mut tls, &mut early, protocol, token, own, idle).await {
        Ok(peer) => Tunnel::start(tls, &early, Framing::Frames, Lifetime { own, peer }),
        Err(fault) => {
            if fault.is(REFUSED) {
                finish(tls, &[REJECTED]).await;
            }
            Err(fault)
        }
    }
}

async fn verify(
    tls: &mut TlsStream,
    early: &mut BytesMut,
    protocol: Protocol,
    token: &Token,
    own: Duration,
    idle: Duration,
) -> Result<Duration> {
    let idle = Some(idle);
    if read(tls, early, idle).await? != [version(protocol)] {
        return Err(Fault::plain("不支持的隧道认证版本"));
    }
    let received: [u8; TOKEN_LENGTH] = read(tls, early, idle).await?;
    verify_slices_are_equal(&received, token.expose()).map_err(|_| refused())?;
    let peer = decode(read(tls, early, idle).await?)?;
    tls.write_all(&[&[ACCEPTED][..], &encode(own)].concat()).await?;
    tls.flush().await?;
    Ok(peer)
}

fn encode(own: Duration) -> [u8; 4] {
    u32::try_from(own.as_millis()).expect("期限已限制在定时器范围内").to_be_bytes()
}

fn decode(bytes: [u8; 4]) -> Result<Duration> {
    match u64::from(u32::from_be_bytes(bytes)) {
        ms @ 1..=MAX_TIMEOUT_MS => Ok(Duration::from_millis(ms)),
        _ => Err(Fault::plain("对端隧道存活超时超出定时器范围")),
    }
}

/// 读取定长字段，多读到的字节留在 `early`。
async fn read<const N: usize>(tls: &mut TlsStream, early: &mut BytesMut, idle: Option<Duration>) -> Result<[u8; N]> {
    while early.len() < N {
        let more = tls.read_buf(early);
        let count = match idle {
            Some(limit) => within(limit, more).await.ok_or_else(|| idle_fault(limit))?,
            None => more.await,
        };
        if received(count)? == 0 {
            return Err(Fault::plain("连接在读取完成前关闭"));
        }
    }
    Ok(early.split_to(N)[..].try_into().expect("长度已确认"))
}

/// 认证中的通道。建链可能在任意等待点被取消，此时在后台礼貌结束。
struct Courtesy(Option<TlsStream>);

impl Drop for Courtesy {
    fn drop(&mut self) {
        if let Some(tls) = self.0.take() {
            tokio::spawn(finish(tls, &[]));
        }
    }
}
