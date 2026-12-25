use crate::flows::{dns_endpoint, relay};
use crate::invalid;
use crate::policy::Policy;
use futures::{SinkExt, StreamExt, stream::FuturesUnordered};
use netstack_smoltcp::smoltcp::wire::{IpProtocol, Ipv4Packet, Ipv6Packet, TcpPacket, UdpPacket};
use netstack_smoltcp::{Runner, Stack, StackBuilder, TcpListener, UdpSocket};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::os::fd::OwnedFd;
use tokio::io::unix::AsyncFd;
use tokio::sync::watch;
use tokio::time::{Duration, timeout};

const MTU: usize = 1500;
// Darwin utun prepends a network-order address family, not an Ethernet header.
const INET: u32 = 2;
const INET6: u32 = 30;

pub fn build() -> io::Result<(Stack, Runner, UdpSocket, TcpListener)> {
    let (stack, runner, dns, tcp) = StackBuilder::default()
        .mtu(MTU)
        .enable_tcp(true)
        .tcp_recv_buffer_size(65536)
        .tcp_send_buffer_size(65536)
        .enable_udp(true)
        .build()?;
    Ok((
        stack,
        runner.ok_or_else(invalid)?,
        dns.ok_or_else(invalid)?,
        tcp.ok_or_else(invalid)?,
    ))
}

type Tuple = (SocketAddr, SocketAddr);

// netstack-smoltcp yields a stream at SYN, before the local ACK. Closing a
// rejected stream in SYN-RECEIVED can race the SYN-ACK and lose the FIN.
// Wait only for the handshake, never for payload (server-first protocols).
#[derive(Clone, Copy, PartialEq)]
enum PeerState {
    Syn,
    Connected,
    Reset,
}

struct Handshake {
    state: watch::Sender<PeerState>,
    wait: Option<watch::Receiver<PeerState>>,
}

// Exclude unsupported traffic before handing a frame to the TCP or DNS stack.
// Repeated SYNs must not create another SOCKS connection for a live tuple.
fn admit(frame: &[u8], flows: &mut HashMap<Tuple, Handshake>) -> bool {
    if frame.len() < 5 || frame.len() > MTU + 4 {
        return false;
    }
    let af = u32::from_be_bytes(frame[..4].try_into().unwrap());
    let data = &frame[4..];
    let (src, dst, proto, payload): (IpAddr, IpAddr, _, _) = match (af, data[0] >> 4) {
        (INET, 4) => {
            let Ok(ip) = Ipv4Packet::new_checked(data) else {
                return false;
            };
            if ip.more_frags() || ip.frag_offset() != 0 {
                return false;
            }
            (
                ip.src_addr().into(),
                ip.dst_addr().into(),
                ip.next_header(),
                ip.payload(),
            )
        }
        (INET6, 6) => {
            let Ok(ip) = Ipv6Packet::new_checked(data) else {
                return false;
            };
            (
                ip.src_addr().into(),
                ip.dst_addr().into(),
                ip.next_header(),
                ip.payload(),
            )
        }
        _ => return false,
    };
    for addr in [src, dst] {
        if addr.is_unspecified()
            || addr.is_multicast()
            || addr.to_canonical().is_loopback()
            || matches!(addr, IpAddr::V4(a) if a.is_broadcast())
        {
            return false;
        }
    }
    match proto {
        IpProtocol::Tcp => {
            let Ok(tcp) = TcpPacket::new_checked(payload) else {
                return false;
            };
            if tcp.dst_port() == 0 || tcp.src_port() == 0 {
                return false;
            }
            let key = (
                SocketAddr::new(src, tcp.src_port()),
                SocketAddr::new(dst, tcp.dst_port()),
            );
            if tcp.syn() && !tcp.ack() {
                if flows.len() >= 512 || flows.contains_key(&key) {
                    return false;
                }
                let (state, wait) = watch::channel(PeerState::Syn);
                flows.insert(
                    key,
                    Handshake {
                        state,
                        wait: Some(wait),
                    },
                );
            } else if let Some(flow) = flows.get(&key) {
                if tcp.rst() {
                    let _ = flow.state.send(PeerState::Reset);
                } else if tcp.ack() && *flow.state.borrow() == PeerState::Syn {
                    let _ = flow.state.send(PeerState::Connected);
                }
            }
            true
        }
        IpProtocol::Udp => UdpPacket::new_checked(payload).is_ok_and(|pkt| {
            pkt.src_port() != 0 && dns_endpoint(SocketAddr::new(dst, pkt.dst_port()))
        }),
        _ => false,
    }
}

pub struct Device(AsyncFd<File>);

impl Device {
    pub fn new(fd: OwnedFd) -> io::Result<Self> {
        fcntl_setfl(&fd, fcntl_getfl(&fd)? | OFlags::NONBLOCK)?;
        // SAFETY: File owns the duplicated descriptor until deregistration;
        // no operation on Device replaces or separately closes it.
        Ok(Self(unsafe { AsyncFd::register(File::from(fd)) }?))
    }

    async fn receive(&self, frame: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut ready = self.0.readable().await?;
            if let Ok(result) = ready.try_io(|fd| fd.get_ref().read(frame)) {
                return result;
            }
        }
    }

    async fn send(&self, packet: &[u8]) -> io::Result<()> {
        let af = match packet.first().map(|b| b >> 4) {
            Some(4) => INET,
            Some(6) => INET6,
            _ => return Err(invalid()),
        };
        let mut frame = Vec::with_capacity(packet.len() + 4);
        frame.extend(af.to_be_bytes());
        frame.extend(packet);
        loop {
            let mut ready = self.0.writable().await?;
            if let Ok(result) = ready.try_io(|fd| fd.get_ref().write(&frame)) {
                return if result? == frame.len() {
                    Ok(())
                } else {
                    Err(invalid())
                };
            }
        }
    }

    pub async fn serve(
        self,
        stack: Stack,
        mut tcp: TcpListener,
        dns: UdpSocket,
        policy: Policy,
    ) -> io::Result<()> {
        let (mut into_stack, mut outbound) = stack.split();
        let (mut queries, mut answers) = dns.split();
        let flows = RefCell::new(HashMap::new());
        let upload = async {
            let mut frame = [0u8; MTU + 5];
            loop {
                let n = self.receive(&mut frame).await?;
                if n == 0 {
                    return Err(invalid());
                }
                if admit(&frame[..n], &mut flows.borrow_mut()) {
                    into_stack.send(frame[4..n].to_vec()).await?;
                }
            }
        };
        let download = async {
            while let Some(packet) = outbound.next().await {
                self.send(&packet?).await?;
            }
            Err(invalid())
        };
        let streams = async {
            let mut jobs = FuturesUnordered::new();
            loop {
                tokio::select! {
                    next = tcp.next() => {
                        let (peer, src, dst) = next.ok_or_else(invalid)?;
                        let mut wait = flows.borrow_mut().get_mut(&(src,dst))
                            .and_then(|flow| flow.wait.take()).ok_or_else(invalid)?;
                        let p = policy.clone();
                        jobs.push(async move {
                            // A proxy failure closes this stream only. Neither
                            // the payload nor the flow is submitted a second time.
                            if let Ok(Ok(())) = timeout(Duration::from_secs(15), wait.changed()).await
                                && *wait.borrow() == PeerState::Connected {
                                // RST cancels even a pending SOCKS negotiation.
                                // FIN belongs to the TCP stack: drain the reply.
                                tokio::select! {
                                    biased;
                                    _ = wait.changed() => (),
                                    _ = relay(peer, src, dst, p) => (),
                                }
                            }
                            (src, dst)
                        });
                    }
                    Some(key) = jobs.next(), if !jobs.is_empty() => {
                        flows.borrow_mut().remove(&key);
                    }
                }
            }
        };
        let names = async {
            let mut jobs = FuturesUnordered::new();
            loop {
                tokio::select! {
                    next = queries.next(), if jobs.len() < 128 => {
                        let (query, src, dst) = next.ok_or_else(invalid)?;
                        let p = policy.clone();
                        jobs.push(async move { (p.dns(&query).await, dst, src) });
                    }
                    Some((result, dst, src)) = jobs.next(), if !jobs.is_empty() => {
                        if let Ok(reply) = result && reply.len() <= MTU - 48 {
                            answers.send((reply, dst, src)).await?;
                        }
                    }
                }
            }
        };
        tokio::select! {
            r = upload => r,
            r = download => r,
            r = streams => r,
            r = names => r,
        }
    }
}
