//! 双向转发。

use crate::channel::Channel;
use bytes::Bytes;
use std::{sync::OnceLock, time::Duration};
use wataru_base::{
    Fault, Result,
    clock::{Tick, sleep, within},
};

/// 一端失效后，它送达的数据最多再用这么久交付。
const TAIL: Duration = Duration::from_secs(1);

/// 无进展期限。只有 TCP 端能反映真实消费，隧道端的背压由对侧的 TCP 端负责计时。
#[derive(Clone, Copy)]
pub struct Stall {
    pub limit: Duration,
    /// 隧道端写不动时也计时。本机桥的对端是系统扩展，没有另一侧替它计时。
    pub tunnels: bool,
}

/// 转发到两个方向都正常结束。任一方向失败即取消两端，并返回首个原因。
///
/// 一端失效之前送达的数据仍然有效，先交付给另一端再取消：对端发完数据随即复位连接很常见，
/// 接收方应当看到完整的前缀，然后才是中断。接收方太慢时不超过 [`TAIL`]。
///
/// TCP 端在数据交付完成后马上释放；返回时隧道的 TLS 也已收尾，调用方可以据此释放名额。
pub async fn relay(far: Channel, near: Channel, stall: Stall) -> Result<()> {
    let tail = OnceLock::new();
    let outcome = {
        let both = async { tokio::try_join!(copy(&far, &near, stall), copy(&near, &far, stall)).map(drop) };
        tokio::select! {
            biased;
            result = both => result,
            fault = lagging(&far, stall) => Err(fault),
            fault = lagging(&near, stall) => Err(fault),
            fault = departed(&far, &near, &tail) => Err(fault),
            fault = departed(&near, &far, &tail) => Err(fault),
        }
    };
    match outcome {
        Ok(()) => tokio::try_join!(settled(far), settled(near)).map(drop),
        Err(fault) => {
            let remaining = TAIL.saturating_sub(tail.get_or_init(Tick::now).elapsed());
            tokio::join!(release(far, &fault, remaining), release(near, &fault, remaining));
            Err(fault)
        }
    }
}

/// 取消一端。TCP 要先等已经写出的数据送达，否则复位会把它们一起丢弃。
async fn release(channel: Channel, fault: &Fault, remaining: Duration) {
    if let Channel::Tcp(tcp) = &channel {
        tcp.drained(remaining).await;
    }
    channel.abort(fault.clone()).await;
}

async fn settled(channel: Channel) -> Result<()> {
    match channel {
        Channel::Tunnel(tunnel) => tunnel.closed().await,
        Channel::Tcp(_) => Ok(()),
    }
}

async fn lagging(channel: &Channel, stall: Stall) -> Fault {
    match channel {
        Channel::Tcp(tcp) => tcp.lagging(stall.limit).await,
        Channel::Tunnel(_) => std::future::pending().await,
    }
}

/// 单个方向。来源失效时，读取会先交出已经送达的数据，再报告原因。
async fn copy(source: &Channel, sink: &Channel, stall: Stall) -> Result<()> {
    while let Some(chunk) = source.read().await? {
        match write(sink, chunk, stall).await {
            Ok(()) => {}
            // 去处已经失效，但它送达的数据可能还没有交付完，由 `departed` 决定何时结束。
            Err(_) if sink.refusal().is_some() => std::future::pending().await,
            Err(fault) => return Err(fault),
        }
    }
    sink.finish()?;
    // 扩展停读时可能再也没有下一次写入来观察背压。最后一批也必须交给套接字。
    if stall.tunnels
        && let Channel::Tunnel(tunnel) = sink
    {
        match within(stall.limit, tunnel.flush()).await {
            Some(Ok(())) => {}
            // 与普通写入同理，去处已经失效也不能丢掉它在断开前送来的数据。
            Some(Err(_)) => std::future::pending().await,
            None => return Err(Fault::timed_out("隧道尾部排空超时")),
        }
    }
    Ok(())
}

/// `channel` 失效，而且不必再等它送达的数据交付时，返回失效的原因。
/// 数据在此之前交付完的，由那个方向的读取报告。
async fn departed(channel: &Channel, other: &Channel, tail: &OnceLock<Tick>) -> Fault {
    channel.broken().await;
    let start = tail.get_or_init(Tick::now);
    tokio::select! {
        // 它正常结束了自己的方向，数据完整。还有内容要写给它才算失败。
        () = channel.exhausted() => channel.refused().await,
        // 两端都已失效，剩余的数据没有去处。
        () = other.broken() => {}
        () = sleep(TAIL.saturating_sub(start.elapsed())) => {}
    }
    channel.failure()
}

async fn write(sink: &Channel, chunk: Bytes, stall: Stall) -> Result<()> {
    match sink {
        Channel::Tcp(tcp) => tcp.write(chunk, Some(stall.limit)).await,
        Channel::Tunnel(tunnel) if stall.tunnels => {
            within(stall.limit, tunnel.write(chunk)).await.unwrap_or_else(|| Err(Fault::timed_out("数据报排空超时")))
        }
        Channel::Tunnel(tunnel) => tunnel.write(chunk).await,
    }
}
