//! 出口引擎的启停、状态和记录。

mod support;

use serde_json::{Value, json};
use support::*;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    runtime::Handle,
};
use wataru_base::{
    Target,
    events::{Notice, Subscription},
    sock,
};
use wataru_server::{Engine, Kind};
use wataru_tunnel::{
    Channel, Tcp, Tunnel,
    open::{Exit, open_tcp},
    relay::{Stall, relay},
};

fn engine(change: impl FnOnce(&mut wataru_server::Config)) -> Engine {
    Engine::new(configured(change)).unwrap()
}

/// 客户端看到的出口。
fn exit(engine: &Engine) -> Exit {
    let port = engine.snapshot().listening.unwrap().port;
    Exit { server: Target::new("127.0.0.1", port), ..client() }
}

async fn open(engine: &Engine, port: u16) -> Tunnel {
    let (exit, target) = (exit(engine), Target::new("127.0.0.1", port));
    soon(open_tcp(&exit, &target, &signal(), &quiet)).await.unwrap()
}

async fn next(events: &mut Subscription) -> Value {
    let Some(Notice::Event(event)) = soon(events.next()).await else { panic!("没有得到记录") };
    event.into()
}

/// 停止之后没有任何任务、监听和连接留下，同一个引擎可以反复使用，也不影响宿主进程里的其他引擎。
#[tokio::test(flavor = "multi_thread")]
async fn engines_start_and_stop_without_leaving_anything_behind() {
    let site = Site::start().await;
    let (first, second) = (engine(|_| {}), engine(|_| {}));
    second.start().await.unwrap();
    let kept = open(&second, site.port).await;
    let _far = site.accept().await;
    let idle = Handle::current().metrics().num_alive_tasks();
    for _ in 0..3 {
        let address = first.start().await.unwrap();
        assert_eq!(first.start().await.unwrap_err().code(), "ERR_STATE");
        let tunnel = open(&first, site.port).await;
        let mut upstream = site.accept().await;
        // 一条接入停在握手途中。
        let half = TcpStream::connect(address).await.unwrap();
        first.stop().await;
        assert!(first.snapshot().listening.is_none() && first.snapshot().active.is_empty());
        soon(tunnel.failed()).await;
        // 目标看到的是中断，不是正常结束。
        assert!(soon(upstream.read(&mut [0])).await.is_err());
        TcpListener::bind(address).await.expect("端口已经释放");
        assert!(TcpStream::connect(address).await.is_err());
        drop((half, tunnel));
        soon(async {
            while Handle::current().metrics().num_alive_tasks() > idle {
                tokio::task::yield_now().await;
            }
        })
        .await;
    }
    assert_eq!(second.snapshot().active.len(), 1);
    assert!(kept.failure().is_none());
    second.stop().await;
    second.stop().await;
}

/// 字节的方向以客户端为准。
#[tokio::test]
async fn active_connections_and_totals_are_reported() {
    let site = Site::start().await;
    let engine = engine(|_| {});
    let mut events = engine.subscribe();
    engine.start().await.unwrap();
    let tunnel = open(&engine, site.port).await;
    let mut upstream = site.accept().await;
    let opened = next(&mut events).await;
    let target = format!("127.0.0.1:{}", site.port);
    assert_eq!((&opened["kind"], &opened["target"]), (&json!("exit.opened"), &json!(target)));
    tunnel.write("hello").await.unwrap();
    soon(upstream.read_exact(&mut [0; 5])).await.unwrap();
    upstream.write_all(b"ok").await.unwrap();
    assert_eq!(soon(tunnel.read()).await.unwrap().unwrap(), "ok");
    let snapshot = engine.snapshot();
    let row = &snapshot.active[0];
    assert_eq!((row.kind, row.target.as_deref(), row.up_bytes, row.down_bytes), (Kind::Tcp, Some(&*target), 5, 2));
    assert_eq!((snapshot.totals.connections, snapshot.totals.up_bytes, snapshot.totals.down_bytes), (1, 5, 2));
    tunnel.finish();
    drop(upstream);
    soon(tunnel.closed()).await.unwrap();
    let closed = next(&mut events).await;
    assert_eq!(
        (&closed["kind"], &closed["upBytes"], &closed["downBytes"]),
        (&json!("exit.closed"), &json!(5), &json!(2))
    );
    assert!(engine.snapshot().active.is_empty());
    assert_eq!(engine.snapshot().totals, snapshot.totals);
}

/// 没有通过认证的接入要留下原因，但不能把凭据写出来。
#[tokio::test]
async fn refusals_are_recorded_without_the_credential() {
    let site = Site::start().await;
    let engine = engine(|_| {});
    let mut events = engine.subscribe();
    engine.start().await.unwrap();
    let mut exit = exit(&engine);
    let stolen = wataru_base::config::Token::new([3; 32]);
    exit.identity.token = stolen;
    let target = Target::new("127.0.0.1", site.port);
    assert_eq!(open_tcp(&exit, &target, &signal(), &quiet).await.err().unwrap().code(), "ERR_TUNNEL_AUTH");
    let refused = next(&mut events).await;
    assert_eq!((&refused["stage"], &refused["code"]), (&json!("AUTH"), &json!("ERR_TUNNEL_AUTH")));
    assert!(!refused.to_string().contains("AwMDAwM"), "{refused}");
    site.untouched().await;
}

#[tokio::test]
async fn conflicting_limits_are_refused_before_listening() {
    let limited = Some(Target::new("a.test", 1));
    let mut config = configured(|_| {});
    (config.allow_target, config.udp) = (limited, true);
    assert_eq!(Engine::new(config).err().unwrap().code(), "ERR_CONFIG");
    let mut config = configured(|_| {});
    config.tun_helper = Some("bin/helper".into());
    assert!(Engine::new(config).is_err());
}

/// 转发途中由使用者取消：两端都看到中断，不会把截断的内容当作完整。
#[tokio::test]
async fn a_cancelled_relay_interrupts_both_ends() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let pair = async || {
        let (near, far) = tokio::join!(TcpStream::connect(address), listener.accept());
        (near.unwrap(), far.unwrap().0)
    };
    let ((mut app, near), (mut site, far)) = (pair().await, pair().await);
    let stop = signal();
    let stall = Stall { limit: SECOND * 30, tunnels: false };
    let forwarding = relay(Channel::Tcp(Tcp::new(far)), Channel::Tcp(Tcp::new(near)), stall, &stop);
    let using = async {
        app.write_all(b"partial").await.unwrap();
        soon(site.read_exact(&mut [0; 7])).await.unwrap();
        stop.abort(wataru_base::Fault::aborted("断开"));
    };
    let (result, ()) = tokio::join!(soon(forwarding), using);
    assert_eq!(result.unwrap_err().to_string(), "断开");
    for stream in [app, site] {
        assert_eq!(soon(sock::failed(&stream)).await.code(), "ECONNRESET");
    }
}
