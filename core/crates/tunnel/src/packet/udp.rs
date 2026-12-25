//! 绑定单一目标的 UDP 会话。出口和系统扩展的直连共用。

use super::{Framer, TARGET_DNS, payloads, protocol};
use crate::{link::Tunnel, meter::Meter};
use bytes::{BufMut, BytesMut};
use std::{
    cell::RefCell,
    io,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};
use tokio::{io::Interest, net::UdpSocket};
use twinferry_base::{
    Abort, Fault, Result, Target,
    clock::{sleep, within},
    fault::TIMED_OUT,
    log::log,
    resolve::{Lookup, literal},
};

const MAX_IPV4: usize = 65507;
/// 长度字段能表示的最大数据报。
const LARGEST: usize = 65535;
/// 网卡流控时的重试间隔。
const CONGESTED: Duration = Duration::from_millis(2);
/// 发送队列占满超过这么久才算下行阻塞。
const BRIEF: Duration = Duration::from_millis(20);

thread_local! {
    static DATAGRAM: RefCell<Vec<u8>> = RefCell::new(vec![0; LARGEST]);
}

/// 解析目标并绑定对端。成功只说明本地已就绪，不代表目标可达。
pub async fn connect(target: &Target, lookup: &impl Lookup, signal: &Abort) -> Result<UdpSocket> {
    let mut address = match literal(&target.host) {
        Some(address) => address,
        None => {
            let found = lookup.resolve(&target.host, signal).await;
            let found = found.map_err(|fault| match signal.reason() {
                Some(reason) if reason.is(TIMED_OUT) => Fault::new(TARGET_DNS, "UDP 目标解析超时"),
                Some(reason) => reason,
                None => Fault::new(TARGET_DNS, fault.to_string()),
            })?;
            *found.first().ok_or_else(|| Fault::new(TARGET_DNS, "UDP 目标没有地址"))?
        }
    };
    signal.check()?;
    address.set_port(target.port);
    let local: SocketAddr =
        if address.is_ipv4() { (Ipv4Addr::UNSPECIFIED, 0).into() } else { (Ipv6Addr::UNSPECIFIED, 0).into() };
    let socket = UdpSocket::bind(local).await?;
    // macOS 以发送缓冲的大小限制单个数据报，默认只有 9216 字节。
    #[cfg(target_os = "macos")]
    socket2::SockRef::from(&socket).set_send_buffer_size(LARGEST)?;
    socket.connect(address).await?;
    Ok(socket)
}

/// 转发到任一方结束。`wire` 上是带长度前缀的报文流，结束写侧的一方不再等待回包。
/// `meter` 只统计 UDP 载荷。
pub async fn relay(wire: Tunnel, socket: UdpSocket, stall: Duration, meter: &Meter) -> Result<()> {
    let outcome = tokio::select! {
        biased;
        result = send(&wire, &socket, meter) => result,
        fault = receive(&wire, &socket, stall, meter) => Err(fault),
    };
    drop(socket);
    meter.end_read();
    meter.end_write();
    match outcome {
        Ok(()) => wire.finish(),
        Err(fault) => wire.destroy(fault),
    }
    let result = wire.closed().await;
    meter.close();
    result
}

async fn send(wire: &Tunnel, socket: &UdpSocket, meter: &Meter) -> Result<()> {
    let limit = if socket.peer_addr()?.is_ipv4() { MAX_IPV4 } else { usize::MAX };
    let mut framer = Framer::udp();
    while let Some(chunk) = wire.take(usize::MAX).await? {
        let batch = framer.accept(chunk)?;
        for payload in payloads(batch) {
            if payload.len() > limit {
                return Err(protocol("IPv4 UDP 数据报过长"));
            }
            persist(|| socket.send(&payload)).await?;
            meter.add_up(payload.len());
        }
    }
    framer.finish()
}

/// 发送一个数据报。
///
/// 网卡正被流控时，macOS 对已连接的套接字返回 `ENOBUFS`。它与发送缓冲已满是同一回事，稍后重试即可，
/// 不能因此结束会话；等待期间不再取新的数据，背压由隧道传回来源。
async fn persist<F: Future<Output = io::Result<usize>>>(mut send: impl FnMut() -> F) -> io::Result<usize> {
    loop {
        match send().await {
            Err(error) if error.raw_os_error() == Some(libc::ENOBUFS) => sleep(CONGESTED).await,
            result => return result,
        }
    }
}

async fn receive(wire: &Tunnel, socket: &UdpSocket, stall: Duration, meter: &Meter) -> Fault {
    loop {
        let datagram = match next(socket).await {
            Ok(datagram) => datagram,
            Err(error) => return error.into(),
        };
        let size = datagram.len() - 2;
        if let Err(fault) = wire.push(datagram) {
            return fault;
        }
        meter.add_down(size);
        if wire.congested()
            && let Err(fault) = relieved(wire, socket, stall).await
        {
            return fault;
        }
    }
}

/// 等到发送队列恢复余量。
///
/// UDP 无法反压远端：下行阻塞时只能整包丢弃，不能无限累积，也不能切开数据报。突发的回包也会占满队列，
/// 但那只是发送任务还没轮到，此时停读即可，后面的回包留在系统的接收缓冲里。
async fn relieved(wire: &Tunnel, socket: &UdpSocket, stall: Duration) -> Result<()> {
    if let Some(ready) = within(BRIEF, wire.writable()).await {
        return ready;
    }
    let mut dropped = 0;
    let waiting = async {
        loop {
            tokio::select! {
                biased;
                ready = wire.writable() => return ready,
                datagram = next(socket) => drop(datagram?),
            }
            dropped += 1;
        }
    };
    let ready = within(stall, waiting).await;
    if dropped > 0 {
        log(format_args!("UDP 下行阻塞，丢弃 {dropped} 个回包"));
    }
    ready.unwrap_or_else(|| Err(Fault::timed_out("UDP 回包排空超时")))
}

/// 下一个回包，附长度前缀。目标不可达等异步错误同样在这里返回。
async fn next(socket: &UdpSocket) -> io::Result<BytesMut> {
    loop {
        socket.ready(Interest::READABLE | Interest::ERROR).await?;
        let received = DATAGRAM.with_borrow_mut(|buffer| {
            socket.try_recv(buffer).map(|size| {
                let mut datagram = BytesMut::with_capacity(2 + size);
                datagram.put_u16(size as u16);
                datagram.put_slice(&buffer[..size]);
                datagram
            })
        });
        match received {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if let Some(error) = socket.take_error()? {
                    return Err(error);
                }
            }
            other => return other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::ready;

    #[tokio::test]
    async fn congestion_delays_a_datagram_but_other_errors_end_the_session() {
        let failure = io::Error::from_raw_os_error;
        let mut attempts = vec![Ok(7), Err(failure(libc::ENOBUFS)), Err(failure(libc::ENOBUFS))];
        assert_eq!(persist(|| ready(attempts.pop().unwrap())).await.unwrap(), 7);
        assert!(attempts.is_empty());
        let refused = persist(|| ready(Err(failure(libc::ECONNREFUSED)))).await;
        assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::ConnectionRefused);
    }
}
