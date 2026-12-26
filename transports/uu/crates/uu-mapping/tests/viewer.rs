//! The viewer's listener with real sockets, against host sessions or a script.
use bytes::Bytes;
use std::{
    io,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    task::JoinHandle,
    time::{Instant, sleep, timeout},
};
use tokio_util::sync::CancellationToken;
use uu_mapping::{Limits, Link, MappingFailure, Pipe, Snapshot, Stats, ViewerLimits, viewer};
use uu_wire::{Command, Frame, Key, Reason, Reply, Request, Target};

const LIMIT: Duration = Duration::from_secs(8);
const MOMENT: Duration = Duration::from_millis(100);

struct Viewer {
    address: SocketAddr,
    stats: Arc<Stats>,
    answers: Arc<Mutex<Vec<Result<(), Reason>>>>,
    links: mpsc::Sender<Link>,
    stop: CancellationToken,
    task: JoinHandle<io::Result<()>>,
}

impl Viewer {
    async fn start(port: u16, limits: ViewerLimits) -> Self {
        Self::on(
            TcpListener::bind("127.0.0.1:0").await.unwrap(),
            port,
            limits,
        )
    }

    fn on(listener: TcpListener, port: u16, limits: ViewerLimits) -> Self {
        let address = listener.local_addr().unwrap();
        let stats = Arc::<Stats>::default();
        let answers = Arc::<Mutex<Vec<_>>>::default();
        let stop = CancellationToken::new();
        let (links, changes) = mpsc::channel(1);
        let target = Target {
            host: "127.0.0.1".into(),
            port,
        };
        let (shared, log, token) = (stats.clone(), answers.clone(), stop.clone());
        let task = tokio::spawn(async move {
            let answered = |result| log.lock().unwrap().push(result);
            viewer(listener, target, limits, changes, shared, &answered, token).await
        });
        Self {
            address,
            stats,
            answers,
            links,
            stop,
            task,
        }
    }

    async fn connect(&self) -> TcpStream {
        TcpStream::connect(self.address).await.unwrap()
    }

    async fn down(&self, hold: Duration) {
        let hold = Instant::now() + hold;
        self.links.send(Link::Down { hold }).await.unwrap();
    }

    /// The other half of a new session's pipe.
    async fn script(&self) -> Script {
        let (outgoing, commands) = mpsc::channel(1);
        let (replies, incoming) = mpsc::channel(1);
        let refused = CancellationToken::new();
        self.links
            .send(Link::Up {
                incoming,
                outgoing,
                refused: refused.clone(),
            })
            .await
            .unwrap();
        Script {
            commands,
            replies,
            refused,
        }
    }

    async fn until(&self, what: &str, done: impl Fn(Snapshot) -> bool) {
        timeout(LIMIT, async {
            while !done(self.stats.snapshot()) {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what}: {:?}", self.stats.snapshot()));
    }

    /// Wait until the viewer takes nothing more from its session.
    async fn held(&self) {
        let mut last = 0;
        self.until("nothing arrived", |s| s.bytes_received != 0)
            .await;
        timeout(LIMIT, async {
            loop {
                let received = self.stats.snapshot().bytes_received;
                if received == last {
                    break;
                }
                last = received;
                sleep(MOMENT).await;
            }
        })
        .await
        .expect("the channel was never held");
    }

    async fn settled(&self) {
        self.until("streams were not released", |s| {
            s.connecting + s.active + s.draining == 0
        })
        .await;
    }

    async fn finish(self) {
        self.stop.cancel();
        timeout(LIMIT, self.task).await.unwrap().unwrap().unwrap();
        let s = self.stats.snapshot();
        assert_eq!(s.connecting + s.active + s.draining, 0);
    }
}

/// A host session of its own, joined by encoded messages as on FILE.
struct Host {
    stats: Arc<Stats>,
    stop: CancellationToken,
}

impl Host {
    async fn attach(viewer: &Viewer, limits: Limits) -> Self {
        let (outgoing, mut out) = mpsc::channel::<Frame<Command>>(8);
        let (requests, from_viewer) = mpsc::channel::<Frame<Request>>(8);
        let (replies, mut back) = mpsc::channel::<Frame<Reply>>(8);
        let (to_viewer, incoming) = mpsc::channel::<Frame<Reply>>(8);
        tokio::spawn(async move {
            while let Some(frame) = out.recv().await {
                let frame = Frame::decode(&frame.encode(1)).unwrap().unwrap();
                if requests.send(frame).await.is_err() {
                    break;
                }
            }
        });
        tokio::spawn(async move {
            while let Some(frame) = back.recv().await {
                let frame = Frame::decode(&frame.encode(1)).unwrap().unwrap();
                if to_viewer.send(frame).await.is_err() {
                    break;
                }
            }
        });
        let stop = CancellationToken::new();
        let stats = Arc::<Stats>::default();
        let pipe = Pipe {
            incoming: from_viewer,
            outgoing: replies,
            quiesce: CancellationToken::new(),
        };
        let session = uu_mapping::host(pipe, limits, true, stats.clone(), stop.clone());
        tokio::spawn(session);
        let link = Link::Up {
            incoming,
            outgoing,
            refused: CancellationToken::new(),
        };
        viewer.links.send(link).await.unwrap();
        Self { stats, stop }
    }
}

async fn target() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

async fn accept(listener: &TcpListener) -> TcpStream {
    timeout(LIMIT, listener.accept()).await.unwrap().unwrap().0
}

fn pattern(len: usize, seed: usize) -> Vec<u8> {
    (0..len).map(|i| ((i + seed) % 251) as u8).collect()
}

async fn read_all(stream: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    timeout(LIMIT, stream.read_to_end(&mut data))
        .await
        .expect("no EOF or error")?;
    Ok(data)
}

async fn assert_reset(stream: &mut TcpStream) {
    let error = read_all(stream).await.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_streams_carry_large_binary_data_both_ways_and_release_everything() {
    let (listener, port) = target().await;
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                // A server-first banner must follow the acknowledged SYN.
                stream.write_all(b"banner").await.unwrap();
                let (mut read, mut write) = stream.split();
                tokio::io::copy(&mut read, &mut write).await.unwrap();
            });
        }
    });
    let viewer = Viewer::start(port, ViewerLimits::default()).await;
    let host = Host::attach(&viewer, Limits::default()).await;
    let mut tasks = Vec::new();
    for seed in 0..8 {
        let stream = viewer.connect().await;
        tasks.push(tokio::spawn(async move {
            let (mut read, mut write) = stream.into_split();
            let mut banner = [0; 6];
            read.read_exact(&mut banner).await.unwrap();
            assert_eq!(&banner, b"banner");
            let sent = pattern(1 << 20, seed);
            let expected = sent.clone();
            let writer = tokio::spawn(async move {
                write.write_all(&sent).await.unwrap();
                write
            });
            let mut received = vec![0; expected.len()];
            read.read_exact(&mut received).await.unwrap();
            assert!(received == expected);
            writer.await.unwrap();
        }));
    }
    for task in tasks {
        timeout(LIMIT, task).await.unwrap().unwrap();
    }
    let totals = viewer.stats.snapshot();
    assert_eq!((totals.opened, totals.bytes_sent), (8, 8 << 20));
    assert_eq!(host.stats.snapshot().opened, 8);
    assert_eq!(*viewer.answers.lock().unwrap(), [Ok(()); 8]);
    viewer.finish().await;
}

#[tokio::test]
async fn an_early_local_eof_never_cuts_off_the_response() {
    let (listener, port) = target().await;
    let viewer = Viewer::start(port, ViewerLimits::default()).await;
    let _host = Host::attach(&viewer, Limits::default()).await;
    let mut local = viewer.connect().await;
    local.write_all(b"request").await.unwrap();
    local.shutdown().await.unwrap();
    let mut remote = accept(&listener).await;
    let mut request = [0; 7];
    remote.read_exact(&mut request).await.unwrap();
    assert_eq!(&request, b"request");
    // The dialect cannot express a half close, so the target sees none yet.
    assert!(timeout(MOMENT, remote.read(&mut [0])).await.is_err());
    let response = pattern(3 << 20, 9);
    let expected = response.clone();
    let writer = tokio::spawn(async move {
        remote.write_all(&response).await.unwrap();
        remote.shutdown().await.unwrap();
        // The host closes only after the target's own EOF.
        assert_eq!(remote.read(&mut [0]).await.unwrap(), 0);
    });
    assert!(read_all(&mut local).await.unwrap() == expected);
    timeout(LIMIT, writer).await.unwrap().unwrap();
    viewer.settled().await;
    assert_eq!(viewer.stats.snapshot().failed, 0);
    viewer.finish().await;
}

#[tokio::test]
async fn an_unread_tail_survives_later_input_and_the_end_of_the_session() {
    let (listener, port) = target().await;
    let viewer = Viewer::start(port, ViewerLimits::default()).await;
    let host = Host::attach(&viewer, Limits::default()).await;
    let mut local = viewer.connect().await;
    let mut remote = accept(&listener).await;
    // More than the kernel holds, so that part of it waits in the viewer.
    let tail = pattern(16 << 20, 4);
    remote.write_all(&tail).await.unwrap();
    remote.shutdown().await.unwrap();
    viewer
        .until("the tail did not arrive", |s| {
            s.draining == 1 && s.bytes_received == 16 << 20
        })
        .await;
    host.stop.cancel();
    let (mut read, mut write) = local.split();
    let heartbeats = async {
        // The application only learns of the end once it has read the tail.
        for _ in 0..40 {
            write.write_all(&[1; 64]).await.unwrap();
            sleep(Duration::from_millis(50)).await;
        }
    };
    let slow = async {
        let mut data = Vec::new();
        let mut buf = vec![0; 256 * 1024];
        loop {
            let n = read.read(&mut buf).await.unwrap();
            if n == 0 {
                return data;
            }
            data.extend_from_slice(&buf[..n]);
            sleep(Duration::from_millis(20)).await;
        }
    };
    let (data, ()) = timeout(LIMIT, async { tokio::join!(slow, heartbeats) })
        .await
        .unwrap();
    assert!(data == tail);
    drop(local);
    viewer.settled().await;
    assert_eq!(viewer.stats.snapshot().failed, 0);
    viewer.finish().await;
}

#[tokio::test]
async fn refusal_and_cancellation_only_affect_their_own_stream() {
    let (listener, port) = target().await;
    let viewer = Viewer::start(port, ViewerLimits::default()).await;
    let _host = Host::attach(&viewer, Limits::default()).await;
    let mut first = viewer.connect().await;
    let mut remote = accept(&listener).await;
    drop(listener);
    assert_reset(&mut viewer.connect().await).await;
    assert_eq!(
        *viewer.answers.lock().unwrap(),
        [Ok(()), Err(Reason::Refused)]
    );
    let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    let second = viewer.connect().await;
    let mut other = accept(&listener).await;
    // Resetting one local connection reaches its own target only.
    second.set_zero_linger().unwrap();
    drop(second);
    assert!(read_all(&mut other).await.is_ok_and(|d| d.is_empty()));
    remote.write_all(b"still here").await.unwrap();
    let mut buf = [0; 10];
    first.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"still here");
    viewer.finish().await;
}

#[tokio::test]
async fn a_lost_session_resets_its_streams_and_the_next_one_starts_clean() {
    let (listener, port) = target().await;
    let viewer = Viewer::start(port, ViewerLimits::default()).await;
    let host = Host::attach(&viewer, Limits::default()).await;
    let mut local = viewer.connect().await;
    local.write_all(b"once").await.unwrap();
    let mut remote = accept(&listener).await;
    let mut buf = [0; 4];
    remote.read_exact(&mut buf).await.unwrap();
    remote.write_all(b"part").await.unwrap();
    local.read_exact(&mut buf).await.unwrap();
    host.stop.cancel();
    assert_reset(&mut local).await;
    // Accepted without a session, opened by the next one.
    let mut waiting = viewer.connect().await;
    waiting.write_all(b"next").await.unwrap();
    let _next = Host::attach(&viewer, Limits::default()).await;
    let mut fresh = accept(&listener).await;
    fresh.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"next");
    fresh.write_all(b"done").await.unwrap();
    waiting.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"done");
    assert!(timeout(MOMENT, listener.accept()).await.is_err());
    viewer.finish().await;
}

#[tokio::test]
async fn without_a_session_connections_wait_only_as_long_as_one_is_expected() {
    let viewer = Viewer::start(
        1,
        ViewerLimits {
            open_timeout: Duration::from_millis(300),
            ..Default::default()
        },
    )
    .await;
    viewer.down(LIMIT).await;
    let started = Instant::now();
    assert_reset(&mut viewer.connect().await).await;
    assert!(started.elapsed() >= Duration::from_millis(300));
    let mut early = viewer.connect().await;
    viewer.down(Duration::ZERO).await;
    let started = Instant::now();
    assert_reset(&mut early).await;
    assert_reset(&mut viewer.connect().await).await;
    assert!(started.elapsed() < Duration::from_millis(200));
    assert!(viewer.answers.lock().unwrap().is_empty());
    viewer
        .until("two cancellations", |s| s.mapping.cancelled == 2)
        .await;
    let m = viewer.stats.snapshot().mapping;
    assert_eq!(
        (m.syn_queued, m.waiting_timeouts, m.ack_timeouts),
        (0, 1, 0)
    );
    assert_eq!(m.first_failure, Some(MappingFailure::WaitingTimeout));
    assert_eq!(m.last_failure, Some(MappingFailure::Cancelled));
    assert_eq!(m.last_target_failure, None);
    viewer.finish().await;
}

/// The host's half of the pipe, for cases a real one cannot produce on cue.
struct Script {
    commands: mpsc::Receiver<Frame<Command>>,
    replies: mpsc::Sender<Frame<Reply>>,
    refused: CancellationToken,
}

impl Script {
    async fn next(&mut self) -> Frame<Command> {
        timeout(LIMIT, self.commands.recv()).await.unwrap().unwrap()
    }

    async fn silent(&mut self) -> bool {
        timeout(MOMENT, self.commands.recv()).await.is_err()
    }

    async fn syn(&mut self) -> Key {
        let frame = self.next().await;
        assert!(matches!(frame.kind, Command::SynWithCredit(_)));
        frame.key
    }

    async fn fin(&mut self) -> Key {
        let frame = self.next().await;
        assert!(matches!(frame.kind, Command::Fin));
        frame.key
    }

    async fn reply(&self, key: &Key, kind: Reply) {
        let key = key.clone();
        timeout(LIMIT, self.replies.send(Frame { key, kind }))
            .await
            .unwrap()
            .unwrap();
    }

    async fn data(&self, key: &Key, data: &[u8]) {
        let data = Bytes::copy_from_slice(data);
        self.reply(key, Reply::Data(data)).await;
    }

    async fn open(&mut self, viewer: &Viewer) -> (TcpStream, Key) {
        let local = viewer.connect().await;
        let key = self.syn().await;
        self.reply(&key, Reply::SynAck(Ok(()))).await;
        (local, key)
    }

    /// Queue far more for one stream than loopback socket buffers absorb.
    fn flood(&self, key: &Key, blocks: usize) -> JoinHandle<()> {
        let (key, replies) = (key.clone(), self.replies.clone());
        tokio::spawn(async move {
            let block = Bytes::from(vec![7; 64 * 1024]);
            for _ in 0..blocks {
                let frame = Frame {
                    key: key.clone(),
                    kind: Reply::Data(block.clone()),
                };
                if replies.send(frame).await.is_err() {
                    break;
                }
            }
        })
    }
}

#[tokio::test]
async fn exhausted_credit_pauses_one_upload_but_not_its_peer_or_other_streams() {
    let viewer = Viewer::start(1, ViewerLimits::default()).await;
    let mut script = viewer.script().await;
    let mut first = viewer.connect().await;
    let key = script.syn().await;
    first.write_all(b"abcdefgh").await.unwrap();
    script.reply(&key, Reply::Window(3)).await;
    async fn expect(script: &mut Script, key: &Key, expected: &[u8]) {
        let mut bytes = Vec::new();
        while bytes.len() < expected.len() {
            let frame = script.next().await;
            assert!(&frame.key == key);
            let Command::Data(data) = frame.kind else {
                panic!("expected DATA")
            };
            bytes.extend_from_slice(&data);
        }
        assert_eq!(bytes, expected);
    }
    expect(&mut script, &key, b"abc").await;
    script.data(&key, b"hello").await;
    let mut text = [0; 5];
    first.read_exact(&mut text).await.unwrap();
    assert_eq!(&text, b"hello");
    let (mut second, plain) = script.open(&viewer).await;
    second.write_all(b"plain").await.unwrap();
    expect(&mut script, &plain, b"plain").await;
    script.reply(&key, Reply::Written(2)).await;
    expect(&mut script, &key, b"de").await;
    script.reply(&key, Reply::Written(2)).await;
    assert!(script.silent().await);
    script.reply(&key, Reply::Written(5)).await;
    expect(&mut script, &key, b"fgh").await;
    script.reply(&key, Reply::End(Ok(8))).await;
    assert!(read_all(&mut first).await.unwrap().is_empty());
    script.reply(&plain, Reply::Fin).await;
    assert!(read_all(&mut second).await.unwrap().is_empty());
    assert_eq!(viewer.stats.snapshot().credited, 1);
    viewer.finish().await;
}

#[tokio::test]
async fn crossing_a_clean_close_preserves_the_reply_and_accounts_for_late_bytes() {
    let viewer = Viewer::start(1, ViewerLimits::default()).await;
    let mut script = viewer.script().await;
    let mut app = viewer.connect().await;
    let key = script.syn().await;
    script.reply(&key, Reply::Window(3)).await;
    app.write_all(b"abc").await.unwrap();
    viewer.until("upload", |s| s.bytes_sent == 3).await;
    script.data(&key, b"reply").await;
    script.reply(&key, Reply::End(Ok(2))).await;
    script.reply(&key, Reply::Fin).await;
    assert_eq!(read_all(&mut app).await.unwrap(), b"reply");
    drop(app);
    viewer.settled().await;
    let stats = viewer.stats.snapshot();
    assert_eq!((stats.failed, stats.unconfirmed_bytes), (0, 1));
    viewer.finish().await;
}

#[tokio::test]
async fn only_pending_keys_count_as_answers_even_out_of_order() {
    let viewer = Viewer::start(1, ViewerLimits::default()).await;
    let mut script = viewer.script().await;
    let mut rejected = viewer.connect().await;
    let first = script.syn().await;
    let mut accepted = viewer.connect().await;
    let second = script.syn().await;
    let unknown = Key::numeric(u64::MAX, 1, 1);
    script.reply(&unknown, Reply::SynAck(Ok(()))).await;
    script.reply(&second, Reply::Window(128)).await;
    script.data(&second, b"accepted").await;
    let mut body = [0; 8];
    accepted.read_exact(&mut body).await.unwrap();
    assert_eq!(&body, b"accepted");
    script
        .reply(&first, Reply::SynAck(Err(Reason::Timeout)))
        .await;
    assert_reset(&mut rejected).await;
    viewer.until("remote timeout", |s| s.failed == 1).await;
    let s = viewer.stats.snapshot();
    assert_eq!(
        (s.opened, s.credited, s.last_failure),
        (1, 1, Some(Reason::Timeout))
    );
    let m = s.mapping;
    assert_eq!((m.syn_queued, m.ack_matched, m.ack_unmatched), (2, 1, 1));
    assert_eq!(m.unmatched_success, 1);
    assert_eq!(m.unmatched_no_pending, 0);
    assert_eq!(m.unmatched_fields, [0; 3]);
    assert_eq!(
        (m.ack_rejected, m.remote_timeouts, m.ack_timeouts),
        (1, 1, 0)
    );
    assert_eq!(m.last_target_failure, Some(MappingFailure::RemoteTimeout));
    assert_eq!(
        *viewer.answers.lock().unwrap(),
        [Ok(()), Err(Reason::Timeout)]
    );

    // A late success for the rejected request cannot satisfy the next one.
    let mut retry = viewer.connect().await;
    let next = script.syn().await;
    script.reply(&first, Reply::SynAck(Ok(()))).await;
    script
        .reply(&next, Reply::SynAck(Err(Reason::Refused)))
        .await;
    assert_reset(&mut retry).await;
    accepted.set_zero_linger().unwrap();
    drop(accepted);
    assert!(script.fin().await == second);
    viewer
        .until("local reset", |s| s.mapping.cancelled == 1)
        .await;
    let m = viewer.stats.snapshot().mapping;
    assert_eq!((m.ack_unmatched, m.ack_rejected, m.ack_matched), (2, 2, 1));
    assert_eq!(m.unmatched_success, 2);
    assert_eq!(m.unmatched_fields, [0, 0, 1]);
    assert_eq!(m.first_failure, Some(MappingFailure::RemoteTimeout));
    assert_eq!(m.last_failure, Some(MappingFailure::Cancelled));
    assert_eq!(m.last_target_failure, Some(MappingFailure::RemoteRejected));
    drop(script);
    let mut fresh = viewer.script().await;
    let _app = viewer.connect().await;
    fresh.syn().await;
    viewer
        .until("new session", |s| s.mapping.syn_queued == 4)
        .await;
    assert_eq!(viewer.stats.snapshot().mapping.last_target_failure, None);
    viewer.finish().await;
}

#[tokio::test]
async fn malformed_replies_cancel_the_host_flow_but_real_rejections_do_not() {
    use uu_wire::Incoming;
    let viewer = Viewer::start(1, ViewerLimits::default()).await;
    let mut script = viewer.script().await;
    let mut app = viewer.connect().await;
    let key = script.syn().await;
    let invalid = br#"{"version":1,"ok":true,"wataru_credit":1,"wataru_window":0}"#;
    script.reply(&key, Reply::parse(3, invalid).unwrap()).await;
    assert!(script.fin().await == key);
    assert_reset(&mut app).await;
    assert_eq!(*viewer.answers.lock().unwrap(), [Err(Reason::Protocol)]);
    let m = viewer.stats.snapshot().mapping;
    assert_eq!(m.malformed, 1);
    assert_eq!(m.ack_rejected, 0);
    assert_eq!(m.last_target_failure, Some(MappingFailure::Malformed));
    for kind in [0x5741_0001, 0x5741_0002, 0x5741_0003] {
        let mut active = viewer.connect().await;
        let key = script.syn().await;
        script.reply(&key, Reply::Window(32)).await;
        script.reply(&key, Reply::parse(kind, b"?").unwrap()).await;
        assert!(script.fin().await == key);
        assert_reset(&mut active).await;
    }
    let mut rejected = viewer.connect().await;
    let key = script.syn().await;
    let refusal = Reply::parse(3, br#"{"ok":false,"error":"protocol"}"#).unwrap();
    script.reply(&key, refusal).await;
    assert_reset(&mut rejected).await;
    viewer.settled().await;
    assert_eq!(viewer.stats.snapshot().failed, 5);
    let m = viewer.stats.snapshot().mapping;
    assert_eq!((m.malformed, m.ack_rejected, m.ack_matched), (4, 1, 3));
    assert_eq!(m.first_failure, Some(MappingFailure::Malformed));
    assert_eq!(m.last_target_failure, Some(MappingFailure::RemoteRejected));
    assert!(script.silent().await);
    viewer.finish().await;
}

#[tokio::test]
async fn a_prefix_or_failed_target_is_not_a_successful_credited_upload() {
    let viewer = Viewer::start(1, ViewerLimits::default()).await;
    let mut script = viewer.script().await;
    for reply in [
        Reply::Fin,
        Reply::End(Ok(2)),
        Reply::End(Err(Reason::Io)),
        Reply::Written(4),
        Reply::End(Ok(4)),
    ] {
        let mut app = viewer.connect().await;
        let key = script.syn().await;
        script.reply(&key, Reply::Window(3)).await;
        app.write_all(b"abc").await.unwrap();
        assert!(matches!(script.next().await.kind, Command::Data(_)));
        let need_fin = matches!(reply, Reply::Written(_) | Reply::End(Ok(4)));
        script.reply(&key, reply).await;
        assert_reset(&mut app).await;
        if need_fin {
            assert!(script.fin().await == key);
        }
    }
    viewer.settled().await;
    assert_eq!(viewer.stats.snapshot().failed, 5);
    viewer.finish().await;
}

#[tokio::test]
async fn nothing_is_sent_before_the_ack_and_a_late_ack_revives_nothing() {
    let viewer = Viewer::start(
        1,
        ViewerLimits {
            open_timeout: Duration::from_millis(200),
            ..Default::default()
        },
    )
    .await;
    let mut script = viewer.script().await;
    let mut local = viewer.connect().await;
    local.write_all(b"early").await.unwrap();
    let key = script.syn().await;
    // Early input waits in the kernel, then the unanswered SYN is withdrawn.
    assert!(script.fin().await == key);
    assert_reset(&mut local).await;
    assert_eq!(*viewer.answers.lock().unwrap(), [Err(Reason::Timeout)]);
    let m = viewer.stats.snapshot().mapping;
    assert_eq!(
        (m.waiting_timeouts, m.ack_timeouts, m.remote_timeouts),
        (0, 1, 0)
    );
    assert_eq!(m.last_target_failure, Some(MappingFailure::AckTimeout));
    script.reply(&key, Reply::SynAck(Ok(()))).await;
    script.data(&key, b"late").await;
    let (mut next, other) = script.open(&viewer).await;
    assert!(other != key);
    script.data(&other, b"ok").await;
    let mut buf = [0; 2];
    next.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"ok");
    let m = viewer.stats.snapshot().mapping;
    assert_eq!((m.ack_unmatched, m.ack_matched, m.syn_queued), (1, 1, 2));
    assert_eq!(m.last_target_failure, None);
    assert_eq!(m.last_failure, Some(MappingFailure::AckTimeout));
    viewer.finish().await;
}

#[tokio::test]
async fn fixed_v1_acknowledgements_open_only_the_intended_stream() {
    let viewer = Viewer::start(1, ViewerLimits::default()).await;
    let mut script = viewer.script().await;
    let mut a = viewer.connect().await;
    let sent_a = script.syn().await;
    let mut b = viewer.connect().await;
    let sent_b = script.syn().await;
    // Model the macOS answer independently: field 1 is always 1, not a
    // copy of the local reconnect counter. Never echo the submitted key.
    let ack_a = Key::numeric(1, 1, 1);
    let ack_b = Key::numeric(1, 1, 2);
    a.write_all(b"first").await.unwrap();
    b.write_all(b"second").await.unwrap();
    script.reply(&ack_b, Reply::SynAck(Ok(()))).await;
    viewer
        .until("second ACK", |s| s.opened + s.mapping.ack_unmatched == 1)
        .await;
    assert_eq!(viewer.stats.snapshot().opened, 1);
    assert!(sent_a == ack_a && sent_b == ack_b);
    let frame = script.next().await;
    assert!(frame.key == ack_b && matches!(frame.kind, Command::Data(b) if b == "second"));

    // Neither another prefix nor another rule may claim the one pending SYN.
    for wrong in [Key::numeric(2, 1, 1), Key::numeric(1, 2, 1)] {
        script.reply(&wrong, Reply::SynAck(Ok(()))).await;
    }
    viewer
        .until("unrelated replies", |s| s.mapping.ack_unmatched == 2)
        .await;
    let stats = viewer.stats.snapshot();
    assert_eq!(stats.mapping.unmatched_fields, [1, 1, 0]);
    assert_eq!(stats.opened, 1);
    script.reply(&ack_a, Reply::SynAck(Ok(()))).await;
    let frame = script.next().await;
    assert!(frame.key == ack_a && matches!(frame.kind, Command::Data(b) if b == "first"));
    script.data(&ack_b, b"B").await;
    script.data(&ack_a, b"A").await;
    assert_eq!(a.read_u8().await.unwrap(), b'A');
    assert_eq!(b.read_u8().await.unwrap(), b'B');
    viewer.finish().await;
}

#[tokio::test]
async fn an_unanswered_request_moves_to_the_next_session_under_a_new_id() {
    let viewer = Viewer::start(1, ViewerLimits::default()).await;
    let mut script = viewer.script().await;
    let mut local = viewer.connect().await;
    local.write_all(b"data").await.unwrap();
    let first = script.syn().await;
    drop(script);
    let mut script = viewer.script().await;
    let second = script.syn().await;
    assert!(second != first);
    assert_eq!(second.differences(&first), [false, false, true]);
    // Replies to the old request belong to no stream any more.
    script.reply(&first, Reply::SynAck(Ok(()))).await;
    assert!(script.silent().await);
    script.reply(&second, Reply::SynAck(Ok(()))).await;
    let frame = script.next().await;
    assert!(frame.key == second);
    assert!(matches!(frame.kind, Command::Data(data) if data[..] == *b"data"));
    viewer.finish().await;
}

#[tokio::test]
async fn an_abandoned_stream_is_released_after_the_grace() {
    let viewer = Viewer::start(
        1,
        ViewerLimits {
            half_closed: Duration::from_millis(300),
            ..Default::default()
        },
    )
    .await;
    let mut script = viewer.script().await;
    let (local, key) = script.open(&viewer).await;
    drop(local);
    // The host may still finish its side within the grace.
    assert!(script.silent().await);
    assert!(script.fin().await == key);
    viewer.finish().await;
}

#[tokio::test]
async fn a_needed_slot_is_taken_from_an_abandoned_stream_but_not_from_a_download() {
    let viewer = Viewer::start(
        1,
        ViewerLimits {
            max_streams: 2,
            ..Default::default()
        },
    )
    .await;
    let mut script = viewer.script().await;
    let (mut download, first) = script.open(&viewer).await;
    let (abandoned, second) = script.open(&viewer).await;
    download.shutdown().await.unwrap();
    drop(abandoned);
    viewer
        .until("a local end went unnoticed", |s| s.draining == 2)
        .await;
    let _next = viewer.connect().await;
    let released = async {
        let frame = script.commands.recv().await.unwrap();
        assert!(frame.key == second && matches!(frame.kind, Command::Fin));
    };
    let feed = async {
        loop {
            let (key, kind) = (first.clone(), Reply::Data(Bytes::from_static(b"more")));
            script.replies.send(Frame { key, kind }).await.unwrap();
            sleep(Duration::from_millis(500)).await;
        }
    };
    tokio::select! {
        released = timeout(LIMIT, released) => released.unwrap(),
        () = feed => unreachable!(),
    }
    script.syn().await;
    script.reply(&first, Reply::Fin).await;
    let response = timeout(LIMIT, read_all(&mut download))
        .await
        .unwrap()
        .unwrap();
    assert!(response.len() >= 4 && response.len() % 4 == 0);
    viewer.finish().await;
}

#[tokio::test]
async fn a_full_host_keeps_its_streams_while_new_connections_wait() {
    let viewer = Viewer::start(1, ViewerLimits::default()).await;
    let mut script = viewer.script().await;
    let mut open = Vec::new();
    for _ in 0..7 {
        open.push(script.open(&viewer).await);
    }
    let busy = || Reply::SynAck(Err(Reason::Busy));
    // The last slot goes to one of two requests that are under way together.
    let last = viewer.connect().await;
    let key = script.syn().await;
    let _waiting = viewer.connect().await;
    let refused = script.syn().await;
    script.reply(&key, Reply::SynAck(Ok(()))).await;
    script.reply(&refused, busy()).await;
    open.push((last, key));
    // It never held more, so this may be its limit. Ask again now and then.
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(4) {
        let refused = script.syn().await;
        script.reply(&refused, busy()).await;
    }
    // A stream ends. The host may need a moment before its slot is free.
    let (local, key) = open.pop().unwrap();
    local.set_zero_linger().unwrap();
    drop(local);
    assert!(script.fin().await == key);
    let refused = script.syn().await;
    script.reply(&refused, busy()).await;
    let accepted = script.syn().await;
    script.reply(&accepted, Reply::SynAck(Ok(()))).await;
    viewer
        .until("the waiting connection did not open", |s| s.active == 8)
        .await;
    assert_eq!(viewer.stats.snapshot().failed, 1);
    assert!(!script.refused.is_cancelled());
    viewer.finish().await;
}

#[tokio::test]
async fn a_host_slow_to_free_a_slot_costs_only_one_waiting_stream() {
    let viewer = Viewer::start(1, ViewerLimits::default()).await;
    let mut script = viewer.script().await;
    let (mut one, first) = script.open(&viewer).await;
    let (mut two, second) = script.open(&viewer).await;
    let busy = || Reply::SynAck(Err(Reason::Busy));
    // Both wait for an answer, quietly for so long that they may give way.
    one.shutdown().await.unwrap();
    two.shutdown().await.unwrap();
    viewer
        .until("both local writes must have ended", |s| s.draining == 2)
        .await;
    let _next = viewer.connect().await;
    let refused = script.syn().await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(5)).await;
    script.reply(&refused, busy()).await;
    let released = script.fin().await;
    assert!(released == first || released == second);
    let refused = script.syn().await;
    // Separate the FIN grace deadline from the retry deadline. The host
    // needs time to process even the first request after the FIN.
    tokio::time::advance(Duration::from_millis(250)).await;
    script.reply(&refused, busy()).await;
    // Not the other one as well, before the host was asked again.
    let retried = script.syn().await;
    tokio::time::resume();
    script.reply(&retried, Reply::SynAck(Ok(()))).await;
    assert!(script.silent().await);
    let (kept, mut local) = if released == first {
        (second, two)
    } else {
        (first, one)
    };
    script.data(&kept, b"late").await;
    script.reply(&kept, Reply::Fin).await;
    let response = timeout(LIMIT, read_all(&mut local)).await.unwrap().unwrap();
    assert_eq!(response, b"late");
    viewer.finish().await;
}

#[tokio::test]
async fn a_host_that_takes_no_new_streams_is_replaced() {
    let viewer = Viewer::start(1, ViewerLimits::default()).await;
    let mut script = viewer.script().await;
    let (mut held, first) = script.open(&viewer).await;
    let mut waiting = viewer.connect().await;
    let started = Instant::now();
    while !script.refused.is_cancelled() {
        let refused = script.syn().await;
        script
            .reply(&refused, Reply::SynAck(Err(Reason::Busy)))
            .await;
        sleep(MOMENT).await;
    }
    assert!(started.elapsed() >= Duration::from_secs(3));
    // The session side decides when to end it. Its streams go on until then.
    script.data(&first, b"still").await;
    let mut word = [0; 5];
    held.read_exact(&mut word).await.unwrap();
    drop(script);
    assert_reset(&mut held).await;
    let mut script = viewer.script().await;
    let key = script.syn().await;
    script.reply(&key, Reply::SynAck(Ok(()))).await;
    script.data(&key, b"served").await;
    let mut word = [0; 6];
    waiting.read_exact(&mut word).await.unwrap();
    assert_eq!(&word, b"served");
    // The next session stops at the same number. That is the host's limit.
    let _another = viewer.connect().await;
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(4) {
        let refused = script.syn().await;
        script
            .reply(&refused, Reply::SynAck(Err(Reason::Busy)))
            .await;
    }
    assert!(!script.refused.is_cancelled());
    script.data(&key, b"served").await;
    waiting.read_exact(&mut word).await.unwrap();
    assert_eq!(&word, b"served");
    viewer.finish().await;
}

#[tokio::test]
async fn a_connection_that_never_got_a_slot_says_so() {
    let viewer = Viewer::start(
        1,
        ViewerLimits {
            max_streams: 1,
            open_timeout: Duration::from_millis(300),
            ..Default::default()
        },
    )
    .await;
    let mut script = viewer.script().await;
    let (_held, _) = script.open(&viewer).await;
    assert_reset(&mut viewer.connect().await).await;
    assert_eq!(*viewer.answers.lock().unwrap(), [Ok(()), Err(Reason::Busy)]);
    let m = viewer.stats.snapshot().mapping;
    assert_eq!(
        (m.syn_queued, m.waiting_timeouts, m.ack_rejected),
        (1, 1, 0)
    );
    assert_eq!(m.last_target_failure, Some(MappingFailure::WaitingTimeout));
    viewer.finish().await;
}

#[tokio::test]
async fn a_slow_reader_holds_the_channel_but_a_stuck_one_is_dropped() {
    let viewer = Viewer::start(
        1,
        ViewerLimits {
            backlog: 1 << 20,
            pause: Duration::from_millis(1500),
            ..Default::default()
        },
    )
    .await;
    let mut script = viewer.script().await;
    let (mut slow, key) = script.open(&viewer).await;
    let (mut other, second) = script.open(&viewer).await;
    let feed = script.flood(&key, 512);
    // Reading a little at a time is progress: no byte may be lost.
    let mut received = 0;
    let mut buf = vec![0; 512 * 1024];
    while received < 8 << 20 {
        let n = timeout(LIMIT, slow.read(&mut buf)).await.unwrap().unwrap();
        assert!(n != 0 && buf[..n].iter().all(|b| *b == 7));
        received += n;
        sleep(Duration::from_millis(20)).await;
    }
    // Then it stops. The other stream's data is behind the held channel.
    timeout(LIMIT, feed).await.unwrap().unwrap();
    script.data(&second, b"other").await;
    let mut word = [0; 5];
    timeout(LIMIT, other.read_exact(&mut word))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&word, b"other");
    assert!(script.fin().await == key);
    let s = viewer.stats.snapshot();
    assert_eq!((s.failed, s.last_failure), (1, Some(Reason::Overflow)));
    viewer.finish().await;
}

#[tokio::test]
async fn a_reader_too_slow_for_the_host_is_dropped_although_it_makes_progress() {
    let viewer = Viewer::start(
        1,
        ViewerLimits {
            backlog: 1 << 20,
            pause: Duration::from_millis(500),
            ..Default::default()
        },
    )
    .await;
    let mut script = viewer.script().await;
    let (mut trickling, key) = script.open(&viewer).await;
    let feed = script.flood(&key, 512);
    let reader = tokio::spawn(async move {
        let mut buf = vec![0; 16 * 1024];
        while trickling.read(&mut buf).await.is_ok_and(|n| n != 0) {
            sleep(Duration::from_millis(100)).await;
        }
    });
    assert!(script.fin().await == key);
    let s = viewer.stats.snapshot();
    assert_eq!((s.failed, s.last_failure), (1, Some(Reason::Overflow)));
    timeout(LIMIT, reader).await.unwrap().unwrap();
    timeout(LIMIT, feed).await.unwrap().unwrap();
    viewer.finish().await;
}

#[tokio::test]
async fn a_held_channel_is_freed_sooner_when_a_new_connection_waits_behind_it() {
    let viewer = Viewer::start(
        1,
        ViewerLimits {
            // Far more than a kernel frees at a time. macOS wakes a blocked
            // loopback writer only once some 300 KiB fit again.
            backlog: 8 << 20,
            pause: LIMIT,
            starve: Duration::from_millis(300),
            ..Default::default()
        },
    )
    .await;
    let mut script = viewer.script().await;
    let (mut trickling, key) = script.open(&viewer).await;
    let feed = script.flood(&key, 1024);
    viewer.held().await;
    // Some progress keeps the channel moving, but far too slowly to share.
    let reader = tokio::spawn(async move {
        let mut buf = vec![0; 64 * 1024];
        while trickling.read(&mut buf).await.is_ok_and(|n| n != 0) {
            sleep(Duration::from_millis(20)).await;
        }
    });
    sleep(Duration::from_millis(500)).await;
    assert_eq!(viewer.stats.snapshot().failed, 0);
    let _new = viewer.connect().await;
    let syn = script.syn().await;
    assert!(script.fin().await == key);
    script.reply(&syn, Reply::SynAck(Ok(()))).await;
    viewer
        .until("the new connection did not open", |s| s.active == 1)
        .await;
    timeout(LIMIT, reader).await.unwrap().unwrap();
    timeout(LIMIT, feed).await.unwrap().unwrap();
    viewer.finish().await;
}

/// Only macOS reports it as an accepted connection without an address.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn an_ipv6_connection_reset_before_it_is_accepted_does_not_end_the_listener() {
    let listener = TcpListener::bind("[::1]:0").await.unwrap();
    for _ in 0..3 {
        let early = TcpStream::connect(listener.local_addr().unwrap()).await;
        early.unwrap().set_zero_linger().unwrap();
    }
    let viewer = Viewer::on(listener, 1, ViewerLimits::default());
    let mut script = viewer.script().await;
    script.open(&viewer).await;
    viewer.finish().await;
}
