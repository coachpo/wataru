//! 本机报文流与出口会话之间的转发。

mod support;

use bytes::Bytes;
use std::{
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};
use support::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use wataru_base::{Result, Target};
use wataru_tunnel::{
    Protocol, TlsStream, Tunnel,
    frame::HEARTBEAT_FRAME,
    link::{Framing, Lifetime},
    meter::{Meter, Phase},
    packet::{Request, relay},
};

struct Session {
    extension: TlsStream,
    exit: Tunnel,
    meter: Arc<Meter>,
    task: tokio::task::JoinHandle<Result<()>>,
}

async fn session(request: Request, mtu: u16, stall: Duration) -> Session {
    let (far, exit) = tunnels(Protocol::Packet, SECOND, SECOND).await;
    exit.monitor();
    let (extension, meter, task) = forward(far, request, mtu, stall).await;
    Session { extension, exit, meter, task }
}

/// 在 `far` 与一条新的扩展通道之间转发。
async fn forward(
    far: Tunnel,
    request: Request,
    mtu: u16,
    stall: Duration,
) -> (TlsStream, Arc<Meter>, tokio::task::JoinHandle<Result<()>>) {
    // 测试直接创建隧道，代替 open_packet 完成交接。
    far.monitor();
    let (extension, local) = channel(Protocol::Bridge).await;
    let near = Tunnel::start(local, &[], Framing::Raw, Lifetime { own: SECOND, peer: SECOND }).unwrap();
    let meter = Arc::new(Meter::default());
    meter.start();
    let counted = meter.clone();
    let task = tokio::spawn(async move { relay(far, near, &request, mtu, stall, &counted).await });
    (extension, meter, task)
}

fn udp() -> Request {
    Request::Udp(Target::new("a.test", 1))
}

fn framed(payload: &[u8]) -> Vec<u8> {
    [&(payload.len() as u16).to_be_bytes()[..], payload].concat()
}

#[tokio::test]
async fn only_payloads_are_counted_and_either_end_finishes_the_session() {
    for exit_first in [false, true] {
        let Session { mut extension, exit, meter, task } = session(udp(), 0, SECOND).await;
        extension.write_all(&[framed(b"abc"), framed(b"")].concat()).await.unwrap();
        extension.flush().await.unwrap();
        let mut seen = Vec::new();
        while seen.len() < 7 {
            seen.extend_from_slice(&soon(exit.read()).await.unwrap().unwrap());
        }
        assert_eq!(seen, [framed(b"abc"), framed(b"")].concat());
        exit.write(framed(b"reply")).await.unwrap();
        extension.read_exact(&mut [0; 7]).await.unwrap();
        assert_eq!(meter.phase(), Phase::Forwarding);
        if exit_first {
            exit.finish();
            assert_eq!(soon(read_all(&mut extension)).await, (vec![], true));
            extension.shutdown().await.unwrap();
            assert_eq!(soon(collect(&exit)).await.unwrap(), b"");
        } else {
            extension.shutdown().await.unwrap();
            assert_eq!(soon(collect(&exit)).await.unwrap(), b"");
            exit.finish();
            assert_eq!(soon(read_all(&mut extension)).await, (vec![], true));
        }
        assert_eq!(soon(task).await.unwrap(), Ok(()));
        assert_eq!((meter.up(), meter.down(), meter.phase()), (3, 5, Phase::Draining));
    }
}

#[tokio::test]
async fn invalid_or_partial_packets_never_reach_the_interface() {
    let mut packet = vec![0; 40];
    packet[0] = 0x45;
    packet[3] = 41;
    for (wire, ends) in [(framed(&packet), false), (vec![0, 40, 0x45], true), (framed(&[0x45; 1300]), false)] {
        let Session { mut extension, exit, task, .. } = session(Request::Ip { mtu: 1280 }, 1280, SECOND).await;
        exit.write(wire).await.unwrap();
        if ends {
            exit.finish();
        }
        assert_eq!(soon(task).await.unwrap().unwrap_err().code(), "ERR_PACKET_PROTOCOL");
        assert_eq!(soon(read_all(&mut extension)).await, (vec![], false));
    }
}

#[tokio::test]
async fn a_lost_extension_cancels_the_exit_session() {
    let Session { extension, exit, task, .. } = session(udp(), 0, SECOND).await;
    let (tcp, _) = extension.get_ref();
    socket2::SockRef::from(tcp.tcp()).set_linger(Some(Duration::ZERO)).unwrap();
    drop(extension);
    assert!(soon(task).await.unwrap().is_err());
    assert_eq!(soon(exit.failed()).await.code(), "ERR_PACKET_CANCELLED");
}

#[tokio::test]
async fn an_already_failed_exit_still_waits_for_the_extension_to_be_released() {
    let (far, mut exit) = against_raw(Protocol::Packet, SECOND).await;
    let (local, _extension) = channel(Protocol::Bridge).await;
    let near = Tunnel::start(local, &[], Framing::Raw, Lifetime { own: SECOND, peer: SECOND }).unwrap();
    let observed = near.observer();
    exit.write_all(&[0xff, 0, 0]).await.unwrap();
    exit.flush().await.unwrap();
    let failure = soon(far.closed()).await.unwrap_err();
    let outcome = relay(far, near, &udp(), 0, SECOND, &Meter::default()).await;
    assert_eq!(outcome, Err(failure));
    assert!(observed.is_closed(), "扩展仍占用本机桥名额");
}

/// 出口已经结束，但不再接收上行。不能无限等待最后一批数据后面的 END。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_exit_ending_first_bounds_the_remaining_upload() {
    let (tls, mut peer) = narrow(Protocol::Packet).await;
    let lifetime = Lifetime { own: PATIENCE, peer: PATIENCE };
    let sink = Tunnel::start(tls, &[], Framing::Frames, lifetime).unwrap();
    sink.write(framed(&[7; 60_000]).repeat(3)).await.unwrap();
    peer.write_all(&wataru_tunnel::frame::END_FRAME).await.unwrap();
    peer.flush().await.unwrap();
    soon(sink.ended()).await;
    let (mut extension, _, task) = forward(sink, udp(), 0, Duration::from_millis(150)).await;
    extension.shutdown().await.unwrap();
    let result = tokio::time::timeout(5 * SECOND, task).await.unwrap().unwrap();
    assert_eq!(result.unwrap_err().code(), "ETIMEDOUT");
}

/// IP 没有 UDP 的应用空闲期限。有限的回包突发后即使一直有心跳，也要发现扩展已经停读。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_finite_ip_burst_to_a_stopped_extension_releases_the_exit() {
    let (far, exit) = tunnels(Protocol::Packet, SECOND, SECOND).await;
    far.monitor();
    exit.monitor();
    let (tls, extension) = narrow(Protocol::Bridge).await;
    let near = Tunnel::start(tls, &[], Framing::Raw, Lifetime { own: SECOND, peer: SECOND }).unwrap();
    let meter = Meter::default();
    meter.start();
    let mut packet = vec![0; 1280];
    packet[0] = 0x45;
    packet[2..4].copy_from_slice(&1280u16.to_be_bytes());
    exit.write(framed(&packet).repeat(40)).await.unwrap();
    let stall = Duration::from_millis(500);
    let forward = relay(far, near, &Request::Ip { mtu: 1280 }, 1280, stall, &meter);
    let error = tokio::time::timeout(4 * SECOND, forward).await.unwrap().unwrap_err();
    assert_eq!(error.code(), "ETIMEDOUT");
    assert_eq!(meter.down(), 40 * 1280);
    assert_eq!(soon(exit.closed()).await.unwrap_err().code(), "ERR_PACKET_CANCELLED");
    drop(extension);
}

/// 对端的心跳不能代替它的 END，也不能代替消费进度。
#[tokio::test]
async fn heartbeats_do_not_extend_a_finished_or_blocked_session() {
    let stall = Duration::from_millis(400);
    let (far, mut peer) = against_raw(Protocol::Packet, SECOND).await;
    let (mut extension, _, task) = forward(far, udp(), 0, stall).await;
    let beats = Arc::new(AtomicU32::new(0));
    let sent = beats.clone();
    let beating = tokio::spawn(async move {
        while peer.write_all(&HEARTBEAT_FRAME).await.is_ok() && peer.flush().await.is_ok() {
            sent.fetch_add(1, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    extension.shutdown().await.unwrap();
    let before = beats.load(Ordering::Relaxed);
    assert_eq!(soon(task).await.unwrap().unwrap_err().to_string(), "等待数据报会话结束超时");
    assert!(beats.load(Ordering::Relaxed) > before + 2, "等待期间应当一直有心跳");
    soon(beating).await.unwrap();

    let Session { extension, exit, task, .. } = session(udp(), 0, stall).await;
    let body = Bytes::from(framed(&[7; 60_000]));
    soon(async { while exit.write(body.clone()).await.is_ok() {} }).await;
    assert_eq!(soon(task).await.unwrap().unwrap_err().to_string(), "数据报排空超时");
    drop(extension);
}
