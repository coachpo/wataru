//! 引擎线程：就绪、界限与结束。

use super::{
    super::{
        Engine,
        decider::Report,
        handle::{CONCURRENCY, DEADLINE, QUEUE, Thread},
    },
    *,
};
use futures::{future::join_all, poll};
use rustix::process::{Pid, WaitOptions, waitpid};
use std::{
    pin::pin,
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};
use tokio::{
    sync::{mpsc::unbounded_channel, oneshot},
    time::{Instant, resume, sleep, timeout},
};

fn start(config: Value, events: impl Fn(Value) + Send + 'static) -> (Engine, Thread) {
    Engine::start(serde_json::from_value(config).unwrap(), events).unwrap()
}

fn from(port: u16) -> SocketAddr {
    SocketAddr::from(([192, 0, 2, 1], port))
}

fn target() -> SocketAddr {
    SocketAddr::from(([192, 0, 2, 2], 443))
}

#[tokio::test]
async fn each_connection_gets_its_own_owner_and_events_stay_classified() {
    let folder = Folder::new();
    let helper = folder.helper(
        r#"case "$q" in
            *'"openedAtMs":'[1-9]*) ;;
            *) echo '{"process":"Unknown"}'; continue;;
        esac
        case "$q" in *'"srcPort":52000,'*) echo '{"process":"First"}';; *) echo '{"process":"Second"}';; esac"#,
    );
    let rules = json!({ "rules": [rule("process", "First", "b")] });
    let log = Arc::new(Mutex::new(Vec::new()));
    let events = log.clone();
    let config = plan(json!({ "ownerHelper": helper, "profile": rules }));
    let (engine, thread) = start(config, move |event| events.lock().unwrap().push(event));
    thread.ready.await.unwrap();
    assert!(log.lock().unwrap().is_empty());
    let (first, second) = tokio::join!(engine.tcp(from(52000), target()), engine.tcp(from(52001), target()));
    let ((first_id, first), (second_id, second)) = (first.unwrap(), second.unwrap());
    assert_eq!((first_id, port(&first)), (1, Some(12002)));
    assert_eq!((second_id, port(&second)), (2, Some(12001)));
    // 域名查询和核验共用同一串请求号。
    let reply = engine.dns(&query("app.test", A, 7)).await.unwrap();
    assert_eq!(word(&reply, 0), 7);
    assert!(engine.dns(&query("other.test", A, 7)).await.is_none());
    assert!(!engine.verify(12001, 52000).await, "没有登记监听进程时一律不通过");
    assert_eq!(engine.tcp(from(52000), target()).await.unwrap().0, 5);
    engine.report(Report { id: 1, port: 12002, success: true, latency_ms: 3, unavailable: false });
    drop(engine);
    let _ = thread.stopped.await;
    let events = log.lock().unwrap();
    assert_eq!(events.len(), 4);
    let result = json!({ "event": "result", "id": 1, "entryID": "b", "success": true, "latencyMs": 3 });
    assert_eq!(*events.last().unwrap(), result);
    let log = json!(*events).to_string();
    for private in ["First", "Second", "Unknown", "192.0"] {
        assert!(!log.contains(private), "{private}");
    }
}

#[tokio::test]
async fn an_invalid_configuration_never_becomes_ready() {
    let (engine, thread) = start(plan(json!({ "defaultEntry": "missing" })), |_| {});
    assert!(thread.ready.await.is_err());
    let _ = thread.stopped.await;
    assert!(engine.tcp(from(52000), target()).await.is_none());
}

/// 引擎停在一次事件里，等同于正在编译。此时请求按期限和队列容量拒绝，不会越积越多。
#[tokio::test(start_paused = true)]
async fn a_busy_engine_refuses_by_deadline_and_queue_capacity() {
    let (entered, mut busy) = unbounded_channel();
    let (release, gate) = mpsc::channel::<()>();
    let (engine, thread) = start(plan(json!({})), move |_| {
        entered.send(()).unwrap();
        let _ = gate.recv();
    });
    thread.ready.await.unwrap();
    let started = Instant::now();
    let mut first = pin!(engine.tcp(from(52000), target()));
    assert!(poll!(&mut first).is_pending());
    busy.recv().await.unwrap();
    assert!(first.await.is_none());
    assert_eq!(started.elapsed(), DEADLINE);
    assert_eq!(DEADLINE, Duration::from_secs(15));

    let mut waiting = pin!(join_all((0..QUEUE).map(|_| engine.tcp(from(52000), target()))));
    assert!(poll!(&mut waiting).is_pending());
    assert_eq!(engine.tcp(from(52000), target()).now_or_never(), Some(None));
    assert_eq!(engine.dns(&query("app.test", A, 1)).now_or_never(), Some(None));
    assert_eq!(engine.verify(12001, 52000).now_or_never(), Some(false));
    assert_eq!(QUEUE, 1024);
    resume();
    drop(release);
    assert!(waiting.await.iter().all(|answer| port(&answer.as_ref().unwrap().1) == Some(12001)));
}

/// 热更新期间一条连接被应用取消，排队中的另一条等到超时，其余 DNS 查询也已撤回。
#[tokio::test(start_paused = true)]
async fn abandoned_requests_neither_rotate_the_group_nor_allocate_addresses() {
    let folder = Folder::new();
    let config = plan(json!({
        "profilePath": folder.file("profile"),
        "defaultEntry": "group:pair", "groups": [{"id": "pair", "mode": "balance", "members": ["a", "b"]}],
        "dns": {"poolSize": 256},
    }));
    let (events, mut log) = unbounded_channel();
    let (release, gate) = mpsc::channel::<()>();
    let (engine, thread) = start(config, move |event| {
        let updating = event["event"] == "profile";
        events.send(event).unwrap();
        if updating {
            let _ = gate.recv();
        }
    });
    thread.ready.await.unwrap();
    folder.publish("profile", r#"{"mode":"proxy","rules":[]}"#);
    let mut first = Box::pin(engine.tcp(from(52000), target()));
    assert!(poll!(&mut first).is_pending());
    assert_eq!(log.recv().await.unwrap()["event"], "profile");
    drop(first);
    for id in 0..256 {
        let packet = query(&format!("{id}.app.test"), A, id);
        assert!(engine.dns(&packet).now_or_never().is_none());
    }
    assert!(engine.tcp(from(52001), target()).await.is_none());
    resume();
    drop(release);
    let (id, action) = engine.tcp(from(52002), target()).await.unwrap();
    assert_eq!(log.recv().await.unwrap()["id"], id);
    assert_eq!(port(&action), Some(12001));
    let live = engine.dns(&query("live.app.test", A, 300)).await.unwrap();
    assert!(address(&live).is_some());
}

/// 等待归属的请求占满名额之后，其余的留在队列里。
#[tokio::test]
async fn at_most_256_requests_are_in_progress() {
    let folder = Folder::new();
    let helper = folder.helper(r#"echo >> "$0.log""#);
    let rules = json!({ "rules": [rule("process", "Demo", "b")] });
    let (engine, thread) = start(plan(json!({ "ownerHelper": helper, "profile": rules })), |_| {});
    thread.ready.await.unwrap();
    let asked = || fs::read(folder.file("helper.log")).map_or(0, |log| log.len());
    let watch = async {
        while asked() < CONCURRENCY {
            sleep(Duration::from_millis(5)).await;
        }
        sleep(Duration::from_millis(100)).await;
        assert_eq!(asked(), 256);
    };
    let requests = join_all((0..300).map(|_| engine.tcp(from(52000), target())));
    let (answers, ()) = tokio::join!(requests, watch);
    // 助手一直不应答，这一代作废之后才轮到其余的请求。
    assert!(answers.iter().all(|answer| answer.as_ref().unwrap().1 == Action::Reject));
}

/// 句柄全部丢弃之后线程结束，不理会管道关闭的助手也已经被终止。
#[tokio::test]
async fn dropping_every_handle_ends_the_thread_and_the_helper() {
    let folder = Folder::new();
    let helper = folder.helper(r#"echo $$ > "$0.pid"; echo '{"process":"Demo"}'; exec sleep 1000"#);
    let rules = json!({ "rules": [rule("process", "Demo", "b")] });
    let (engine, thread) = start(plan(json!({ "ownerHelper": helper, "profile": rules })), |_| {});
    thread.ready.await.unwrap();
    let another = engine.clone();
    assert_eq!(port(&engine.tcp(from(52000), target()).await.unwrap().1), Some(12002));
    drop(engine);
    let mut stopped = thread.stopped;
    sleep(Duration::from_millis(50)).await;
    assert!(poll!(&mut stopped).is_pending(), "还有一个句柄在使用");
    drop(another);
    let _ = stopped.await;
    assert_helper_stopped(&folder).await;
}

/// 归属助手读满所有并发名额后挂起，不再读管道，也不响应 EOF。此时应用撤回全部请求。
async fn abandon_full_engine(folder: &Folder) -> (Engine, oneshot::Receiver<()>) {
    let helper = folder.helper(&format!(
        r#"n=$((n + 1))
        if [ "$n" = {CONCURRENCY} ]; then
            echo $$ > "$0.pid"
            exec sleep 1000
        fi"#
    ));
    let rules = json!({ "rules": [rule("process", "Demo", "b")] });
    let (engine, thread) = start(plan(json!({ "ownerHelper": helper, "profile": rules })), |_| {});
    thread.ready.await.unwrap();
    let full = async {
        while !fs::metadata(folder.file("helper.pid")).is_ok_and(|meta| meta.len() > 0) {
            sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        _ = join_all((0..=CONCURRENCY).map(|_| engine.tcp(from(52000), target()))) => panic!("助手未收到全部查询"),
        () = full => {}
    }
    (engine, thread.stopped)
}

#[tokio::test]
async fn cancelling_in_flight_requests_frees_capacity_before_the_helper_times_out() {
    let folder = Folder::new();
    let (engine, stopped) = abandon_full_engine(&folder).await;
    let packet = query("app.test", A, 1);
    let answer = timeout(Duration::from_secs(1), engine.dns(&packet)).await;
    drop(engine);
    let _ = stopped.await;
    assert_helper_stopped(&folder).await;
    assert!(answer.expect("已撤回的请求仍占用全部名额").is_some());
}

#[tokio::test]
async fn a_full_engine_stops_before_the_stack_exits() {
    let folder = Folder::new();
    let (engine, stopped) = abandon_full_engine(&folder).await;
    drop(engine);
    let ended = timeout(Duration::from_secs(1), stopped).await.is_ok();
    assert_helper_stopped(&folder).await;
    assert!(ended, "引擎线程在协议栈退出时仍在等待助手");
}

async fn assert_helper_stopped(folder: &Folder) {
    let pid = fs::read_to_string(folder.file("helper.pid")).unwrap().trim().parse().unwrap();
    // 收回时没有结果说明仍在运行；其他运行时可能已经代为收回。
    let running = || matches!(waitpid(Pid::from_raw(pid), WaitOptions::NOHANG), Ok(None));
    let started = Instant::now();
    while running() {
        assert!(started.elapsed() < Duration::from_secs(5), "助手仍在运行");
        sleep(Duration::from_millis(5)).await;
    }
}
