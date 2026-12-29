//! 本机桥在接管、排空与释放之间的边界。

#[path = "../../tests/support/reset.rs"]
mod reset;

use super::*;
use crate::metrics::Metrics;
use support::{against_raw, channel, read_all, sockets, soon};
use tokio::{
    net::UdpSocket,
    time::{Instant, advance, pause, resume},
};
use wataru_base::{
    clock::sleep,
    events::{Notice, Publisher, Subscription},
};
use wataru_config::{Configuration, Plan};
use wataru_routing::{Options, Router};
use wataru_tls::Protocol as Alpn;
use wataru_tunnel::{
    Tcp,
    frame::{CANCEL_FRAME, END_FRAME},
    packet::{Capabilities, Grant},
};

// 内存流没有底层 TCP 错误，取消只通过读取端的就绪通知表达。
impl Applicant for Provider<'_, tokio::io::DuplexStream> {
    fn connected(&self) -> bool {
        true
    }
}

#[tokio::test(start_paused = true)]
async fn an_abandoned_provider_prevents_a_ready_submission_and_success() {
    let (mut bridge, mut provider) = tokio::io::duplex(1);
    let (release, ready) = tokio::sync::oneshot::channel();
    let mut submitted = false;
    let work = async {
        ready.await.unwrap();
        submitted = true;
        Ok(())
    };
    // 等到建链已挂起，在下次轮询前同时放行扩展断开和 DNS 查询或 OPEN 的提交。
    let abandon = async {
        provider.shutdown().await.unwrap();
        release.send(()).unwrap();
    };
    let (result, ()) = tokio::join!(biased; while_connected(&mut bridge, Duration::from_secs(1), work), abandon);
    assert!(!submitted, "扩展放弃后仍然提交了请求");
    assert_eq!(result.unwrap_err().code(), "ABORT_ERR");
}

#[tokio::test(start_paused = true)]
async fn a_provider_leaving_during_the_final_poll_prevents_handover() {
    let (mut bridge, mut provider) = tokio::io::duplex(1);
    let opening = async {
        provider.shutdown().await.unwrap();
        Ok(())
    };
    let fault = while_connected(&mut bridge, Duration::ZERO, opening).await.unwrap_err();
    assert_eq!(fault.code(), "ABORT_ERR");
}

#[tokio::test]
async fn a_provider_reset_before_io_notification_still_prevents_handoff() {
    let (mut bridge, provider) = channel(Alpn::Bridge).await;
    let TlsStream::Server(stream) = provider else { panic!("应为服务端") };
    let reset = reset::reset_now(stream.into_inner().0.into_tcp(), bridge.get_ref().0.tcp());
    let opening = async {
        reset();
        Ok(())
    };
    let fault = while_connected(&mut bridge, STALL, opening).await.unwrap_err();
    assert_eq!(fault.code(), "ABORT_ERR");
}

#[tokio::test(start_paused = true)]
async fn a_ready_result_still_beats_the_deadline_unless_the_provider_sent_early_data() {
    let (mut bridge, mut provider) = tokio::io::duplex(1);
    let ready = || async { Ok(()) };
    while_connected(&mut bridge, Duration::ZERO, ready()).await.unwrap();
    provider.write_all(&[1]).await.unwrap();
    let fault = while_connected(&mut bridge, Duration::ZERO, ready()).await.unwrap_err();
    assert_eq!(fault.code(), "ABORT_ERR");
}

#[tokio::test(start_paused = true)]
async fn a_provider_that_stops_reading_the_initial_routes_releases_the_session() {
    let (mut bridge, mut provider) = tokio::io::duplex(8);
    let stall = Duration::from_secs(2);
    let sending = confirm(&mut bridge, "{\"ok\":true,\"excludedRoutes\":[]}\n", stall);
    let fault = within(stall * 2, sending).await.expect("确认写入没有期限").unwrap_err();
    assert_eq!(fault.code(), "ETIMEDOUT");
    drop(bridge);
    let mut bytes = vec![];
    provider.read_to_end(&mut bytes).await.unwrap();
    assert!(!bytes.is_empty() && !bytes.contains(&b'\n'));
}

#[tokio::test]
async fn ip_end_interrupts_a_partial_confirmation_without_sending_a_second_reply() {
    let (tunnel, mut peer) = against_raw(Alpn::Packet, LIFETIME).await;
    let (mut bridge, mut provider) = tokio::io::duplex(8);
    let fault = {
        let response = confirm(&mut bridge, "{\"ok\":true,\"excludedRoutes\":[]}\n", STALL);
        let mut sending = pin!(while_active(&tunnel, response));
        assert!(within(Duration::ZERO, &mut sending).await.is_none());
        peer.write_all(&END_FRAME).await.unwrap();
        peer.flush().await.unwrap();
        soon(tunnel.ended()).await;
        within(Duration::ZERO, sending).await.expect("仍在等扩展读取").unwrap_err()
    };
    assert_eq!(fault.code(), "ERR_TUNNEL_CLOSED");
    drop(bridge);
    let mut prefix = Vec::new();
    provider.read_to_end(&mut prefix).await.unwrap();
    assert_eq!(prefix, b"{\"ok\":tr");
    let exit = async {
        assert_eq!(read_all(&mut peer).await, (END_FRAME.to_vec(), true));
        peer.shutdown().await.unwrap();
    };
    soon(async { tokio::join!(release_pending(&tunnel, &fault), exit) }).await;
    assert!(tunnel.observer().is_closed());
}

#[tokio::test(start_paused = true)]
async fn udp_idle_expires_one_limit_after_the_last_datagram() {
    let limit = Duration::from_secs(8);
    for last in [0, 1, 1999, 5000] {
        let (meter, started) = (Meter::default(), Instant::now());
        let last = Duration::from_millis(last);
        let traffic = async {
            sleep(last).await;
            meter.add_up(1);
            std::future::pending::<()>().await;
        };
        tokio::select! {
            () = meter.idle(limit) => {}
            () = traffic => unreachable!(),
        }
        let quiet = started.elapsed() - last;
        assert_eq!(quiet, limit, "{last:?}");
    }
}

const STALL: Duration = Duration::from_secs(8);
const LIFETIME: Duration = Duration::from_secs(60);

#[tokio::test(start_paused = true)]
async fn udp_idle_expires_on_the_first_poll_after_suspension() {
    let meter = Meter::default();
    let mut waiting = pin!(meter.idle(STALL));
    assert!(within(Duration::ZERO, &mut waiting).await.is_none());
    advance(STALL * 2).await;
    within(Duration::ZERO, waiting).await.expect("唤醒后仍在等待空闲期限");
}

#[tokio::test(start_paused = true)]
async fn udp_idle_does_not_renew_a_datagram_from_before_suspension() {
    let meter = Meter::default();
    let mut waiting = pin!(meter.idle(STALL));
    assert!(within(Duration::ZERO, &mut waiting).await.is_none());
    advance(STALL / 2).await;
    meter.add_up(1);
    advance(STALL * 2).await;
    within(Duration::ZERO, waiting).await.expect("停顿前的报文在唤醒时重新计时");
}

#[tokio::test(start_paused = true)]
async fn udp_idle_tracks_empty_datagrams_in_both_directions() {
    let meter = Meter::default();
    let mut waiting = pin!(meter.idle(STALL));
    assert!(within(Duration::ZERO, &mut waiting).await.is_none());
    advance(STALL * 3 / 4).await;
    meter.add_up(0);
    advance(STALL / 2).await;
    assert!(within(Duration::ZERO, &mut waiting).await.is_none());
    meter.add_down(0);
    advance(STALL * 3 / 4).await;
    assert!(within(Duration::ZERO, &mut waiting).await.is_none());
    advance(STALL / 4).await;
    within(Duration::ZERO, waiting).await.expect("最后一个空报文后的空闲期限已到");
}

fn flow(protocol: Protocol, meter: &Arc<Meter>) -> (Flow, Arc<Metrics>, Subscription) {
    let publisher = Publisher::default();
    let events = publisher.subscribe();
    let metrics = Metrics::new(publisher, Tasks::new());
    let trace = Trace::begin(&metrics, None, &Target::new("target.test", 53), protocol);
    let flow = trace.hand_over(meter, Addresses::default());
    (flow, metrics, events)
}

async fn finished(metrics: &Metrics, mut events: Subscription, code: Option<&str>) {
    assert_eq!(metrics.sample()["activeCount"], 0);
    let mut event = async || match soon(events.next()).await {
        Some(Notice::Event(event)) => Value::from(event),
        other => panic!("没有得到事件：{other:?}"),
    };
    let opened = event().await;
    assert_eq!(opened["kind"], "tunnel.opened");
    let ended = event().await;
    assert_eq!(ended["tunnelID"], opened["tunnelID"]);
    assert_eq!(ended["kind"], if code.is_some() { "tunnel.interrupted" } else { "tunnel.closed" });
    assert_eq!(ended.get("code").and_then(Value::as_str), code);
}

fn proxy(tunnel: Tunnel) -> Datagrams {
    let grant = Grant { capabilities: Capabilities { udp: true, ip: true }, mtu: 1280 };
    Datagrams::Session { tunnel, grant }
}

fn udp() -> Request {
    Request::Udp(Target::new("target.test", 53))
}

/// 由规则判为直连的 UDP 会话。
async fn direct(target: &UdpSocket) -> (Arc<Router>, Datagrams) {
    let plan = Plan::new(Configuration::local()).unwrap();
    let router = Router::new(plan, Vec::new(), Options::default(), Arc::new(|_| {})).unwrap();
    let address = target.local_addr().unwrap();
    let destination = Destination::from(Target::new(address.ip().to_string(), address.port()));
    let (request, signal) = (Request::Udp(destination.target.clone()), Abort::new());
    let opened = router.datagrams(&request, &destination, &signal, &Silent).await.unwrap();
    assert!(matches!(opened, Datagrams::Direct { .. }));
    (router, opened)
}

struct Silent;

impl Watch for Silent {
    fn stage(&self, _: &'static str) {}
    fn path(&self, _: Path) {}
}

async fn extension() -> (Tunnel, TlsStream) {
    let (tls, provider) = channel(Alpn::Bridge).await;
    let lifetime = Lifetime { own: LIFETIME, peer: LIFETIME };
    (Tunnel::start(tls, &[], Framing::Raw, lifetime).unwrap(), provider)
}

async fn failed_confirmation() -> Result<Tunnel> {
    let (mut bridge, provider) = tokio::io::duplex(1);
    drop(provider);
    confirm(&mut bridge, ACCEPTED, STALL).await?;
    panic!("扩展已经离开")
}

#[tokio::test]
async fn failed_confirmation_resets_the_direct_tcp_target() {
    let (socket, mut target) = sockets().await;
    let channel = Channel::Tcp(Tcp::new(socket));
    let (flow, metrics, events) = flow(Protocol::Tcp, channel.meter());
    let opened = Opened { channel, flow };
    Bridge::forward_tcp(opened, failed_confirmation().await, &Target::new("target.test", 53), STALL).await;
    assert_eq!(soon(target.read(&mut [0])).await.unwrap_err().kind(), ErrorKind::ConnectionReset);
    finished(&metrics, events, Some("EPIPE")).await;
}

#[tokio::test]
async fn failed_confirmation_waits_for_the_upstream_driver() {
    for protocol in [Protocol::Tcp, Protocol::Udp, Protocol::Ip] {
        let alpn = if protocol == Protocol::Tcp { Alpn::Tcp } else { Alpn::Packet };
        let (tunnel, mut peer) = against_raw(alpn, LIFETIME).await;
        let observed = tunnel.observer();
        let meter = if protocol == Protocol::Tcp { tunnel.meter().clone() } else { Arc::default() };
        let (flow, metrics, events) = flow(protocol, &meter);
        let extension = failed_confirmation().await;
        let mut forwarding = pin!(async {
            if protocol == Protocol::Tcp {
                let opened = Opened { channel: Channel::Tunnel(tunnel), flow };
                Bridge::forward_tcp(opened, extension, &Target::new("target.test", 53), STALL).await;
            } else {
                let request = if protocol == Protocol::Udp { udp() } else { Request::Ip { mtu: 1280 } };
                Bridge::forward(proxy(tunnel), extension, &request, &meter, flow, STALL).await;
            }
        });
        // 单线程中只轮询一次，驱动尚未运行，不能提前留下结束回执。
        assert!(within(Duration::ZERO, &mut forwarding).await.is_none());
        assert_eq!(metrics.sample()["activeCount"], 1);
        soon(forwarding).await;
        assert!(observed.is_closed(), "{protocol:?} 确认失败后上游仍未释放");
        finished(&metrics, events, Some("EPIPE")).await;
        let (bytes, clean) = soon(read_all(&mut peer)).await;
        if protocol == Protocol::Tcp {
            assert!(clean && bytes.is_empty(), "提前结束 TLS，不能发送 END");
        } else {
            assert_eq!(bytes, CANCEL_FRAME);
        }
    }
}

#[tokio::test]
async fn udp_idle_waits_for_release_and_cannot_mask_an_earlier_failure() {
    enum Case {
        Failed,
        Quiet,
        Direct,
    }
    for case in [Case::Failed, Case::Quiet, Case::Direct] {
        let (near, _provider) = extension().await;
        let local = near.observer();
        let target = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (_router, straight) = direct(&target).await;
        let (opened, upstream) = if matches!(case, Case::Direct) {
            (straight, None)
        } else {
            let (far, exit) = against_raw(Alpn::Packet, LIFETIME).await;
            let remote = far.observer();
            (proxy(far), Some((remote, exit)))
        };
        let meter = Arc::default();
        let (flow, metrics, events) = flow(Protocol::Udp, &meter);
        let request = udp();
        let mut forwarding = pin!(Bridge::forward(opened, Ok(near), &request, &meter, flow, STALL));
        pause();
        assert!(within(STALL * 3 / 4, &mut forwarding).await.is_none());
        advance(STALL / 2).await;
        // 下一次轮询同时看到上游错误和空闲期限，但驱动尚无机会完成清理。
        let failure = matches!(case, Case::Failed);
        if failure {
            upstream.as_ref().unwrap().0.destroy(Fault::new("ERR_EXIT", "出口失败"));
        }
        assert!(within(Duration::ZERO, &mut forwarding).await.is_none());
        assert_eq!(metrics.sample()["activeCount"], 1);
        within(STALL, forwarding).await.expect("未释放空闲会话");
        assert!(local.is_closed());
        resume();
        if let Some((remote, mut exit)) = upstream {
            assert!(remote.is_closed());
            assert_eq!(soon(read_all(&mut exit)).await.0, CANCEL_FRAME);
        }
        finished(&metrics, events, failure.then_some("ERR_EXIT")).await;
    }
}

#[tokio::test]
async fn udp_drain_has_its_own_deadline_for_end_and_tls() {
    enum Exit {
        LateEnd,
        NoEnd,
        NoTlsClose,
    }
    for exit in [Exit::LateEnd, Exit::NoEnd, Exit::NoTlsClose] {
        let (near, mut provider) = extension().await;
        let (far, mut peer) = against_raw(Alpn::Packet, LIFETIME).await;
        let (local, remote) = (near.observer(), far.observer());
        let meter = Arc::default();
        let (flow, metrics, events) = flow(Protocol::Udp, &meter);
        let request = udp();
        let mut forwarding = pin!(Bridge::forward(proxy(far), Ok(near), &request, &meter, flow, STALL));
        pause();
        assert!(within(STALL * 3 / 4, &mut forwarding).await.is_none());
        resume();

        provider.shutdown().await.unwrap();
        let handshake = async {
            let mut end = [0; 3];
            peer.read_exact(&mut end).await.unwrap();
            assert_eq!(end, END_FRAME);
            if matches!(exit, Exit::NoTlsClose) {
                peer.write_all(&END_FRAME).await.unwrap();
                peer.flush().await.unwrap();
                assert_eq!(read_all(&mut peer).await, (vec![], true));
            }
        };
        tokio::select! {
            () = &mut forwarding => panic!("出口还未关闭 TLS"),
            () = soon(handshake) => {}
        }
        // 已跨过原空闲期限，但距扩展结束只有半个排空期。
        pause();
        assert!(within(STALL / 2, &mut forwarding).await.is_none());
        assert_eq!(metrics.sample()["activeCount"], 1);
        let code = if matches!(exit, Exit::LateEnd) {
            resume();
            peer.write_all(&END_FRAME).await.unwrap();
            peer.shutdown().await.unwrap();
            soon(forwarding).await;
            None
        } else {
            within(STALL, forwarding).await.expect("等待出口超过了排空期");
            resume();
            Some("ETIMEDOUT")
        };
        assert!(local.is_closed() && remote.is_closed());
        finished(&metrics, events, code).await;
    }
}

#[tokio::test]
async fn idle_ip_waits_for_a_network_change_without_reporting_an_interruption() {
    let (near, _provider) = extension().await;
    let (far, _exit) = against_raw(Alpn::Packet, LIFETIME).await;
    let (local, remote) = (near.observer(), far.observer());
    let meter = Arc::default();
    let (flow, metrics, events) = flow(Protocol::Ip, &meter);
    let request = Request::Ip { mtu: 1280 };
    let mut forwarding = pin!(Bridge::forward(proxy(far), Ok(near), &request, &meter, flow, STALL));
    pause();
    assert!(within(STALL * 2, &mut forwarding).await.is_none());
    assert_eq!(metrics.sample()["activeCount"], 1);
    remote.destroy(Fault::new("ERR_NETWORK_CHANGED", "网络环境已变更"));
    within(STALL, forwarding).await.expect("切网未释放 IP 会话");
    assert!(local.is_closed() && remote.is_closed());
    resume();
    finished(&metrics, events, None).await;
}
