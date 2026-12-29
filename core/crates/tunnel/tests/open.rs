//! 建链结果的归类。对端是逐字节控制的出口。

mod support;

use std::{
    pin::pin,
    sync::{Arc, Mutex},
    task::{Context, Wake},
    time::Duration,
};
use support::*;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::Notify,
    task::JoinHandle,
};
use wataru_base::{Abort, Fault, Target, clock::within, resolve::Resolver};
use wataru_tls::{ClientTls, ServerTls, TlsStream, Trust};
use wataru_tunnel::{
    Protocol,
    frame::{CANCEL_FRAME, END_FRAME, HEARTBEAT_FRAME, data_header},
    open::{Exit, Identity, open_packet, open_tcp, stage},
    packet::Request,
};

const FIXTURES: &str = "../../test/fixtures";

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!("{FIXTURES}/{name}")).unwrap()
}

async fn listener() -> (Exit, TcpListener) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let identity = Identity {
        name: "localhost".into(),
        tls: ClientTls::new(&Trust::from_pem(&fixture("tls-ca.pem"))),
        token: token(3),
    };
    let server = Target::new(address.ip().to_string(), address.port());
    let resolver = Resolver::new(Duration::ZERO);
    let heartbeat = Duration::from_secs(5);
    (Exit { server, identity, resolver, avoid: None, connect: PATIENCE, heartbeat, stall: PATIENCE }, listener)
}

#[tokio::test]
async fn zero_port_is_rejected_before_dialing() {
    let (exit, listener) = listener().await;
    let target = Target::new("a.test", 0);
    let signal = Abort::new();
    let watch = |stage| panic!("端口为 0 不应开始建链：{stage}");
    let tcp = open_tcp(&exit, &target, &signal, &watch).await.err().unwrap();
    let udp = open_packet(&exit, &Request::Udp(target), &signal, &watch).await.err().unwrap();
    assert_eq!(listener.into_std().unwrap().accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    assert_eq!(tcp, Fault::plain("目标端口为 0").at(stage::OPEN));
    assert_eq!(udp, tcp);
}

#[derive(Default)]
struct Woken(Notify);

impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.notify_one();
    }
}

/// AUTH 应答已经到达，但入口直到期限之后才恢复轮询。读到成功不等于还可以发出 OPEN。
#[tokio::test]
async fn a_late_auth_reply_cannot_submit_an_open() {
    let target = Target::new("a.test", 53);
    let packets = [Request::Udp(target.clone()), Request::Ip { mtu: 1280 }, Request::Probe];
    for request in packets.iter().map(Some).chain([None]) {
        let tls = ServerTls::new(&fixture("tls-server.pem"), &fixture("tls-server-key.pem")).unwrap();
        let (exit, listener) = listener().await;
        let signal = Abort::new();
        let stages = Mutex::new(Vec::new());
        let observe = |stage| stages.lock().unwrap().push(stage);
        let (mut peer, result) = {
            let opening = async {
                match request {
                    None => open_tcp(&exit, &target, &signal, &observe).await,
                    Some(request) => open_packet(&exit, request, &signal, &observe).await.map(|p| p.0),
                }
            };
            let mut opening = pin!(within(exit.connect, opening));
            let auth = async {
                let (mut peer, _) = tls.accept(listener.accept().await.unwrap().0).await.unwrap();
                peer.read_exact(&mut [0; 37]).await.unwrap();
                peer
            };
            let mut peer = tokio::select! {
                peer = auth => peer,
                _ = &mut opening => panic!("尚未通过认证"),
            };
            // 入口此时只等 AUTH 应答，被唤醒就说明应答已经送达。之后到推进时钟为止不再轮询它。
            let arrived = Arc::new(Woken::default());
            assert!(opening.as_mut().poll(&mut Context::from_waker(&arrived.clone().into())).is_pending());
            peer.write_all(&[0, 0, 0, 0x75, 0x30]).await.unwrap();
            peer.flush().await.unwrap();
            soon(arrived.0.notified()).await;
            tokio::time::pause();
            tokio::time::advance(exit.connect).await;
            tokio::time::resume();
            (peer, opening.await)
        };
        assert_eq!(*stages.lock().unwrap(), [stage::CONNECT, stage::AUTH, stage::OPEN]);
        let (frames, clean) = soon(read_all(&mut peer)).await;
        let expected: &[u8] = if request.is_some() { &CANCEL_FRAME } else { &[] };
        assert_eq!(frames, expected, "{request:?}");
        assert_eq!(clean, request.is_none());
        assert_eq!(result.unwrap().err().unwrap().code(), "ETIMEDOUT");
    }
}

/// 应答之后的行为。
#[derive(Clone, Copy, PartialEq)]
enum Then {
    /// 立即关闭 TLS，不等客户端的 END。
    Close,
    /// 保持连接，避免后续 TLS EOF 掩盖帧错误。
    Wait,
    /// 不断发送心跳，始终不结束。
    Beat,
    /// 不发任何数据，等待客户端的 CANCEL。
    WaitForCancel { expect_heartbeat: bool },
}

/// 只接待一条连接的出口：认证通过后等到 OPEN，写出 `reply`。
async fn answer_open(listener: TcpListener, reply: &[u8]) -> TlsStream {
    let tls = ServerTls::new(&fixture("tls-server.pem"), &fixture("tls-server-key.pem")).unwrap();
    let (mut peer, _) = tls.accept(listener.accept().await.unwrap().0).await.unwrap();
    peer.read_exact(&mut [0; 37]).await.unwrap();
    peer.write_all(&[0, 0, 0, 0x75, 0x30]).await.unwrap();
    peer.flush().await.unwrap();
    let mut header = [0; 3];
    peer.read_exact(&mut header).await.unwrap();
    let size = u16::from_be_bytes([header[1], header[2]]);
    peer.read_exact(&mut vec![0; usize::from(size)]).await.unwrap();
    peer.write_all(reply).await.unwrap();
    peer.flush().await.unwrap();
    peer
}

async fn scripted_exit(reply: Vec<u8>, then: Then) -> (Exit, JoinHandle<()>) {
    let (exit, listener) = listener().await;
    let serving = tokio::spawn(async move {
        let mut peer = answer_open(listener, &reply).await;
        if let Then::WaitForCancel { expect_heartbeat } = then {
            let (frames, clean) = read_all(&mut peer).await;
            assert!(!clean);
            let beats = frames.strip_suffix(&CANCEL_FRAME).expect("应在 TLS 内撤销会话");
            assert!(!expect_heartbeat || !beats.is_empty(), "没有收到客户端心跳");
            assert!(beats.chunks(3).all(|frame| frame == HEARTBEAT_FRAME));
            return;
        }
        while then == Then::Beat && peer.write_all(&HEARTBEAT_FRAME).await.is_ok() && peer.flush().await.is_ok() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if then != Then::Wait {
            let _ = peer.shutdown().await;
        }
        let _ = peer.read_to_end(&mut Vec::new()).await;
    });
    (exit, serving)
}

/// 只完成协商，不启动转发。空闲的客户端也要发送心跳，并自行发现出口失联。
#[tokio::test]
async fn packet_sessions_monitor_silence_from_handover() {
    for request in [Request::Udp(Target::new("a.test", 53)), Request::Ip { mtu: 1280 }] {
        let reply = message(&[0, 3, 5, 0], &[]);
        let (mut exit, serving) = scripted_exit(reply, Then::WaitForCancel { expect_heartbeat: true }).await;
        exit.heartbeat = Duration::from_millis(300);
        let (tunnel, _) = soon(open_packet(&exit, &request, &Abort::new(), &|_| {})).await.unwrap();
        assert_eq!(soon(tunnel.closed()).await.unwrap_err().code(), "ETIMEDOUT");
        soon(serving).await.unwrap();
    }
}

/// 交接后不丢弃隧道，也不另行调用 destroy，单靠原信号就能撤销。
#[tokio::test]
async fn packet_sessions_honor_the_callers_abort_after_handover() {
    for request in [Request::Udp(Target::new("a.test", 53)), Request::Ip { mtu: 1280 }] {
        let reply = message(&[0, 3, 5, 0], &message(&[0, 1, 7], &[]));
        let (exit, serving) = scripted_exit(reply, Then::WaitForCancel { expect_heartbeat: false }).await;
        let signal = Abort::new();
        let (tunnel, _) = soon(open_packet(&exit, &request, &signal, &|_| {})).await.unwrap();
        let reason = Fault::aborted("调用方已离开");
        signal.abort(reason.clone());
        // 不交还调度权：撤销已生效，不能再交付已缓存的报文或接受新的报文、END。
        assert_eq!(tunnel.write(vec![0, 1, 8]).await, Err(reason.clone()));
        assert_eq!(tunnel.push(vec![0, 1, 9]), Err(reason.clone()));
        assert_eq!(tunnel.read().await, Err(reason.clone()));
        assert_eq!(tunnel.flush().await, Err(reason.clone()));
        tunnel.finish();
        assert_eq!(soon(tunnel.closed()).await, Err(reason));
        soon(serving).await.unwrap();
    }
}

fn message(payload: &[u8], tail: &[u8]) -> Vec<u8> {
    [&data_header(payload.len())[..], payload, tail].concat()
}

async fn tcp(reply: Vec<u8>, then: Then) -> Fault {
    let (exit, serving) = scripted_exit(reply, then).await;
    let target = Target::new("a.test", 80);
    let fault = soon(open_tcp(&exit, &target, &Abort::new(), &|_| {})).await.err().expect("不应交付隧道");
    soon(serving).await.unwrap();
    fault
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_is_reported_even_if_the_exit_closes_at_once() {
    for code in [1, 2, 5] {
        let fault = tcp(message(&[code], &END_FRAME), Then::Close).await;
        assert_eq!(
            (fault.code(), fault.status, fault.stage.as_deref()),
            ("ERR_TARGET", Some(code), Some("OPEN/RESULT"))
        );
    }
    let (exit, serving) = scripted_exit(message(&[7, 0, 0, 0], &END_FRAME), Then::Close).await;
    let request = Request::Udp(Target::new("a.test", 53));
    let fault = soon(open_packet(&exit, &request, &Abort::new(), &|_| {})).await.err().unwrap();
    assert_eq!(fault.code(), "ERR_TUNNEL_CAPABILITY");
    soon(serving).await.unwrap();
}

/// 探测只确认协商结果。附带业务数据，或只有心跳而不结束，都不能算作可用的出口。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_probe_must_end_without_any_data() {
    let answer = [0, 1, 0, 0];
    for (reply, code, limit) in [
        (message(&[&answer[..], &[0xab]].concat(), &END_FRAME), "ERR_PACKET_PROTOCOL", PATIENCE),
        (message(&answer, &[]), "ETIMEDOUT", Duration::from_secs(2)),
    ] {
        let (mut exit, serving) = scripted_exit(reply, Then::Beat).await;
        exit.connect = limit;
        let fault = soon(open_packet(&exit, &Request::Probe, &Abort::new(), &|_| {})).await.err().unwrap();
        assert_eq!((fault.code(), fault.stage.as_deref()), (code, Some("OPEN/RESULT")), "{fault}");
        soon(serving).await.unwrap();
    }
}

/// 双向 END 后出口仍保持写侧打开。收到客户端 close_notify 不代表客户端已释放 TLS。
#[tokio::test]
async fn a_probe_releases_its_driver_when_the_tls_wait_ends() {
    #[derive(Debug)]
    enum Stop {
        Close,
        Abort,
        Deadline,
        Drop,
    }

    // 出口和建链都在测试本身轮询；这个独立运行时里唯一的后台任务是客户端的隧道驱动。
    let metrics = tokio::runtime::Handle::current().metrics();
    for stop in [Stop::Close, Stop::Abort, Stop::Deadline, Stop::Drop] {
        let (mut exit, listener) = listener().await;
        exit.heartbeat = SECOND * 90;
        let signal = Abort::new();
        let mut opening = Box::pin(open_packet(&exit, &Request::Probe, &signal, &|_| {}));
        let exchange = async {
            let mut peer = answer_open(listener, &message(&[0, 1, 0, 0], &END_FRAME)).await;
            assert_eq!(read_all(&mut peer).await, (END_FRAME.to_vec(), true));
            peer
        };
        let mut peer = tokio::select! {
            peer = exchange => peer,
            _ = &mut opening => panic!("出口还未关闭 TLS"),
        };
        assert_eq!(metrics.num_alive_tasks(), 1);
        match stop {
            Stop::Close => {
                peer.shutdown().await.unwrap();
                let (tunnel, _) = soon(opening).await.unwrap();
                assert!(tunnel.observer().is_closed());
            }
            Stop::Abort => {
                let reason = Fault::aborted("探测已让位给业务");
                signal.abort(reason.clone());
                assert_eq!(opening.await.err(), Some(reason));
            }
            Stop::Deadline => {
                tokio::time::pause();
                tokio::time::advance(exit.connect).await;
                tokio::time::resume();
                let fault = opening.await.err().unwrap();
                assert_eq!((fault.code(), fault.stage.as_deref()), ("ETIMEDOUT", Some(stage::OPEN)));
            }
            Stop::Drop => drop(opening),
        }
        // 让已唤醒的驱动运行到空闲，不推进到 TLS 自身的关闭期限。
        tokio::time::pause();
        tokio::time::sleep(SECOND).await;
        tokio::time::resume();
        assert_eq!(metrics.num_alive_tasks(), 0, "{stop:?} 后驱动仍在等待出口");
    }
}

#[tokio::test]
async fn a_delivered_packet_session_must_end_even_if_the_peer_only_sends_heartbeats() {
    let (mut exit, serving) = scripted_exit(message(&[0, 1, 0, 0], &[]), Then::Beat).await;
    exit.stall = Duration::from_millis(150);
    let request = Request::Udp(Target::new("a.test", 53));
    let (tunnel, _) = open_packet(&exit, &request, &Abort::new(), &|_| {}).await.unwrap();
    tunnel.finish();
    let result = tokio::time::timeout(SECOND * 3, tunnel.closed()).await.unwrap();
    assert_eq!(result.unwrap_err().code(), "ETIMEDOUT");
    soon(serving).await.unwrap();
}

/// 成功状态与非法字节同批到达时，隧道已经不可信，不能当成已接通。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn success_followed_by_invalid_bytes_is_not_a_connection() {
    for (tail, then, expected) in [
        (vec![9, 0, 0], Then::Close, "未知帧类型 0x9"),
        (vec![9], Then::Wait, "未知帧类型 0x9"),
        (vec![2, 1], Then::Wait, "心跳帧的载荷必须为空"),
        ([&END_FRAME[..], &data_header(1), &[1]].concat(), Then::Close, "应用 END 之后仍有数据"),
    ] {
        let fault = tcp(message(&[0], &tail), then).await;
        assert_eq!(fault, Fault::plain(expected).at("OPEN/RESULT"), "{tail:?}");
    }
}

#[tokio::test]
async fn an_invalid_cancel_prefix_prevents_packet_handover() {
    let reply = message(&[0, 1, 0, 0], &[3, 1]);
    let (exit, serving) = scripted_exit(reply, Then::WaitForCancel { expect_heartbeat: false }).await;
    let request = Request::Udp(Target::new("a.test", 53));
    let fault = soon(open_packet(&exit, &request, &Abort::new(), &|_| {})).await.err().expect("不应交付会话");
    assert_eq!(fault, Fault::plain("会话取消帧的载荷必须为空").at("OPEN/RESULT"));
    soon(serving).await.unwrap();
}

#[tokio::test]
async fn an_invalid_heartbeat_prefix_in_the_same_batch_prevents_eof() {
    let (tunnel, mut peer) = against_raw(Protocol::Tcp, PATIENCE).await;
    peer.write_all(&[&END_FRAME[..], &[2, 1]].concat()).await.unwrap();
    peer.flush().await.unwrap();
    assert_eq!(soon(tunnel.read()).await.unwrap_err().to_string(), "心跳帧的载荷必须为空");
    assert!(!tunnel.received_end());
}
