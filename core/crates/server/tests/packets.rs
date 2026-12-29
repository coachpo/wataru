//! 出口的能力探测、UDP 与虚拟接口。

mod support;

use bytes::Bytes;
use std::time::Duration;
use support::*;
use tokio::net::UdpSocket;
use wataru_base::{Fault, Target};
use wataru_tunnel::{
    Tunnel,
    open::{Exit, open_packet, stage},
    packet::{Capabilities, Framer, Grant, Request, payloads},
};

async fn open(exit: &Exit, request: &Request) -> Result<(Tunnel, Grant), Fault> {
    soon(open_packet(exit, request, &signal(), &quiet)).await
}

fn udp(host: &str, port: u16) -> Request {
    Request::Udp(Target::new(host, port))
}

fn framed(packet: &[u8]) -> Vec<u8> {
    [&(packet.len() as u16).to_be_bytes()[..], packet].concat()
}

fn ipv4(length: usize) -> Vec<u8> {
    let mut packet = vec![0; length];
    packet[0] = 0x45;
    packet[2..4].copy_from_slice(&(length as u16).to_be_bytes());
    packet
}

fn ipv6(length: usize) -> Vec<u8> {
    let mut packet = vec![0; length];
    packet[0] = 0x60;
    packet[4..6].copy_from_slice(&((length - 40) as u16).to_be_bytes());
    packet
}

async fn next(tunnel: &Tunnel, framer: &mut Framer) -> Bytes {
    loop {
        let chunk = soon(tunnel.read()).await.unwrap().expect("会话提前结束");
        if let Some(packet) = payloads(framer.accept(chunk).unwrap()).next() {
            return packet;
        }
    }
}

const ECHO: &str = "printf '\\000\\000'; exec cat";

#[tokio::test]
async fn probing_reports_capabilities_without_touching_anything() {
    let helper = Helper::new(ECHO);
    for (enabled, expected) in [
        (false, Grant { capabilities: Capabilities::default(), mtu: 0 }),
        (true, Grant { capabilities: Capabilities { udp: true, ip: true }, mtu: 1400 }),
    ] {
        let exit = TestExit::start(|config| {
            if enabled {
                (config.udp, config.tun_helper, config.mtu) = (true, helper.path(), 1400);
            }
        })
        .await;
        assert_eq!(open(&exit.exit(), &Request::Probe).await.unwrap().1, expected);
        assert!(exit.names.asked().is_empty() && helper.opened().is_empty());
        exit.drained().await;
    }
}

#[tokio::test]
async fn disabled_features_are_refused_without_a_lookup() {
    let exit = TestExit::start(|_| {}).await;
    for request in [udp("target.test", 53), Request::Ip { mtu: 1280 }] {
        let fault = open(&exit.exit(), &request).await.err().unwrap();
        assert_eq!((fault.code(), fault.stage.as_deref()), ("ERR_TUNNEL_CAPABILITY", Some(stage::OPEN)));
    }
    assert!(exit.names.asked().is_empty());
    exit.drained().await;
}

#[tokio::test]
async fn udp_targets_are_resolved_at_the_exit() {
    let exit = TestExit::start(|config| config.udp = true).await;
    let site = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let (tunnel, _) = open(&exit.exit(), &udp("only-at-exit.test", site.local_addr().unwrap().port())).await.unwrap();
    tunnel.write(framed(b"question")).await.unwrap();
    let mut buffer = [0; 64];
    let (length, peer) = soon(site.recv_from(&mut buffer)).await.unwrap();
    assert_eq!(&buffer[..length], b"question");
    site.send_to(b"answer", peer).await.unwrap();
    assert_eq!(next(&tunnel, &mut Framer::udp()).await, "answer");
    assert_eq!(exit.names.asked(), ["only-at-exit.test"]);
    drop(tunnel);
    exit.drained().await;
}

#[tokio::test]
async fn udp_lookup_failures_are_not_line_failures() {
    let exit = TestExit::start(|config| {
        config.udp = true;
        config.common.connect = Duration::from_millis(60);
    })
    .await;
    let missing = open(&exit.exit(), &udp("missing.test", 53)).await.err().unwrap();
    exit.names.hold();
    let expired = open(&exit.exit(), &udp("slow.test", 53)).await.err().unwrap();
    for fault in [missing, expired] {
        assert_eq!((fault.code(), fault.stage.as_deref()), ("ERR_TARGET_DNS", Some(stage::DNS)));
    }
    exit.drained().await;
}

#[tokio::test]
async fn leaving_during_a_udp_lookup_opens_no_socket() {
    let exit = TestExit::start(|config| config.udp = true).await;
    let site = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    exit.names.hold();
    let (hop, view) = mapped(exit.address.port()).await;
    let (request, cancel) = (udp("target.test", site.local_addr().unwrap().port()), signal());
    let (opened, ()) = soon(async {
        tokio::join!(open_packet(&view, &request, &cancel, &quiet), async {
            exit.names.wait_asked().await;
            cancel.abort(Fault::aborted("离开"));
            released_without_fin(&hop, exit.drained()).await;
        })
    })
    .await;
    assert_eq!(opened.err().unwrap(), Fault::aborted("离开"));
    exit.names.answer_pending().await;
}

/// 客户端还持有隧道，映射不会传递 FIN。仅靠撤销信号释放出口的套接字或组件。
#[tokio::test]
async fn cancellation_without_fin_releases_the_udp_port_and_ip_helper() {
    let helper = Helper::new(ECHO);
    let exit = TestExit::start(|config| {
        (config.udp, config.tun_helper, config.common.max_connections) = (true, helper.path(), 1);
    })
    .await;
    let site = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let datagram = udp("127.0.0.1", site.local_addr().unwrap().port());
    for request in [datagram, Request::Ip { mtu: 1280 }] {
        let (hop, view) = mapped(exit.address.port()).await;
        let cancel = signal();
        let (tunnel, _) = soon(open_packet(&view, &request, &cancel, &quiet)).await.unwrap();
        let peer = if matches!(request, Request::Udp(_)) {
            tunnel.write(framed(b"hello")).await.unwrap();
            let mut packet = [0; 16];
            let (length, peer) = soon(site.recv_from(&mut packet)).await.unwrap();
            assert_eq!(&packet[..length], b"hello");
            assert_eq!(UdpSocket::bind(peer).await.unwrap_err().kind(), std::io::ErrorKind::AddrInUse);
            Some(peer)
        } else {
            let packet = ipv4(20);
            tunnel.write(framed(&packet)).await.unwrap();
            assert_eq!(next(&tunnel, &mut Framer::ip(1280)).await, packet);
            assert_eq!(helper.opened(), ["1280"]);
            None
        };
        assert_eq!(exit.sessions(), 1);
        let reason = Fault::aborted("撤销会话");
        cancel.abort(reason.clone());
        released_without_fin(&hop, async {
            assert_eq!(tunnel.closed().await, Err(reason));
            exit.drained().await;
            if let Some(peer) = peer {
                UdpSocket::bind(peer).await.expect("UDP 端口应当已归还");
            } else {
                helper.gone().await;
            }
        })
        .await;
    }
}

#[tokio::test]
async fn ip_sessions_negotiate_the_mtu_and_keep_packets_intact() {
    let helper = Helper::new(ECHO);
    let exit = TestExit::start(|config| {
        config.tun_helper = helper.path();
        config.mtu = 1400;
    })
    .await;
    for (requested, granted) in [(1280, 1280), (9000, 1400)] {
        let (tunnel, grant) = open(&exit.exit(), &Request::Ip { mtu: requested }).await.unwrap();
        assert_eq!(grant.mtu, granted);
        let mut framer = Framer::ip(granted);
        for packet in [ipv4(20), ipv6(40), ipv4(granted.into()), ipv6(1280)] {
            tunnel.write(framed(&packet)).await.unwrap();
            assert_eq!(next(&tunnel, &mut framer).await, packet);
        }
        // 组件排空输入并正常退出之后，出口才结束会话。
        tunnel.finish();
        assert_eq!(soon(tunnel.read()).await.unwrap(), None);
        assert_eq!(soon(tunnel.closed()).await, Ok(()));
        exit.drained().await;
        helper.gone().await;
    }
    assert_eq!(helper.opened(), ["1280", "1400"]);
}

#[tokio::test]
async fn an_unready_interface_is_never_reported_as_usable() {
    for script in ["exit 3", "printf '\\000\\001'; exec cat", "exec sleep 60"] {
        let helper = Helper::new(script);
        let exit = TestExit::start(|config| {
            config.tun_helper = helper.path();
            config.common.connect = Duration::from_millis(200);
        })
        .await;
        let fault = open(&exit.exit(), &Request::Ip { mtu: 1280 }).await.err().unwrap();
        assert_eq!((fault.code(), fault.stage.as_deref()), ("ERR_TUN_DEVICE", Some(stage::OPEN)), "{script}");
        exit.drained().await;
        helper.gone().await;
        open(&exit.exit(), &Request::Probe).await.unwrap();
    }
}

#[tokio::test]
async fn an_interface_that_fails_while_draining_is_not_a_clean_end() {
    // 第二种情况收到一个报文（含两字节长度）才退出，此时客户端还没有结束。
    for script in ["printf '\\000\\000'; cat >/dev/null; exit 4", "printf '\\000\\000'; head -c 22 >/dev/null; exit 0"]
    {
        let helper = Helper::new(script);
        let exit = TestExit::start(|config| config.tun_helper = helper.path()).await;
        let (tunnel, _) = open(&exit.exit(), &Request::Ip { mtu: 1280 }).await.unwrap();
        tunnel.write(framed(&ipv4(20))).await.unwrap();
        if script.contains("exit 4") {
            tunnel.finish();
        }
        assert_eq!(soon(tunnel.failed()).await.code(), "ERR_PACKET_CANCELLED");
        exit.drained().await;
        helper.gone().await;
    }
}

#[tokio::test]
async fn an_interface_holding_stdout_open_after_end_is_released() {
    let helper = Helper::new("printf '\\000\\000'; cat >/dev/null; exec sleep 60");
    let exit = TestExit::start(|config| {
        config.tun_helper = helper.path();
        config.common.stall = Duration::from_millis(150);
    })
    .await;
    let (tunnel, _) = open(&exit.exit(), &Request::Ip { mtu: 1280 }).await.unwrap();
    tunnel.finish();
    assert_eq!(soon(tunnel.failed()).await.code(), "ERR_PACKET_CANCELLED");
    exit.drained().await;
    helper.gone().await;
}

#[tokio::test]
async fn invalid_packets_and_lost_clients_release_the_interface() {
    let mut wrong = ipv4(40);
    wrong[3] = 41;
    for wire in [Some(framed(&wrong)), Some(framed(&ipv4(1281))), Some(vec![0, 19]), None] {
        let helper = Helper::new(ECHO);
        let exit = TestExit::start(|config| config.tun_helper = helper.path()).await;
        let (tunnel, _) = open(&exit.exit(), &Request::Ip { mtu: 1280 }).await.unwrap();
        match wire {
            Some(wire) => {
                tunnel.write(wire).await.unwrap();
                soon(tunnel.failed()).await;
            }
            None => drop(tunnel),
        }
        exit.drained().await;
        helper.gone().await;
    }
}

/// 接口被另一方占住不读时，不能让会话无限挂起。
#[tokio::test]
async fn a_blocked_interface_is_released_after_the_stall_limit() {
    let helper = Helper::new("printf '\\000\\000'; exec sleep 60");
    let exit = TestExit::start(|config| {
        config.tun_helper = helper.path();
        config.common.stall = Duration::from_millis(150);
    })
    .await;
    let (tunnel, _) = open(&exit.exit(), &Request::Ip { mtu: 1280 }).await.unwrap();
    let body = Bytes::from(framed(&ipv4(1280)).repeat(50));
    soon(async { while tunnel.write(body.clone()).await.is_ok() {} }).await;
    exit.drained().await;
    helper.gone().await;
    tokio::time::sleep(Duration::from_millis(1)).await;
}
