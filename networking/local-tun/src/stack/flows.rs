use super::activity::{self, Flow, Link};
use super::invalid;
use super::policy::{Interfaces, Policy};
use crate::engine::Action;
use netstack_smoltcp::TcpStream as VirtualStream;
use socket2::SockRef;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};
use tokio::time::{Duration, Instant, timeout};

pub fn dns_endpoint(endpoint: SocketAddr) -> bool {
    endpoint.port() == 53
        && (endpoint.ip() == Ipv4Addr::new(198, 18, 0, 1)
            || endpoint.ip() == Ipv6Addr::new(0xfd7a, 0x7761, 0x7461, 0x7275, 0, 0, 0, 1))
}

async fn tcp_dns(mut peer: VirtualStream, policy: Policy) -> io::Result<()> {
    loop {
        let n = peer.read_u16().await? as usize;
        if !(12..=4096).contains(&n) {
            return Err(invalid());
        }
        let mut query = vec![0; n];
        peer.read_exact(&mut query).await?;
        let reply = policy.dns(&query).await?;
        peer.write_u16(reply.len() as u16).await?;
        peer.write_all(&reply).await?;
    }
}

fn routable(ip: IpAddr) -> bool {
    let addr = ip.to_canonical();
    !addr.is_unspecified() && !addr.is_loopback() && !addr.is_multicast()
}

async fn direct(interfaces: &Interfaces, target: IpAddr, port: u16) -> io::Result<TcpStream> {
    if !routable(target) {
        return Err(invalid());
    }
    scoped(interfaces, target)?.connect(SocketAddr::new(target, port)).await
}

/// 创建业务连接的套接字，与派生子进程互斥。
fn socket(create: fn() -> io::Result<TcpSocket>) -> io::Result<TcpSocket> {
    let _exclusive = crate::FORK.lock().expect("派生锁");
    create()
}

fn scoped(interfaces: &Interfaces, target: IpAddr) -> io::Result<TcpSocket> {
    // Never use an unscoped connect: the ordinary route could lead straight
    // back to utun, especially while the physical network is changing.
    let socket = match target {
        IpAddr::V4(_) => {
            let socket = socket(TcpSocket::new_v4)?;
            SockRef::from(&socket).bind_device_by_index_v4(Some(interfaces.physical4.ok_or_else(invalid)?))?;
            socket
        }
        IpAddr::V6(_) => {
            let socket = socket(TcpSocket::new_v6)?;
            SockRef::from(&socket).bind_device_by_index_v6(Some(interfaces.physical6.ok_or_else(invalid)?))?;
            socket
        }
    };
    Ok(socket)
}

fn request(target: &str, port: u16) -> io::Result<Vec<u8>> {
    let mut msg = vec![5, 1, 0];
    match target.parse::<IpAddr>() {
        Ok(addr) if !routable(addr) => return Err(invalid()),
        Ok(IpAddr::V4(ip)) => {
            msg.push(1);
            msg.extend(ip.octets());
        }
        Ok(IpAddr::V6(ip)) => {
            msg.push(4);
            msg.extend(ip.octets());
        }
        Err(_) if !target.is_empty() && target.is_ascii() => {
            msg.extend([3, u8::try_from(target.len()).map_err(|_| invalid())?]);
            msg.extend(target.as_bytes());
        }
        _ => return Err(invalid()),
    }
    msg.extend(port.to_be_bytes());
    Ok(msg)
}

async fn negotiate(mut socket: TcpStream, request: &[u8], policy: &Policy, port: u16) -> io::Result<TcpStream> {
    socket.write_all(&[5, 1, 0]).await?;
    let mut hello = [0; 2];
    socket.read_exact(&mut hello).await?;
    if hello != [5, 0] {
        return Err(invalid());
    }
    // The listener's port could have been reused before this connect.
    // Authenticate the accepted socket before revealing its destination.
    policy.verify(port, socket.local_addr()?.port()).await?;
    // CONNECT 交给入口后，普通关闭只会发 FIN，入口仍会继续建链。
    // 等待答复时取消或超时要发 RST；协商返回后恢复普通关闭和双向半关闭。
    SockRef::from(&socket).set_linger(Some(Duration::ZERO))?;
    let result = socks_connect(&mut socket, request).await;
    SockRef::from(&socket).set_linger(None)?;
    result?;
    Ok(socket)
}

async fn socks_connect(socket: &mut TcpStream, request: &[u8]) -> io::Result<()> {
    socket.write_all(request).await?;
    let mut head = [0; 4];
    socket.read_exact(&mut head).await?;
    if head[..3] != [5, 0, 0] {
        return Err(invalid());
    }
    let n = match head[3] {
        1 => 4,
        4 => 16,
        3 => socket.read_u8().await? as usize,
        _ => return Err(invalid()),
    };
    socket.read_exact(&mut [0; 257][..n + 2]).await?;
    Ok(())
}

async fn dial(policy: &Policy, src: SocketAddr, dst: SocketAddr) -> io::Result<(TcpStream, Option<Flow>)> {
    let (id, action) = policy.decide(src, dst).await?;
    match action {
        Action::Direct { target } => {
            let start = Instant::now();
            let result = timeout(Duration::from_secs(45), direct(&policy.interfaces, target, dst.port()))
                .await
                .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()));
            policy.result(id, 0, start, result.is_ok(), false);
            let socket = result?;
            let flow = Flow::open(&policy.events, id, src, dst, Link::Direct(socket.peer_addr()?.ip()));
            Ok((socket, flow))
        }
        Action::Proxy { port, target, alternatives } => {
            let request = request(&target, dst.port())?;
            for port in std::iter::once(port).chain(alternatives) {
                let start = Instant::now();
                if !policy.interfaces.allows(port) {
                    policy.result(id, port, start, false, true);
                    continue;
                }
                let connect = async {
                    let listener = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
                    socket(TcpSocket::new_v4)?.connect(listener).await
                };
                let Ok(Ok(socket)) = timeout(Duration::from_secs(2), connect).await else {
                    policy.result(id, port, start, false, true);
                    continue;
                };
                // Correlate with the core's accept timestamp and peer port,
                // before the potentially long SOCKS negotiation.
                let link = Link::Socks { proxy: port, peer: socket.local_addr()?.port() };
                let flow = Flow::open(&policy.events, id, src, dst, link);
                // Once the chosen entry accepts TCP we cannot know whether a
                // SOCKS failure means policy denial or an unreachable target.
                let result = timeout(Duration::from_secs(46), negotiate(socket, &request, policy, port))
                    .await
                    .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()));
                policy.result(id, port, start, result.is_ok(), false);
                return Ok((result?, flow));
            }
            Err(invalid())
        }
        Action::Reject => Err(invalid()),
    }
}

/// 放弃一条连接之前，最多等应用这么久。
const SETTLE: Duration = Duration::from_millis(100);

pub async fn relay(mut peer: VirtualStream, src: SocketAddr, dst: SocketAddr, policy: Policy) -> io::Result<()> {
    if dns_endpoint(dst) {
        return tcp_dns(peer, policy).await;
    }
    let dialed = if dst.port() == 53 || !routable(dst.ip()) { Err(invalid()) } else { dial(&policy, src, dst).await };
    let (mut upstream, flow) = match dialed {
        Ok(dialed) => dialed,
        Err(error) => {
            // 拒绝可能比协议栈处理握手的最后一个 ACK 还快。此时就关闭，那个 ACK 会被当成对 FIN 的确认，
            // 应用再也等不到连接结束。读到数据说明握手已经完成；不先发送的应用，稍等片刻也足够处理完。
            let _ = timeout(SETTLE, peer.read(&mut [0])).await;
            return Err(error);
        }
    };
    activity::copy(&mut peer, &mut upstream, flow).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Config;

    #[tokio::test]
    async fn direct_requires_a_scope_for_the_selected_family() {
        let name = if cfg!(target_os = "macos") { c"lo0" } else { c"lo" };
        // SAFETY: name is a NUL-terminated constant.
        let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
        assert_ne!(index, 0);
        let mut routes = Interfaces::new(&Config::default());
        let v4 = "192.0.2.1".parse().unwrap();
        let v6 = "2001:db8::1".parse().unwrap();
        assert!(scoped(&routes, v4).is_err());
        routes.physical4 = index.try_into().ok();
        assert!(scoped(&routes, v6).is_err());
        routes.physical6 = index.try_into().ok();
        let four = scoped(&routes, v4).unwrap();
        let six = scoped(&routes, v6).unwrap();
        assert_eq!(SockRef::from(&four).device_index_v4().unwrap(), routes.physical4);
        assert_eq!(SockRef::from(&six).device_index_v6().unwrap(), routes.physical6);
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let _loopback = four.connect(listener.local_addr().unwrap()).await.unwrap();
    }

    #[test]
    fn no_socks_dial_back_into_loopback() {
        for target in ["127.0.0.1", "::ffff:127.0.0.1", "::1", "0.0.0.0"] {
            assert!(request(target, 80).is_err());
        }
    }
}
