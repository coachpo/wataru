// SPDX-License-Identifier: GPL-3.0-or-later
use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet, yield_now};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use uu_mapping::{Limits, Pipe, Stats, client, host};
use uu_wire::{CHUNK, Frame, Kind, Reason};

const LIMIT: Duration = Duration::from_secs(15);

fn pair(capacity: usize) -> (Pipe, Pipe) {
    let (a, b) = mpsc::channel(capacity);
    let (c, d) = mpsc::channel(capacity);
    let quiesce = CancellationToken::new();
    (
        Pipe {
            incoming: b,
            outgoing: c,
            quiesce: quiesce.clone(),
        },
        Pipe {
            incoming: d,
            outgoing: a,
            quiesce,
        },
    )
}

async fn listener() -> Arc<TcpListener> {
    Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap())
}

async fn read_all(stream: &mut TcpStream) -> Vec<u8> {
    let mut bytes = vec![];
    stream.read_to_end(&mut bytes).await.unwrap();
    bytes
}

async fn wait_for(condition: impl Fn() -> bool) {
    timeout(LIMIT, async {
        while !condition() {
            yield_now().await;
        }
    })
    .await
    .expect("observable session state did not converge");
}

fn idle(stats: &Stats) -> bool {
    let s = stats.snapshot();
    s.connecting + s.active + s.draining == 0
}

async fn run_pair(
    links: Vec<(Arc<TcpListener>, String)>,
    targets: BTreeMap<String, SocketAddr>,
    check: impl AsyncFnOnce(&Stats, &Stats),
) {
    // 故意令两个管道只有一个槽位，各侧的接收窗口既不同也不整除分块。
    let (left, right) = pair(1);
    let a = Arc::new(Stats::default());
    let b = Arc::new(Stats::default());
    let cancel = CancellationToken::new();
    let mut limits = Limits {
        window: 12_731,
        ..Limits::default()
    };
    let client_task = tokio::spawn(client(links, left, limits, a.clone(), cancel.clone()));
    limits.window = 2_119;
    let host_task = tokio::spawn(host(targets, right, limits, b.clone(), cancel.clone()));
    timeout(LIMIT, check(&a, &b)).await.unwrap();
    wait_for(|| idle(&a) && idle(&b)).await;
    assert_eq!(a.snapshot().failed, 0);
    assert_eq!(b.snapshot().failed, 0);
    assert_eq!(a.snapshot().last_failure, None);
    assert_eq!(b.snapshot().last_failure, None);
    assert_eq!(a.snapshot().opened, b.snapshot().opened);
    assert_eq!(a.snapshot().bytes_sent, b.snapshot().bytes_received);
    assert_eq!(a.snapshot().bytes_received, b.snapshot().bytes_sent);
    cancel.cancel();
    for join in [client_task, host_task] {
        timeout(LIMIT, join).await.unwrap().unwrap().unwrap();
    }
}

#[tokio::test]
async fn asymmetric_windows_preserve_early_bytes_and_response_after_eof() {
    let origin = listener().await;
    let entry = listener().await;
    run_pair(
        vec![(entry.clone(), "fixed".into())],
        BTreeMap::from([("fixed".into(), origin.local_addr().unwrap())]),
        async |a, b| {
            let mut app = TcpStream::connect(entry.local_addr().unwrap())
                .await
                .unwrap();
            let request = payload(11, 2 * 1024 * 1024 + 103);
            let response = payload(29, 1_000_003);
            let upload = async {
                app.write_all(&request).await.unwrap();
                app.shutdown().await.unwrap();
                assert_eq!(read_all(&mut app).await, response);
            };
            let serve = async {
                let (mut socket, _) = origin.accept().await.unwrap();
                assert_eq!(read_all(&mut socket).await, request);
                socket.write_all(&response).await.unwrap();
                socket.shutdown().await.unwrap();
            };
            tokio::join!(upload, serve);
            assert_eq!(a.snapshot().bytes_sent, request.len() as u64);
            assert_eq!(b.snapshot().bytes_sent, response.len() as u64);
        },
    )
    .await;
}

fn payload(seed: u8, size: usize) -> Vec<u8> {
    (0..size)
        .map(|i| seed.wrapping_add((i % 251) as u8))
        .collect()
}

#[tokio::test]
async fn target_sends_first_and_keeps_reading_after_half_close() {
    let origin = listener().await;
    let entry = listener().await;
    run_pair(
        vec![(entry.clone(), "banner".into())],
        BTreeMap::from([("banner".into(), origin.local_addr().unwrap())]),
        async |_, _| {
            let mut app = TcpStream::connect(entry.local_addr().unwrap())
                .await
                .unwrap();
            let (mut server, _) = origin.accept().await.unwrap();
            server.write_all(b"greeting").await.unwrap();
            server.shutdown().await.unwrap();
            assert_eq!(read_all(&mut app).await, b"greeting");
            app.write_all(b"response").await.unwrap();
            app.shutdown().await.unwrap();
            assert_eq!(read_all(&mut server).await, b"response");
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_rules_and_bidirectional_data_share_one_slot_without_crossing() {
    let left = listener().await;
    let right = listener().await;
    let alpha = listener().await;
    let beta = listener().await;
    run_pair(
        vec![
            (left.clone(), "alpha".into()),
            (right.clone(), "beta".into()),
        ],
        BTreeMap::from([
            ("alpha".into(), alpha.local_addr().unwrap()),
            ("beta".into(), beta.local_addr().unwrap()),
        ]),
        async |a, _| {
            let mut tasks = JoinSet::new();
            for index in 0..32_u8 {
                let rule = index % 2;
                let entry = if rule == 0 { &left } else { &right };
                let addr = entry.local_addr().unwrap();
                tasks.spawn(async move {
                    let stream = TcpStream::connect(addr).await.unwrap();
                    let (mut rd, mut wr) = stream.into_split();
                    let client_bytes = payload(index, 128 * 1024 + 13);
                    let send = async {
                        wr.write_all(&client_bytes).await.unwrap();
                        wr.shutdown().await.unwrap();
                    };
                    let recv = async {
                        let mut reply = vec![];
                        rd.read_to_end(&mut reply).await.unwrap();
                        assert_eq!(reply, payload(index + 50, 128 * 1024 + 511));
                    };
                    tokio::join!(send, recv);
                });
            }
            for (origin, rule) in [(alpha.clone(), 0), (beta.clone(), 1)] {
                for _ in 0..16 {
                    let (mut target, _) = origin.accept().await.unwrap();
                    tasks.spawn(async move {
                        let index = target.read_u8().await.unwrap();
                        assert_eq!(index % 2, rule);
                        let (mut rd, mut wr) = target.into_split();
                        let send = async {
                            wr.write_all(&payload(index + 50, 128 * 1024 + 511))
                                .await
                                .unwrap();
                            wr.shutdown().await.unwrap();
                        };
                        let recv = async {
                            let mut bytes = vec![index];
                            rd.read_to_end(&mut bytes).await.unwrap();
                            assert_eq!(bytes, payload(index, 128 * 1024 + 13));
                        };
                        tokio::join!(send, recv);
                    });
                }
            }
            while let Some(done) = tasks.join_next().await {
                done.unwrap();
            }
            assert_eq!(a.snapshot().opened, 32);
        },
    )
    .await;
}

struct Running {
    peer: Pipe,
    stats: Arc<Stats>,
    stop: CancellationToken,
    runner: JoinHandle<io::Result<()>>,
}

impl Running {
    fn client(entry: Arc<TcpListener>, limits: Limits) -> Self {
        let (peer, pipe) = pair(1);
        let stats = Arc::new(Stats::default());
        let stop = CancellationToken::new();
        let runner = tokio::spawn(client(
            vec![(entry, "fixed".into())],
            pipe,
            limits,
            stats.clone(),
            stop.clone(),
        ));
        Self {
            peer,
            stats,
            stop,
            runner,
        }
    }

    fn host(target: SocketAddr, limits: Limits) -> Self {
        let (peer, pipe) = pair(1);
        let stats = Arc::new(Stats::default());
        let stop = CancellationToken::new();
        let runner = tokio::spawn(host(
            BTreeMap::from([("fixed".into(), target)]),
            pipe,
            limits,
            stats.clone(),
            stop.clone(),
        ));
        Self {
            peer,
            stats,
            stop,
            runner,
        }
    }

    async fn send(&self, id: u64, kind: Kind) {
        timeout(LIMIT, self.peer.outgoing.send(Frame { id, kind }))
            .await
            .unwrap()
            .unwrap();
    }

    async fn next(&mut self, id: u64) -> Kind {
        let frame = timeout(LIMIT, self.peer.incoming.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(frame.id, id);
        frame.kind
    }

    async fn app(&mut self, entry: &TcpListener, id: u64, window: u32) -> TcpStream {
        let app = TcpStream::connect(entry.local_addr().unwrap())
            .await
            .unwrap();
        assert!(matches!(self.next(id).await, Kind::Open { .. }));
        self.send(id, Kind::Ready { window }).await;
        app
    }

    async fn shutdown(self) {
        self.stop.cancel();
        timeout(LIMIT, self.runner).await.unwrap().unwrap().unwrap();
        assert!(idle(&self.stats));
    }
}

#[tokio::test]
async fn no_credit_stops_one_direction_but_not_its_reverse_or_other_streams() {
    let entry = listener().await;
    let mut cli = Running::client(entry.clone(), Limits::default());
    let mut slow = cli.app(&entry, 1, 1).await;
    slow.write_all(b"ab").await.unwrap();
    assert_eq!(cli.next(1).await, Kind::Data(b"a".as_slice().into()));
    cli.send(1, Kind::Data(b"reverse".as_slice().into())).await;
    let mut reply = [0; 7];
    timeout(LIMIT, slow.read_exact(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&reply, b"reverse");
    assert_eq!(cli.next(1).await, Kind::Credit(7));
    let mut fast = cli.app(&entry, 2, 1).await;
    fast.write_all(b"x").await.unwrap();
    assert_eq!(cli.next(2).await, Kind::Data(b"x".as_slice().into()));
    cli.send(1, Kind::Credit(1)).await;
    assert_eq!(cli.next(1).await, Kind::Data(b"b".as_slice().into()));
    cli.shutdown().await;
}

#[tokio::test]
async fn only_local_service_is_dialed_and_old_ids_never_reopen() {
    let target = listener().await;
    let mut host = Running::host(
        target.local_addr().unwrap(),
        Limits {
            max_streams: 1,
            ..Limits::default()
        },
    );
    let open = || Kind::Open {
        service: "fixed".into(),
        window: 16,
    };
    host.send(
        1,
        Kind::Open {
            service: "not-authorized".into(),
            window: 16,
        },
    )
    .await;
    assert_eq!(host.next(1).await, Kind::Reset(Reason::NotAllowed));
    host.send(2, open()).await;
    assert!(matches!(host.next(2).await, Kind::Ready { .. }));
    let (mut first, _) = timeout(LIMIT, target.accept()).await.unwrap().unwrap();
    host.send(3, open()).await;
    assert_eq!(host.next(3).await, Kind::Reset(Reason::Busy));
    host.send(2, Kind::Reset(Reason::Cancelled)).await;
    assert_reset(&mut first).await;
    host.send(2, open()).await;
    assert_eq!(host.next(2).await, Kind::Reset(Reason::Protocol));
    host.send(4, open()).await;
    assert!(matches!(host.next(4).await, Kind::Ready { .. }));
    let (mut second, _) = timeout(LIMIT, target.accept()).await.unwrap().unwrap();
    host.send(4, Kind::Data(b"y".as_slice().into())).await;
    assert_eq!(host.next(4).await, Kind::Credit(1));
    assert_eq!(
        timeout(LIMIT, second.read_u8()).await.unwrap().unwrap(),
        b'y'
    );
    host.shutdown().await;
}

async fn assert_reset(socket: &mut TcpStream) {
    let error = timeout(LIMIT, socket.read_u8()).await.unwrap().unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
}

#[tokio::test]
async fn refused_target_only_fails_its_stream() {
    // macOS 对仍被 bind 但未 listen 的 TCP 端口可能只丢弃 SYN；这里必须真的关掉监听。
    let target = listener().await;
    let addr = target.local_addr().unwrap();
    drop(target);
    let mut host = Running::host(addr, Limits::default());
    host.send(
        1,
        Kind::Open {
            service: "fixed".into(),
            window: 1,
        },
    )
    .await;
    assert_eq!(host.next(1).await, Kind::Reset(Reason::Refused));
    assert!(idle(&host.stats));
    assert_eq!(host.stats.snapshot().last_failure, Some(Reason::Refused));
    // 同会话、同地址恢复后仅接受新流。
    let restored = TcpListener::bind(addr).await.unwrap();
    host.send(
        2,
        Kind::Open {
            service: "fixed".into(),
            window: 1,
        },
    )
    .await;
    assert!(matches!(host.next(2).await, Kind::Ready { .. }));
    let (_socket, _) = timeout(LIMIT, restored.accept()).await.unwrap().unwrap();
    assert_eq!(host.stats.snapshot().last_failure, Some(Reason::Refused));
    assert_eq!(host.stats.snapshot().opened, 1);
    host.shutdown().await;
}

#[tokio::test]
async fn malformed_credit_and_unacknowledged_tail_are_not_silent_successes() {
    let entry = listener().await;
    let mut cli = Running::client(
        entry.clone(),
        Limits {
            window: 8,
            ..Limits::default()
        },
    );
    for (index, bad) in [
        Kind::Credit(1),
        Kind::Data(b"123456789".as_slice().into()),
        Kind::FinAck,
    ]
    .into_iter()
    .enumerate()
    {
        let id = (index + 1) as u64;
        let mut active = cli.app(&entry, id, 1).await;
        cli.send(id, bad).await;
        assert_eq!(cli.next(id).await, Kind::Reset(Reason::Protocol));
        assert_reset(&mut active).await;
    }
    let mut app = cli.app(&entry, 4, CHUNK as u32).await;
    app.write_all(b"x").await.unwrap();
    app.shutdown().await.unwrap();
    assert_eq!(cli.next(4).await, Kind::Data(b"x".as_slice().into()));
    assert_eq!(cli.next(4).await, Kind::Fin);
    cli.send(4, Kind::FinAck).await;
    assert_eq!(cli.next(4).await, Kind::Reset(Reason::Protocol));
    assert_reset(&mut app).await;
    assert_eq!(cli.stats.snapshot().failed, 4);
    assert_eq!(cli.stats.snapshot().last_failure, Some(Reason::Protocol));
    cli.shutdown().await;
}

#[tokio::test]
async fn dropping_a_transport_aborts_its_flows_and_does_not_replay_on_new_session() {
    let entry = listener().await;
    let mut cli = Running::client(entry.clone(), Limits::default());
    let mut app = cli.app(&entry, 1, 1).await;
    app.write_all(b"stale").await.unwrap();
    assert_eq!(cli.next(1).await, Kind::Data(b"s".as_slice().into()));
    drop(cli.peer.outgoing);
    let err = timeout(LIMIT, cli.runner)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    assert_reset(&mut app).await;
    assert!(idle(&cli.stats));
    assert_eq!(cli.stats.snapshot().last_failure, Some(Reason::Cancelled));
    let mut fresh = Running::client(entry.clone(), Limits::default());
    let mut second = fresh.app(&entry, 1, 1).await;
    second.write_all(b"n").await.unwrap();
    assert_eq!(fresh.next(1).await, Kind::Data(b"n".as_slice().into()));
    fresh.shutdown().await;
}

#[tokio::test]
async fn no_credit_expires_even_while_reverse_traffic_advances() {
    let entry = listener().await;
    let mut cli = Running::client(entry.clone(), Limits::default());
    let mut app = cli.app(&entry, 1, 1).await;
    app.write_all(b"xx").await.unwrap();
    assert_eq!(cli.next(1).await, Kind::Data(b"x".as_slice().into()));
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(200)).await;
    cli.send(1, Kind::Data(b"y".as_slice().into())).await;
    assert_eq!(cli.next(1).await, Kind::Credit(1));
    tokio::time::advance(Duration::from_secs(101)).await;
    assert_eq!(cli.next(1).await, Kind::Reset(Reason::Timeout));
    cli.shutdown().await;
}

#[tokio::test]
async fn open_deadline_drops_early_data_and_late_ready() {
    let entry = listener().await;
    let mut cli = Running::client(entry.clone(), Limits::default());
    let mut app = TcpStream::connect(entry.local_addr().unwrap())
        .await
        .unwrap();
    app.write_all(b"early").await.unwrap();
    assert!(matches!(cli.next(1).await, Kind::Open { .. }));
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(13)).await;
    assert_eq!(cli.next(1).await, Kind::Reset(Reason::Timeout));
    cli.send(1, Kind::Ready { window: 8 }).await;
    tokio::time::resume();
    assert_reset(&mut app).await;
    let _next = cli.app(&entry, 2, 1).await;
    assert_eq!(cli.stats.snapshot().failed, 1);
    cli.shutdown().await;
}

#[tokio::test]
async fn full_pipe_preserves_credit_and_fin_ack_and_never_sends_after_fin() {
    let entry = listener().await;
    let mut cli = Running::client(entry.clone(), Limits::default());
    let mut app = cli.app(&entry, 1, 4).await;
    app.write_all(b"a").await.unwrap();
    wait_for(|| cli.stats.snapshot().bytes_sent == 1).await;
    // 一个 DATA 已占满管道；在读取第一个 DATA 前先让对端发来完整的尾部。
    cli.send(1, Kind::Data(b"tail".as_slice().into())).await;
    cli.send(1, Kind::Fin).await;
    assert_eq!(timeout(LIMIT, read_all(&mut app)).await.unwrap(), b"tail");
    assert_eq!(cli.next(1).await, Kind::Data(b"a".as_slice().into()));
    assert_eq!(cli.next(1).await, Kind::Credit(4));
    assert_eq!(cli.next(1).await, Kind::FinAck);
    assert_eq!(cli.stats.snapshot().draining, 1);
    app.shutdown().await.unwrap();
    assert_eq!(cli.next(1).await, Kind::Fin);
    cli.send(1, Kind::Credit(1)).await;
    cli.send(1, Kind::FinAck).await;
    wait_for(|| idle(&cli.stats)).await;
    assert_eq!(cli.stats.snapshot().failed, 0);
    cli.shutdown().await;
}

#[tokio::test]
async fn a_full_pipe_must_fail_the_session_if_reset_cannot_be_sent() {
    let entry = listener().await;
    let mut cli = Running::client(entry.clone(), Limits::default());
    let mut app = cli.app(&entry, 1, 2).await;
    app.write_all(b"x").await.unwrap();
    wait_for(|| cli.stats.snapshot().bytes_sent == 1).await;
    cli.send(1, Kind::Credit(3)).await;
    assert_reset(&mut app).await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(301)).await;
    let error = timeout(LIMIT, cli.runner)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(cli.stats.snapshot().failed, 1);
    assert!(idle(&cli.stats));
}

#[tokio::test]
async fn pending_reset_releases_the_limit_and_ignores_late_frames() {
    let entry = listener().await;
    let mut cli = Running::client(
        entry.clone(),
        Limits {
            max_streams: 1,
            ..Limits::default()
        },
    );
    let mut app = TcpStream::connect(entry.local_addr().unwrap())
        .await
        .unwrap();
    assert!(matches!(cli.next(1).await, Kind::Open { .. }));
    let mut excess = TcpStream::connect(entry.local_addr().unwrap())
        .await
        .unwrap();
    assert_reset(&mut excess).await;
    socket2::SockRef::from(&app)
        .set_linger(Some(Duration::ZERO))
        .unwrap();
    drop(app);
    assert_eq!(cli.next(1).await, Kind::Reset(Reason::Cancelled));
    cli.send(1, Kind::Ready { window: 4 }).await;
    cli.send(1, Kind::Data(b"old".as_slice().into())).await;
    app = cli.app(&entry, 2, 1).await;
    app.write_all(b"n").await.unwrap();
    assert_eq!(cli.next(2).await, Kind::Data(b"n".as_slice().into()));
    assert_eq!(cli.stats.snapshot().failed, 2);
    cli.shutdown().await;
}

#[tokio::test]
async fn cancellation_with_peer_pipe_closed_is_normal_stop() {
    let entry = listener().await;
    let cli = Running::client(entry.clone(), Limits::default());
    let mut app = TcpStream::connect(entry.local_addr().unwrap())
        .await
        .unwrap();
    wait_for(|| cli.stats.snapshot().connecting == 1).await;
    cli.stop.cancel();
    drop(cli.peer);
    timeout(LIMIT, cli.runner).await.unwrap().unwrap().unwrap();
    assert_reset(&mut app).await;
    assert_eq!(cli.stats.snapshot().failed, 1);
    assert!(idle(&cli.stats));
}

#[tokio::test]
async fn reset_behind_buffered_client_data_cancels_the_pending_dial_without_waiting_for_ready() {
    let entry = listener().await;
    let mut app = TcpStream::connect(entry.local_addr().unwrap())
        .await
        .unwrap();
    app.write_all(b"early").await.unwrap();
    let mut cli = Running::client(
        entry,
        Limits {
            connect_timeout: Duration::from_secs(2),
            ..Limits::default()
        },
    );
    assert!(matches!(cli.next(1).await, Kind::Open { .. }));
    socket2::SockRef::from(&app)
        .set_linger(Some(Duration::ZERO))
        .unwrap();
    drop(app);
    assert_eq!(cli.next(1).await, Kind::Reset(Reason::Cancelled));
    cli.shutdown().await;
}

#[tokio::test]
async fn reset_behind_queued_data_unblocks_a_zero_credit_sender() {
    let entry = listener().await;
    let mut cli = Running::client(entry.clone(), Limits::default());
    let mut app = cli.app(&entry, 1, 1).await;
    app.write_all(b"xy").await.unwrap();
    assert_eq!(cli.next(1).await, Kind::Data(b"x".as_slice().into()));
    socket2::SockRef::from(&app)
        .set_linger(Some(Duration::ZERO))
        .unwrap();
    drop(app);
    assert_eq!(cli.next(1).await, Kind::Reset(Reason::Io));
    cli.shutdown().await;
}

#[tokio::test]
async fn stalled_tcp_sink_does_not_block_another_stream_and_drains_before_fin_ack() {
    let entry = listener().await;
    let bytes = payload(0, 8 * 1024 * 1024);
    let limits = Limits {
        window: bytes.len() as u32,
        ..Limits::default()
    };
    let mut cli = Running::client(entry.clone(), limits);
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(64 * 1024).unwrap();
    let mut paused = socket.connect(entry.local_addr().unwrap()).await.unwrap();
    assert!(matches!(cli.next(1).await, Kind::Open { .. }));
    cli.send(1, Kind::Ready { window: 4 }).await;
    for data in bytes.chunks(CHUNK) {
        cli.send(1, Kind::Data(bytes::Bytes::copy_from_slice(data)))
            .await;
    }
    cli.send(1, Kind::Fin).await;
    wait_for(|| cli.stats.snapshot().draining == 1).await;
    let mut fast = TcpStream::connect(entry.local_addr().unwrap())
        .await
        .unwrap();
    fast.write_all(b"x").await.unwrap();
    let mut credited = 0;
    loop {
        let frame = timeout(LIMIT, cli.peer.incoming.recv())
            .await
            .unwrap()
            .unwrap();
        match (frame.id, frame.kind) {
            (1, Kind::Credit(n)) => credited += n,
            (2, Kind::Open { .. }) => cli.send(2, Kind::Ready { window: 4 }).await,
            (2, Kind::Data(data)) => {
                assert_eq!(&data[..], b"x");
                break;
            }
            other => panic!("unexpected frame while first TCP sink is paused: {other:?}"),
        }
    }
    assert!(credited < limits.window, "test must exert TCP backpressure");
    cli.send(2, Kind::Reset(Reason::Cancelled)).await;
    assert_reset(&mut fast).await;
    let read = async {
        assert_eq!(read_all(&mut paused).await, bytes);
        paused.shutdown().await.unwrap();
    };
    let confirm = async {
        let (mut finished, mut confirmed) = (false, false);
        while !finished || !confirmed {
            match cli.next(1).await {
                Kind::Credit(n) => credited += n,
                Kind::FinAck => {
                    assert_eq!(credited, limits.window);
                    confirmed = true;
                }
                Kind::Fin => {
                    cli.send(1, Kind::FinAck).await;
                    finished = true;
                }
                other => panic!("unexpected drain frame: {other:?}"),
            }
        }
    };
    timeout(LIMIT, async {
        tokio::join!(read, confirm);
    })
    .await
    .unwrap();
    wait_for(|| idle(&cli.stats)).await;
    assert_eq!(cli.stats.snapshot().failed, 1);
    cli.shutdown().await;
}

#[tokio::test]
async fn half_close_wait_tracks_credit_and_final_ack_progress() {
    let entry = listener().await;
    let mut cli = Running::client(entry.clone(), Limits::default());
    let mut app = cli.app(&entry, 1, 4).await;
    app.write_all(b"xy").await.unwrap();
    app.shutdown().await.unwrap();
    assert_eq!(cli.next(1).await, Kind::Data(b"xy".as_slice().into()));
    assert_eq!(cli.next(1).await, Kind::Fin);
    tokio::time::pause();
    for kind in [Kind::Credit(1), Kind::Credit(1), Kind::FinAck] {
        tokio::time::advance(Duration::from_secs(200)).await;
        cli.send(1, kind).await;
        wait_for(|| cli.peer.outgoing.capacity() == 1).await;
    }
    tokio::time::advance(Duration::from_secs(200)).await;
    cli.send(1, Kind::Data(b"r".as_slice().into())).await;
    assert_eq!(cli.next(1).await, Kind::Credit(1));
    tokio::time::advance(Duration::from_secs(301)).await;
    assert_eq!(cli.next(1).await, Kind::Reset(Reason::Timeout));
    cli.shutdown().await;
}

#[tokio::test]
async fn quiescing_client_releases_listener_and_drains_an_already_pending_stream() {
    let entry = listener().await;
    let addr = entry.local_addr().unwrap();
    let released = Arc::downgrade(&entry);
    let mut cli = Running::client(entry, Limits::default());
    let mut app = TcpStream::connect(addr).await.unwrap();
    assert!(matches!(cli.next(1).await, Kind::Open { .. }));
    cli.peer.quiesce.cancel();
    wait_for(|| released.upgrade().is_none()).await;
    assert!(TcpStream::connect(addr).await.is_err());

    cli.send(1, Kind::Ready { window: 10 }).await;
    app.write_all(b"kept").await.unwrap();
    app.shutdown().await.unwrap();
    assert_eq!(cli.next(1).await, Kind::Data(b"kept".as_slice().into()));
    assert_eq!(cli.next(1).await, Kind::Fin);
    cli.send(1, Kind::Credit(4)).await;
    cli.send(1, Kind::FinAck).await;
    cli.send(1, Kind::Data(b"tail".as_slice().into())).await;
    cli.send(1, Kind::Fin).await;
    assert_eq!(timeout(LIMIT, read_all(&mut app)).await.unwrap(), b"tail");
    // 单槽先放入 Credit；会话必须继续等到 FinAck 也交给管道。
    assert!(!cli.runner.is_finished());
    assert_eq!(cli.next(1).await, Kind::Credit(4));
    timeout(LIMIT, cli.runner).await.unwrap().unwrap().unwrap();
    assert_eq!(cli.peer.incoming.recv().await.unwrap().kind, Kind::FinAck);
    assert!(cli.peer.incoming.recv().await.is_none());
    assert_eq!(cli.stats.snapshot().failed, 0);
    assert!(idle(&cli.stats));
}

#[tokio::test]
async fn quiescing_host_rejects_new_opens_and_waits_for_peer_fin_ack() {
    let target = listener().await;
    let mut host = Running::host(target.local_addr().unwrap(), Limits::default());
    let open = || Kind::Open {
        service: "fixed".into(),
        window: 16,
    };
    host.send(1, open()).await;
    assert!(matches!(host.next(1).await, Kind::Ready { .. }));
    let (mut socket, _) = timeout(LIMIT, target.accept()).await.unwrap().unwrap();
    host.peer.quiesce.cancel();
    host.send(2, open()).await;
    assert_eq!(host.next(2).await, Kind::Reset(Reason::Busy));

    host.send(1, Kind::Fin).await;
    assert!(
        timeout(LIMIT, read_all(&mut socket))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(host.next(1).await, Kind::FinAck);
    socket.shutdown().await.unwrap();
    assert_eq!(host.next(1).await, Kind::Fin);
    assert!(!host.runner.is_finished());
    host.send(1, Kind::FinAck).await;
    drop(host.peer);
    timeout(LIMIT, host.runner).await.unwrap().unwrap().unwrap();
    assert!(idle(&host.stats));
    assert_eq!(host.stats.snapshot().failed, 1);
}
