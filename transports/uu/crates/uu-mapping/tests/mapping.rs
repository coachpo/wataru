use bytes::Bytes;
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    task::JoinHandle,
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use uu_mapping::{Limits, Pipe, Stats};
use uu_wire::{Frame, Key, Reason, Reply, Request, Target};

const LIMIT: Duration = Duration::from_secs(5);

struct Host {
    tx: mpsc::Sender<Frame<Request>>,
    rx: mpsc::Receiver<Frame<Reply>>,
    stats: Arc<Stats>,
    stop: CancellationToken,
    drain: CancellationToken,
    task: JoinHandle<std::io::Result<()>>,
}

impl Host {
    fn start(limits: Limits, isolated: bool) -> Self {
        let (tx, incoming) = mpsc::channel(16);
        let (outgoing, rx) = mpsc::channel(1);
        let stats = Arc::new(Stats::default());
        let stop = CancellationToken::new();
        let drain = CancellationToken::new();
        let task = tokio::spawn(uu_mapping::host(
            Pipe {
                incoming,
                outgoing,
                quiesce: drain.clone(),
            },
            limits,
            isolated,
            stats.clone(),
            stop.clone(),
        ));
        Self {
            tx,
            rx,
            stats,
            stop,
            drain,
            task,
        }
    }

    async fn send(&self, rule: u64, kind: Request) {
        self.tx
            .send(Frame {
                key: Key::numeric(8, rule, 1),
                kind,
            })
            .await
            .unwrap();
    }

    async fn next(&mut self, rule: u64) -> Reply {
        let frame = timeout(LIMIT, self.rx.recv()).await.unwrap().unwrap();
        assert!(frame.key == Key::numeric(8, rule, 1));
        frame.kind
    }

    async fn connect(&mut self, rule: u64, target: &TcpListener, name: &str) -> TcpStream {
        self.send(rule, syn(name, target.local_addr().unwrap().port()))
            .await;
        let stream = timeout(LIMIT, target.accept()).await.unwrap().unwrap().0;
        assert!(matches!(self.next(rule).await, Reply::SynAck(Ok(()))));
        stream
    }

    async fn finish(self) {
        self.stop.cancel();
        timeout(LIMIT, self.task).await.unwrap().unwrap().unwrap();
        assert_eq!(self.stats.snapshot().active, 0);
    }
}

fn syn(name: &str, port: u16) -> Request {
    Request::Syn(Ok(Target {
        host: name.into(),
        port,
    }))
}

async fn listener() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").await.unwrap()
}

#[tokio::test]
async fn rule_selects_target_and_stream_ids_are_not_global() {
    let mut h = Host::start(Limits::default(), false);
    let (a, b) = (listener().await, listener().await);
    let mut first = h.connect(42, &a, "localhost").await;
    h.send(73, syn("127.0.0.1", b.local_addr().unwrap().port()))
        .await;
    let mut second = b.accept().await.unwrap().0;
    second.write_all(b"banner").await.unwrap();
    assert!(matches!(h.next(73).await, Reply::SynAck(Ok(()))));
    assert!(matches!(h.next(73).await,Reply::Data(data) if data==b"banner"[..]));
    h.send(73, Request::Data(Bytes::from_static(b"second")))
        .await;
    h.send(42, Request::Data(Bytes::from_static(b"first!")))
        .await;
    let mut buf = [0; 6];
    timeout(LIMIT, first.read_exact(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&buf, b"first!");
    timeout(LIMIT, second.read_exact(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&buf, b"second");
    h.finish().await;
}

#[tokio::test]
async fn full_size_upload_drains_before_viewer_fin_without_a_private_ack() {
    let mut h = Host::start(Limits::default(), true);
    let mut target = h.connect(1, &listener().await, "127.0.0.1").await;
    let data = Bytes::from(vec![0x5a; 200 * 1024]);
    for _ in 0..5 {
        h.send(1, Request::Data(data.clone())).await;
    }
    h.send(1, Request::Fin).await;
    let mut result = Vec::new();
    timeout(LIMIT, target.read_to_end(&mut result))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result, data.repeat(5));
    assert!(h.rx.try_recv().is_err());
    h.finish().await;
}

#[tokio::test]
async fn refused_destination_and_failed_syn_do_not_break_other_rules() {
    let mut h = Host::start(Limits::default(), true);
    let mut target = h.connect(1, &listener().await, "127.0.0.1").await;
    let port = listener().await.local_addr().unwrap().port();
    h.send(2, syn("127.0.0.1", port)).await;
    assert!(matches!(
        h.next(2).await,
        Reply::SynAck(Err(Reason::Refused))
    ));
    for name in ["192.0.2.1", "example.invalid"] {
        h.send(3, syn(name, 8080)).await;
        assert!(matches!(
            h.next(3).await,
            Reply::SynAck(Err(Reason::InvalidTarget))
        ));
    }
    h.send(4, Request::Syn(Err(Reason::InvalidTarget))).await;
    assert!(matches!(
        h.next(4).await,
        Reply::SynAck(Err(Reason::InvalidTarget))
    ));
    target.write_all(b"ok").await.unwrap();
    assert!(matches!(h.next(1).await,Reply::Data(b) if b==b"ok"[..]));
    target.shutdown().await.unwrap();
    assert!(matches!(h.next(1).await, Reply::Fin));
    h.finish().await;
}

#[tokio::test]
async fn per_stream_buffer_and_active_limit_only_fail_affected_streams() {
    let mut h = Host::start(
        Limits {
            buffer_bytes: 64,
            max_streams: 2,
            ..Default::default()
        },
        true,
    );
    let a = listener().await;
    let _first = h.connect(1, &a, "127.0.0.1").await;
    let mut second = h.connect(2, &a, "127.0.0.1").await;
    h.send(3, syn("127.0.0.1", a.local_addr().unwrap().port()))
        .await;
    assert!(matches!(h.next(3).await, Reply::SynAck(Err(Reason::Busy))));
    h.send(1, Request::Data(Bytes::from(vec![0; 65]))).await;
    assert!(matches!(h.next(1).await, Reply::Fin));
    h.send(2, Request::Data(Bytes::from_static(b"ok"))).await;
    let mut buf = [0; 2];
    timeout(LIMIT, second.read_exact(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&buf, b"ok");
    let _third = h.connect(3, &a, "127.0.0.1").await;
    h.finish().await;
}

#[tokio::test]
async fn credit_tracks_target_writes_without_changing_other_streams() {
    let mut h = Host::start(
        Limits {
            buffer_bytes: 64,
            ..Default::default()
        },
        true,
    );
    let addr = listener().await;
    let open = || {
        Request::SynWithCredit(Target {
            host: "127.0.0.1".into(),
            port: addr.local_addr().unwrap().port(),
        })
    };
    h.send(1, open()).await;
    let mut first = addr.accept().await.unwrap().0;
    assert_eq!(h.next(1).await, Reply::Window(64));
    let mut second = h.connect(2, &addr, "127.0.0.1").await;
    for i in 1..=4 {
        h.send(1, Request::Data(Bytes::from(vec![i; 64]))).await;
        let mut data = [0; 64];
        first.read_exact(&mut data).await.unwrap();
        assert_eq!(data, [i; 64]);
        assert_eq!(h.next(1).await, Reply::Written(64 * u64::from(i)));
    }
    first.shutdown().await.unwrap();
    assert_eq!(h.next(1).await, Reply::End(Ok(256)));
    h.send(3, open()).await;
    let _third = addr.accept().await.unwrap().0;
    assert_eq!(h.next(3).await, Reply::Window(64));
    h.send(3, Request::Data(Bytes::from(vec![0; 65]))).await;
    assert_eq!(h.next(3).await, Reply::End(Err(Reason::Overflow)));
    second.write_all(b"ok").await.unwrap();
    assert_eq!(h.next(2).await, Reply::Data(Bytes::from_static(b"ok")));
    second.shutdown().await.unwrap();
    assert_eq!(h.next(2).await, Reply::Fin);
    h.finish().await;
}

#[tokio::test]
async fn signaling_loss_rejects_new_syn_and_drains_existing_connections() {
    let mut h = Host::start(Limits::default(), true);
    let mut target = h.connect(1, &listener().await, "127.0.0.1").await;
    h.drain.cancel();
    h.send(2, syn("127.0.0.1", 8080)).await;
    assert!(matches!(h.next(2).await, Reply::SynAck(Err(Reason::Busy))));
    target.write_all(b"last").await.unwrap();
    target.shutdown().await.unwrap();
    assert!(matches!(h.next(1).await,Reply::Data(b) if b==b"last"[..]));
    assert!(matches!(h.next(1).await, Reply::Fin));
    timeout(LIMIT, h.task).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn dropping_a_transport_resets_the_target_and_clears_stats() {
    let mut h = Host::start(Limits::default(), true);
    let mut target = h.connect(1, &listener().await, "127.0.0.1").await;
    drop(h.tx);
    let err = timeout(LIMIT, h.task).await.unwrap().unwrap().unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
    let mut buf = [0];
    assert!(
        timeout(LIMIT, target.read(&mut buf))
            .await
            .unwrap()
            .is_err()
    );
    let stats = h.stats.snapshot();
    assert_eq!(stats.active, 0);
    assert_eq!(stats.last_failure, Some(Reason::Cancelled));
}
