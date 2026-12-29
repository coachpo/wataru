//! UDP 会话：边界、目标不可达、下行丢弃与结束。

mod support;

use bytes::Bytes;
use std::{sync::mpsc, time::Duration};
use support::*;
#[cfg(target_os = "linux")]
use tokio::io::AsyncReadExt;
use tokio::{io::AsyncWriteExt, net::UdpSocket};
use wataru_base::{
    Abort, Fault, Result, Target,
    clock::{Tick, within},
    resolve::{Addresses, Lookup, Resolver, UdpLookup},
};
use wataru_tunnel::{
    Protocol, Tunnel,
    frame::{END_FRAME, HEARTBEAT_FRAME},
    meter::Meter,
    packet::{Framer, payloads, udp},
};

fn framed(payload: &[u8]) -> Vec<u8> {
    [&(payload.len() as u16).to_be_bytes()[..], payload].concat()
}

/// 返回（客户端隧道，目标套接字，会话结果）。
async fn session(address: &str, stall: Duration) -> (Tunnel, UdpSocket, tokio::task::JoinHandle<Result<()>>) {
    let target = UdpSocket::bind((address, 0)).await.unwrap();
    // macOS 默认不允许发送这里用到的大数据报。
    #[cfg(target_os = "macos")]
    socket2::SockRef::from(&target).set_send_buffer_size(65_535).unwrap();
    let endpoint = Target::new(address, target.local_addr().unwrap().port());
    let deadline = Tick::now() + PATIENCE;
    let socket = udp::connect(&endpoint, &Resolver::new(Duration::ZERO), &Abort::new(), deadline).await.unwrap();
    let (client, server) = tunnels(Protocol::Packet, SECOND, SECOND).await;
    let task = async move { udp::relay(server, socket, stall, &Meter::default()).await };
    (client, target, tokio::spawn(task))
}

async fn next_packets(tunnel: &Tunnel, framer: &mut Framer, count: usize) -> Vec<Bytes> {
    let mut found = Vec::new();
    while found.len() < count {
        let chunk = soon(tunnel.read()).await.unwrap().expect("会话提前结束");
        found.extend(payloads(framer.accept(chunk).unwrap()));
    }
    found
}

#[tokio::test]
async fn datagrams_keep_their_boundaries_in_both_families() {
    for address in ["127.0.0.1", "::1"] {
        let (client, target, task) = session(address, SECOND).await;
        let sizes = [0, 1, 1200, 16_384, 32_000, 65_507];
        for (index, size) in sizes.into_iter().enumerate() {
            let payload = pattern(size, index as u32);
            // 拆开长度前缀，确认不依赖到达方式。
            let wire = framed(&payload);
            client.write(Bytes::copy_from_slice(&wire[..1])).await.unwrap();
            client.write(Bytes::copy_from_slice(&wire[1..])).await.unwrap();
            let mut buffer = vec![0; 65_535];
            let (length, peer) = soon(target.recv_from(&mut buffer)).await.unwrap();
            assert_eq!(buffer[..length], payload);
            target.send_to(&buffer[..length], peer).await.unwrap();
            assert_eq!(next_packets(&client, &mut Framer::udp(), 1).await, [payload]);
        }
        // UDP 没有半关闭：发送完就结束，不再等待回包。
        client.finish();
        assert_eq!(soon(collect(&client)).await.unwrap(), b"");
        assert_eq!(soon(task).await.unwrap(), Ok(()));
    }
}

#[tokio::test]
async fn an_unreachable_target_ends_the_session() {
    let (client, target, task) = session("127.0.0.1", SECOND).await;
    drop(target);
    client.write(framed(b"anyone?")).await.unwrap();
    assert_eq!(soon(task).await.unwrap().unwrap_err().code(), "ECONNREFUSED");
    assert_eq!(soon(client.failed()).await.code(), "ERR_PACKET_CANCELLED");
}

#[tokio::test]
async fn invalid_streams_never_reach_the_target() {
    for wire in [vec![0xff, 0xff], framed(&vec![0; 65_508]), [framed(b"ok"), vec![0, 9, 1]].concat()] {
        let (client, target, task) = session("127.0.0.1", SECOND).await;
        client.write(wire).await.unwrap();
        client.finish();
        assert_eq!(soon(task).await.unwrap().unwrap_err().code(), "ERR_PACKET_PROTOCOL");
        // 截断之前的完整报文可以送达，残缺部分不能。
        let mut buffer = [0; 16];
        while let Ok(length) = target.try_recv(&mut buffer) {
            assert_eq!(&buffer[..length], b"ok");
        }
    }
}

/// 一次到达的回包多于发送队列。隧道本身畅通时，不能因为发送任务还没轮到就丢弃。
#[tokio::test]
async fn a_burst_is_kept_while_the_tunnel_flows() {
    let (client, target, task) = session("127.0.0.1", SECOND).await;
    client.write(framed(b"hello")).await.unwrap();
    let (_, peer) = soon(target.recv_from(&mut [0; 16])).await.unwrap();
    // 中途不让出线程，全部留在系统的接收缓冲里。
    let burst: Vec<_> = (0..80).map(|index| pattern(1_200, index)).collect();
    for datagram in &burst {
        target.try_send_to(datagram, peer).unwrap();
    }
    assert_eq!(next_packets(&client, &mut Framer::udp(), burst.len()).await, burst);
    client.finish();
    assert_eq!(soon(task).await.unwrap(), Ok(()));
}

#[tokio::test]
async fn downstream_pressure_drops_whole_datagrams() {
    let (client, target, task) = session("127.0.0.1", PATIENCE).await;
    client.write(framed(b"hello")).await.unwrap();
    let mut buffer = [0; 16];
    let (_, peer) = soon(target.recv_from(&mut buffer)).await.unwrap();
    // 客户端不读，回包很快填满一路缓冲。
    for index in 0..20_000_u32 {
        let mut datagram = vec![0; 1_200];
        datagram[..4].copy_from_slice(&index.to_be_bytes());
        target.send_to(&datagram, peer).await.unwrap();
        if index % 64 == 0 {
            tokio::task::yield_now().await;
        }
    }
    let mut framer = Framer::udp();
    let mut received = Vec::new();
    while let Ok(chunk) = tokio::time::timeout(Duration::from_millis(200), client.read()).await {
        for datagram in payloads(framer.accept(chunk.unwrap().unwrap()).unwrap()) {
            assert_eq!(datagram.len(), 1_200);
            received.push(u32::from_be_bytes(datagram[..4].try_into().unwrap()));
        }
    }
    assert!(received.len() < 20_000 && received.is_sorted(), "应丢弃而不是无限累积");
    // 恢复后继续可用。
    target.send_to(b"again", peer).await.unwrap();
    assert_eq!(next_packets(&client, &mut framer, 1).await, ["again"]);
    client.finish();
    assert_eq!(soon(task).await.unwrap(), Ok(()));
}

/// 最后一个下行包不一定填满应用队列，此时设备还没有发 END。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn one_blocked_reply_is_bounded_without_another_datagram() {
    let target = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    socket.connect(target.local_addr().unwrap()).await.unwrap();
    let (tls, mut peer) = narrow(Protocol::Packet).await;
    let lifetime = wataru_tunnel::link::Lifetime { own: PATIENCE, peer: PATIENCE };
    let wire = Tunnel::start(tls, &[], wataru_tunnel::link::Framing::Frames, lifetime).unwrap();
    let address = socket.local_addr().unwrap();
    let task =
        tokio::spawn(async move { udp::relay(wire, socket, Duration::from_millis(250), &Meter::default()).await });
    target.send_to(&[1; 60_000], address).await.unwrap();
    soon(peer.read_exact(&mut [0])).await.unwrap();
    let fault = tokio::time::timeout(4 * SECOND, task).await.unwrap().unwrap().unwrap_err();
    assert_eq!(fault.to_string(), "UDP 回包排空超时");
}

#[tokio::test]
async fn a_blocked_downstream_is_bounded() {
    let (client, target, task) = session("127.0.0.1", Duration::from_millis(100)).await;
    client.write(framed(b"hello")).await.unwrap();
    let (_, peer) = soon(target.recv_from(&mut [0; 16])).await.unwrap();
    while !task.is_finished() {
        let _ = target.send_to(&[0; 32_000], peer).await;
        tokio::task::yield_now().await;
    }
    assert_eq!(soon(task).await.unwrap().unwrap_err().to_string(), "UDP 回包排空超时");
}

#[tokio::test]
async fn end_bounds_pending_replies_even_while_the_client_keeps_sending_heartbeats() {
    let target = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    socket.connect(target.local_addr().unwrap()).await.unwrap();
    let (wire, mut peer) = against_raw(Protocol::Packet, PATIENCE).await;
    wire.monitor();
    // 排满下行队列再送 END。本地写入已结束，但驱动要先发完排队的回包，才能发出自己的 END。
    let reply = Bytes::from(framed(&[7; 60_000]));
    soon(async {
        while let Ok(result) = tokio::time::timeout(Duration::from_millis(100), wire.write(reply.clone())).await {
            result.unwrap();
        }
    })
    .await;
    peer.write_all(&END_FRAME).await.unwrap();
    peer.flush().await.unwrap();
    soon(wire.ended()).await;
    let beating = tokio::spawn(async move {
        while peer.write_all(&HEARTBEAT_FRAME).await.is_ok() && peer.flush().await.is_ok() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    let result = soon(udp::relay(wire, socket, Duration::from_millis(200), &Meter::default())).await;
    assert_eq!(result.unwrap_err().to_string(), "等待数据报会话结束超时");
    soon(beating).await.unwrap();
}

#[tokio::test]
async fn udp_uses_the_unfiltered_first_address_even_after_tcp_cached_another_family() {
    let target = UdpSocket::bind("[::1]:0").await.unwrap();
    let address = target.local_addr().unwrap();
    let endpoint = Target::new("loop.test", address.port());
    let (asked, queries) = mpsc::channel();
    let resolver = Resolver::with_lookup(Duration::from_secs(60), move |_, configured| {
        asked.send(configured).unwrap();
        // 模拟只有回环配置了 IPv6 的主机：AI_ADDRCONFIG 会删掉可用的 ::1。
        let v4 = "127.0.0.1:0".parse().unwrap();
        Ok(if configured { vec![v4] } else { vec!["[::1]:0".parse().unwrap(), v4] })
    });
    let signal = Abort::new();
    for _ in 0..2 {
        let tcp = resolver.resolve(&endpoint.host, &signal, Tick::now() + PATIENCE).await.unwrap();
        assert!(tcp[0].is_ipv4());
        let socket = udp::connect(&endpoint, &resolver, &signal, Tick::now() + PATIENCE).await.unwrap();
        assert_eq!(socket.peer_addr().unwrap(), address);
    }
    assert_eq!(queries.try_iter().collect::<Vec<_>>(), [true, false]);
}

#[tokio::test]
async fn cancelling_a_lookup_opens_no_socket() {
    let resolver = Resolver::with_lookup(Duration::ZERO, |_, _| {
        std::thread::sleep(Duration::from_millis(100));
        Ok(vec!["127.0.0.1:0".parse().unwrap()])
    });
    let target = Target::new("slow.test", 9);
    for (reason, code, message) in [
        (Fault::timed_out("期限"), "ERR_TARGET_DNS", "UDP 目标解析超时"),
        (Fault::aborted("离开"), "ABORT_ERR", "离开"),
    ] {
        let signal = Abort::new();
        let deadline = Tick::now() + PATIENCE;
        let (result, ()) = tokio::join!(udp::connect(&target, &resolver, &signal, deadline), async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            signal.abort(reason);
        });
        let fault = result.unwrap_err();
        assert_eq!((fault.code(), fault.to_string()), (code, message.into()));
    }
}

#[tokio::test(start_paused = true)]
async fn a_udp_answer_at_expiry_does_not_bind_a_socket() {
    struct Late;
    impl UdpLookup for Late {
        async fn resolve_udp(&self, _: &str, _: &Abort, _: Tick) -> Result<Addresses> {
            wataru_base::clock::sleep(SECOND).await;
            Ok(vec!["127.0.0.1:0".parse().unwrap()])
        }
    }
    let target = Target::new("late.test", 9);
    let deadline = Tick::now() + SECOND;
    let result = within(SECOND, udp::connect(&target, &Late, &Abort::new(), deadline)).await.unwrap();
    assert_eq!(result.unwrap_err().code(), "ERR_TARGET_DNS");
}
