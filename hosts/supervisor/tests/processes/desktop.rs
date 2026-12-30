//! 桌面监管：启动交接、归属核对、快照与事件、检查的转发和撤销。

use crate::{
    kernel,
    support::{Fixture, alive, eventually, kill, recorded_pid, running},
};
use rustix::process::{Pid, Signal, kill_process, test_kill_process};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::{fs::FileTypeExt, net::UnixListener},
    path::PathBuf,
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, UnixStream},
    process::{Child, Command},
};
use wataru_base::{Abort, Fault, clock::within};
use wataru_process::{instance, ipc};
use wataru_supervisor::{Command as Control, Exit, Launch, Role, Work, command, launch};

fn kinds(snapshot: &Value) -> Vec<&str> {
    snapshot["events"].as_array().unwrap().iter().map(|event| event["kind"].as_str().unwrap()).collect()
}

/// 交给监管进程的启动资料。
fn request(launch: &Launch) -> Value {
    json!({
        "stateDir": launch.state_dir, "requestID": launch.request_id, "routeID": launch.route_id,
        "configRevision": launch.config_revision, "work": launch.work,
    })
}

/// 由测试扮演启动方，逐步完成交接。
pub struct Starter {
    child: Child,
    parent: Option<(ipc::Sender, ipc::Receiver)>,
}

impl Starter {
    pub fn spawn(fixture: &Fixture) -> Self {
        let ((sender, receiver), channel) = ipc::pair().unwrap();
        let child = Command::new(kernel().program)
            .arg("supervise")
            .current_dir(&fixture.root)
            .env(ipc::ENV, "stdin")
            .stdin(channel)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Self { child, parent: Some((sender, receiver)) }
    }

    fn pid(&self) -> u32 {
        self.child.id().unwrap()
    }

    pub fn send(&self, message: Value) {
        self.parent.as_ref().unwrap().0.send(&message);
    }

    pub async fn receive(&mut self) -> Value {
        self.parent.as_mut().unwrap().1.recv().await.expect("监管进程没有答复")
    }

    fn submit(&self, launch: &Launch) {
        self.send(request(launch));
    }

    pub async fn offer(&mut self, launch: &Launch) -> Value {
        self.submit(launch);
        self.receive().await["offer"].take()
    }

    async fn claim(&mut self, launch: &Launch) -> Value {
        let offer = self.offer(launch).await;
        self.send(json!({"accept": offer}));
        let data = self.receive().await["data"].take();
        assert_eq!(data["state"], "listening");
        data
    }

    /// 断开父通道，相当于启动方退出。
    fn leave(&mut self) {
        self.parent = None;
    }

    pub async fn exit_code(mut self) -> Option<i32> {
        self.child.wait().await.unwrap().code()
    }
}

pub async fn a_long_state_path_can_be_taken_over() {
    let mut fixture = Fixture::new();
    fixture.state = [&"state directory ".repeat(7)[..111]; 5].iter().collect::<PathBuf>();
    fixture.state = fixture.root.join(&fixture.state);
    assert!(fixture.state.as_os_str().len() > 512);
    fs::create_dir_all(&fixture.state).unwrap();
    let own = std::process::id().to_string();
    fs::write(fixture.file("client.pid"), &own).unwrap();
    let owner = fixture.owner("client");
    let args: Vec<_> = owner.iter().map(String::as_str).chain(["--stop"]).collect();
    let stopped = fixture.daemon(&args).await;
    assert_eq!((stopped.code, stopped.text.as_str()), (Some(0), "client 未运行\n"));
    assert!(fixture.files().is_empty());

    fs::write(fixture.file("client.pid"), &own).unwrap();
    let live = fixture.launch().await;
    assert_eq!(fixture.snapshot().await["supervisorID"], live["supervisorID"]);
    assert_eq!(fixture.stop(&live).await.unwrap()["state"], "absent");
    fixture.finish().await;
}

pub async fn a_cleaner_excludes_new_instances_until_it_ends() {
    let fixture = Fixture::new();
    let pid_file = fixture.file("client.pid");
    let own = std::process::id();
    let start = async || launch(&kernel(), fixture.start(json!({})), &Abort::new()).await;
    for crash in [false, true] {
        fs::write(&pid_file, own.to_string()).unwrap();
        if crash {
            // 清理者持锁期间被强制结束，锁由系统释放。
            let mut cleaner = Command::new(kernel().program)
                .args(["hold-cleanup", pid_file.to_str().unwrap(), &own.to_string()])
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut line = String::new();
            BufReader::new(cleaner.stdout.take().unwrap()).read_line(&mut line).await.unwrap();
            assert!(start().await.unwrap_err().unknown);
            cleaner.kill().await.unwrap();
        } else {
            let refused = async || {
                assert!(start().await.unwrap_err().unknown);
                Ok(false)
            };
            instance::clear_stale(&pid_file, own, refused).await.unwrap();
        }
        assert!(fixture.log("client").contains("监管状态正在清理，请重新查询"));
        assert!(!fixture.files().iter().any(|name| name.ends_with(".lock")));
        let live = start().await.unwrap();
        assert_eq!(fixture.snapshot().await["supervisorID"], live["supervisorID"]);
        assert_eq!(fixture.stop(&live).await.unwrap()["state"], "absent");
    }
    fixture.finish().await;
}

/// 记录可见而通道不可连接时，并发的启动者会把实例当作失效记录接管。
#[cfg(target_os = "linux")]
pub async fn a_record_is_only_visible_while_its_channel_exists() {
    use rustix::fs::inotify::{CreateFlags, ReadFlags, Reader, WatchFlags, add_watch, init};
    let fixture = Fixture::new();
    let watch = init(CreateFlags::NONBLOCK).unwrap();
    add_watch(&watch, &fixture.state, WatchFlags::CREATE | WatchFlags::DELETE).unwrap();
    let live = fixture.launch().await;
    fixture.stop(&live).await.unwrap();
    eventually("进程退出", async || (!alive(live["pid"].as_u64().unwrap() as u32)).then_some(())).await;
    let mut buffer = [std::mem::MaybeUninit::uninit(); 4096];
    let mut reader = Reader::new(watch, &mut buffer);
    let mut changes = Vec::new();
    while let Ok(event) = reader.next() {
        let name = event.file_name().unwrap().to_str().unwrap().to_owned();
        if name.ends_with(".pid") || name.ends_with(".sock") {
            changes.push((event.events().contains(ReadFlags::CREATE), name.ends_with(".pid")));
        }
    }
    let (created, removed, socket, record) = (true, false, false, true);
    assert_eq!(changes, [(created, socket), (created, record), (removed, record), (removed, socket)]);
    fixture.finish().await;
}

/// 在状态目录留下一个没有监听者的套接字。
fn leave_socket(fixture: &Fixture, pid: u32) -> PathBuf {
    // 绑定时用短路径，绕开套接字地址的长度上限。
    let short = std::env::temp_dir().join(format!("{pid}.sock"));
    let _ = fs::remove_file(&short);
    drop(UnixListener::bind(&short).unwrap());
    let socket = fixture.file(&format!(".wataru-{pid}.sock"));
    fs::rename(&short, &socket).unwrap();
    assert!(fs::symlink_metadata(&socket).unwrap().file_type().is_socket());
    socket
}

pub async fn a_live_instance_survives_the_cleanup_of_another_roles_record() {
    for existed in [false, true] {
        let fixture = Fixture::new();
        let mut owner = Starter::spawn(&fixture);
        let pid = owner.pid();
        let stale = fixture.file("server.pid");
        fs::write(&stale, pid.to_string()).unwrap();
        let socket = existed.then(|| leave_socket(&fixture, pid));
        let mut live = Value::Null;
        let query = async || {
            assert!(instance::is_absent(&instance::connect(&stale, pid).unwrap_err()));
            // 旧查询完成之后、清理之前，同一 PID 的监管者在同一目录中为另一角色开始监听。
            if let Some(socket) = &socket {
                fs::rename(socket, fixture.file("old.sock")).unwrap();
            }
            live = owner.claim(&fixture.start(json!({}))).await;
            Ok(false)
        };
        instance::clear_stale(&stale, pid, query).await.unwrap();
        assert!(!stale.exists());
        assert_eq!(fixture.snapshot().await["supervisorID"], live["supervisorID"]);
        assert_eq!(fixture.stop(&live).await.unwrap()["state"], "absent");
        assert_eq!(owner.exit_code().await, Some(0));
        let _ = fs::remove_file(fixture.file("old.sock"));
        fixture.finish().await;
    }
}

pub async fn a_reused_pid_that_answers_again_is_not_cleared() {
    let fixture = Fixture::new();
    let live = fixture.launch().await;
    let pid = live["pid"].as_u64().unwrap() as u32;
    // 第一次查询判定失效之后，复核时已有监管者应答。
    let answered = async || {
        let owner = fixture.owner("client");
        let args: Vec<_> = owner.iter().map(String::as_str).chain(["--status"]).collect();
        Ok(fixture.daemon(&args).await.code == Some(0))
    };
    let refused = instance::clear_stale(&fixture.file("client.pid"), pid, answered).await.unwrap_err();
    assert_eq!(refused.to_string(), "监管状态已变化，请重新查询");
    assert_eq!(fixture.snapshot().await["supervisorID"], live["supervisorID"]);
    fixture.stop(&live).await.unwrap();
    fixture.finish().await;
}

pub async fn records_sharing_a_socket_are_cleared_one_at_a_time() {
    let fixture = Fixture::new();
    let own = std::process::id();
    let (client, server) = (fixture.file("client.pid"), fixture.file("server.pid"));
    fs::write(&client, own.to_string()).unwrap();
    fs::write(&server, own.to_string()).unwrap();
    let socket = leave_socket(&fixture, own);
    let nested = async || {
        let refused = instance::clear_stale(&client, own, async || Ok(false)).await.unwrap_err();
        assert_eq!(refused.to_string(), "监管状态正在清理，请重新查询");
        assert!(socket.exists());
        Ok(false)
    };
    instance::clear_stale(&server, own, nested).await.unwrap();
    assert_eq!(fixture.files(), ["client.pid"]);
    // 其他用例此刻派生的进程在执行之前短暂带有本进程的描述符，锁要等它们放手。
    eventually("锁已释放", async || instance::clear_stale(&client, own, async || Ok(false)).await.ok()).await;
    assert!(fixture.files().is_empty());
}

pub async fn a_record_rewritten_during_cleanup_is_kept() {
    let fixture = Fixture::new();
    let own = std::process::id();
    let pid_file = fixture.file("client.pid");
    for next in [own, own + 1] {
        fs::write(&pid_file, own.to_string()).unwrap();
        let rewrite = async || {
            if next == own {
                fs::remove_file(&pid_file)?;
            }
            fs::write(&pid_file, next.to_string())?;
            Ok(false)
        };
        let refused = instance::clear_stale(&pid_file, own, rewrite).await.unwrap_err();
        assert_eq!(refused.to_string(), "监管状态已变化，请重新查询");
        assert_eq!(recorded_pid(&pid_file), Some(next));
        assert_eq!(fixture.files(), ["client.pid"]);
    }
    fs::remove_file(pid_file).unwrap();
}

pub async fn losing_the_launcher_during_the_first_query_cancels_the_start() {
    let fixture = Fixture::new();
    let own = std::process::id();
    fs::write(fixture.file("client.pid"), own.to_string()).unwrap();
    // 记录对应的监听者只接受连接，从不应答，监管进程因此停在查询上。
    let short = std::env::temp_dir().join(format!("busy-{own}.sock"));
    let _ = fs::remove_file(&short);
    let silent = tokio::net::UnixListener::bind(&short).unwrap();
    fs::rename(&short, fixture.file(&format!(".wataru-{own}.sock"))).unwrap();
    let mut starter = Starter::spawn(&fixture);
    starter.submit(&fixture.start(json!({})));
    let (query, _) = silent.accept().await.unwrap();
    let began = std::time::Instant::now();
    starter.leave();
    assert_eq!(starter.exit_code().await, Some(1));
    assert!(began.elapsed() < Duration::from_secs(6), "没有人等待结果，不必等到查询期限");
    drop(query);
    assert!(fixture.workers().is_empty(), "不能转为独立运行的监听");
    assert_eq!(recorded_pid(&fixture.file("client.pid")), Some(own));
}

pub async fn instances_are_independent_and_requests_name_their_generation() {
    let (a, b) = (Fixture::new(), Fixture::new());
    let nothing = a.snapshot().await;
    assert_eq!(nothing, json!({"state": "absent", "seq": 0, "restartCount": 0, "events": [], "gap": false}));
    assert!(a.files().is_empty(), "查询不创建文件");
    let (first, second) = tokio::join!(a.launch(), b.launch());
    assert_ne!(first["supervisorID"], second["supervisorID"]);
    assert_ne!(first["boundPort"], second["boundPort"]);
    assert_eq!(first["state"], "listening");
    assert_eq!((&first["boundAddress"], &first["boundFamily"]), (&json!("127.0.0.1"), &json!("IPv4")));
    assert_eq!(first["metrics"]["activeCount"], 0);
    assert_eq!((&first["requestID"], &first["routeID"]), (&json!("start-1"), &json!("route-1")));
    assert_eq!(kinds(&first), ["service.starting", "service.listening"]);
    for event in first["events"].as_array().unwrap() {
        assert_eq!((&event["supervisorID"], &event["runID"]), (&first["supervisorID"], &first["runID"]));
        assert_eq!((&event["source"], &event["routeID"]), (&json!("daemon"), &json!("route-1")));
        assert!(event["at"].as_str().unwrap().ends_with('Z') && event["at"].as_str().unwrap().len() == 24);
    }
    let [worker] = &a.workers()[..] else { panic!("应当只有一个入口") };
    assert_eq!((&worker["supervised"], &worker["desktop"], &worker["args"]), (&json!("1"), &json!("1"), &json!([])));
    assert_eq!((&worker["pid"], &worker["supervisor"]), (&first["childPID"], &first["pid"]));

    let since =
        |fixture: &Fixture, cursor: &Value| Control { cursor: Some(cursor.clone()), ..fixture.control("snapshot") };
    let (current, other) = tokio::join!(a.send(since(&a, &first["cursor"])), b.send(since(&b, &second["cursor"])));
    let (current, other) = (current.unwrap(), other.unwrap());
    assert_eq!((&current["runID"], &current["events"]), (&first["runID"], &json!([])));
    assert_eq!(other["runID"], second["runID"]);
    assert!(current["seq"].as_u64() > first["seq"].as_u64());

    for (field, value) in [
        ("supervisorID", second["supervisorID"].clone()),
        ("runID", second["runID"].clone()),
        ("routeID", json!("another")),
        ("configRevision", json!("another")),
        ("state", json!("backoff")),
    ] {
        let mut expected = first.clone();
        expected[field] = value;
        let refused = a.stop(&expected).await.unwrap_err();
        assert_eq!((refused.code(), refused.unknown), ("ERR_CONFLICT", false), "{field}");
        assert_eq!(refused.to_string(), "监听状态已变化，请刷新后再试");
    }
    let again = launch(&kernel(), a.start(json!({})), &Abort::new()).await.unwrap_err();
    assert_eq!((again.code(), again.unknown), ("ERR_STARTUP", true));
    assert!(a.log("client").contains("已有守护进程在运行"));
    assert_eq!(a.snapshot().await["runID"], first["runID"]);

    let stopped = a.stop(&first).await.unwrap();
    assert_eq!(stopped["state"], "absent");
    assert!(!alive(first["childPID"].as_u64().unwrap() as u32));
    let read = a.send(since(&a, &current["cursor"])).await.unwrap();
    assert_eq!(read["gap"], false);
    assert_eq!(kinds(&read), ["service.stopping", "service.stopped"]);
    assert_eq!(a.send(since(&a, &read["cursor"])).await.unwrap()["events"], json!([]));
    let gone = a.stop(&first).await.unwrap_err();
    assert_eq!((gone.code(), gone.to_string().as_str()), ("ERR_CONFLICT", "监听已停止，请刷新后再试"));
    assert_eq!(b.snapshot().await["runID"], second["runID"]);
    b.stop(&second).await.unwrap();
    a.finish().await;
    b.finish().await;
}

pub async fn a_late_stop_cannot_reach_the_next_generation() {
    let fixture = Fixture::new();
    let first = fixture.launch().await;
    kill(first["childPID"].as_u64().unwrap());
    let waiting = fixture.until("退避", |now| now["state"] == "backoff").await;
    for field in ["supervisorID", "runID", "routeID", "configRevision"] {
        assert_eq!(waiting[field], first[field], "{field}");
    }
    assert_eq!(waiting["restartCount"], 1);
    assert_eq!((&waiting["lastExit"]["signal"], &waiting["lastExit"]["code"]), (&json!("SIGKILL"), &Value::Null));
    assert!(waiting["retryAt"].is_string());
    for absent in ["boundPort", "boundAddress", "listeningSince", "childPID", "metrics"] {
        assert!(waiting.get(absent).is_none(), "{absent}");
    }
    let next = fixture.until("重新监听", |now| now["state"] == "listening").await;
    assert_ne!(next["runID"], first["runID"]);
    assert_eq!(next["supervisorID"], first["supervisorID"]);
    assert!(next.get("retryAt").is_none());
    for late in [&first, &waiting] {
        assert_eq!(fixture.stop(late).await.unwrap_err().code(), "ERR_CONFLICT");
    }
    assert_eq!(fixture.snapshot().await["runID"], next["runID"]);
    kill(next["childPID"].as_u64().unwrap());
    let again = fixture.until("再次退避", |now| now["state"] == "backoff").await;
    // 两次退避的状态相同，仍不能混为一谈。
    assert_eq!(fixture.stop(&waiting).await.unwrap_err().code(), "ERR_CONFLICT");
    assert_eq!(fixture.stop(&again).await.unwrap()["state"], "absent");
    assert_eq!(fixture.workers().len(), 2, "停止之后不再拉起");
    fixture.finish().await;
}

pub async fn a_failed_first_listen_keeps_its_code_and_is_not_retried() {
    let fixture = Fixture::new();
    let busy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = busy.local_addr().unwrap().port();
    let start = fixture.start_with(fixture.setup(port, json!({})));
    let refused = launch(&kernel(), start, &Abort::new()).await.unwrap_err();
    assert_eq!((refused.code(), refused.unknown), ("EADDRINUSE", false));
    assert_eq!(refused.to_string(), "本地监听端口已被占用");
    let current = fixture.snapshot().await;
    assert_eq!(current["state"], "absent");
    let expected = ["service.starting", "service.failed", "service.exited", "service.stopping", "service.stopped"];
    assert_eq!(kinds(&current), expected);
    assert_eq!(current["events"][1]["code"], "EADDRINUSE");
    // 其他原因原样带回，由控制台按错误码说明。
    for code in ["ERR_SELF", "EADDRNOTAVAIL"] {
        let refused = launch(&kernel(), fixture.start(json!({"fail": code})), &Abort::new()).await.unwrap_err();
        assert_eq!((refused.code(), refused.unknown), (code, false));
        assert_eq!(refused.to_string(), "后台启动失败，请查看日志");
    }
    assert_eq!(fixture.workers().len(), 3);
    fixture.finish().await;
}

pub async fn a_start_is_refused_before_anything_is_created() {
    let fixture = Fixture::new();
    let state = fixture.file("entry");
    let request = |change: fn(&mut Launch)| {
        let mut launch = Launch { state_dir: state.clone(), ..fixture.start(json!({})) };
        change(&mut launch);
        launch
    };
    let missing = "缺少启动请求或配置标识";
    for (change, message) in [
        ((|launch| launch.request_id.clear()) as fn(&mut Launch), missing),
        (|launch| launch.config_revision.clear(), missing),
        (|launch| launch.route_id.clear(), "启动线路与所选线路不一致"),
        (|launch| launch.route_id = "other".into(), "启动线路与所选线路不一致"),
    ] {
        let refused = launch(&kernel(), request(change), &Abort::new()).await.unwrap_err();
        assert_eq!((refused.code(), refused.to_string().as_str()), ("ERR_CONFIG", message));
    }
    let signal = Abort::new();
    signal.abort(Fault::aborted("离开"));
    let cancelled = launch(&kernel(), request(|_| {}), &signal).await.unwrap_err();
    assert_eq!((cancelled.code(), cancelled.to_string().as_str()), ("ABORT_ERR", "操作已取消"));
    assert!(!state.exists());
}

pub async fn a_cancelled_or_abandoned_start_leaves_nothing() {
    let fixture = Fixture::new();
    let signal = Abort::new();
    let cancel = async {
        eventually("入口启动", async || fixture.workers().pop()).await;
        signal.abort(Fault::aborted("用户取消"));
    };
    let start = fixture.start(json!({"mute": true}));
    let kernel = kernel();
    let (cancelled, ()) = tokio::join!(launch(&kernel, start, &signal), cancel);
    let cancelled = cancelled.unwrap_err();
    assert_eq!((cancelled.code(), cancelled.unknown), ("ABORT_ERR", false));
    // 返回之前监管进程已经收尾、退出并回收。
    let supervisor = fixture.workers()[0]["supervisor"].as_u64().unwrap() as i32;
    assert!(test_kill_process(Pid::from_raw(supervisor).unwrap()).is_err());
    assert_eq!(fixture.files(), ["client.events.ndjson", "client.log"]);
    assert_eq!(fixture.snapshot().await["state"], "absent");

    let mut starter = Starter::spawn(&fixture);
    let offer = starter.offer(&fixture.start(json!({}))).await;
    let pending = fixture.snapshot().await;
    assert_eq!((&pending["runID"], &pending["state"]), (&offer["runID"], &json!("starting")));
    assert!(pending.get("boundPort").is_none());
    assert!(!kinds(&pending).contains(&"service.listening"));
    // 尚未认领的实例只能由启动方撤销。
    assert_eq!(fixture.stop(&pending).await.unwrap_err().code(), "ERR_CONFLICT");
    starter.leave();
    starter.exit_code().await;
    assert_eq!(fixture.snapshot().await["state"], "absent");

    // 认领之后、入口交出样本之前离开，同样要收回。
    let mut starter = Starter::spawn(&fixture);
    let offer = starter.offer(&fixture.start(json!({"samples": 0}))).await;
    starter.send(json!({"accept": offer}));
    eventually("首次采样", async || fixture.received("sample").pop()).await;
    starter.leave();
    starter.exit_code().await;
    assert_eq!(fixture.snapshot().await["state"], "absent");
    fixture.finish().await;
}

/// 首次采样后暂停轮询启动 future。按需让监管者独立交接，把最终回执留在缓冲区。
async fn pause_launch(
    fixture: &Fixture,
    signal: &Abort,
    buffered: bool,
) -> (impl Future<Output = Result<Value, Fault>>, Value) {
    let gate = fixture.root.join("sample");
    let signal = signal.clone();
    let start = fixture.start(if buffered { json!({"sampleGate": gate}) } else { json!({"samples": 0}) });
    let mut pending = Box::pin(async move { launch(&kernel(), start, &signal).await });
    tokio::select! {
        reply = &mut pending => panic!("首次采样前就得到了回执：{reply:?}"),
        _ = eventually("首次采样", async || fixture.received("sample").pop()) => {}
    }
    let current = if buffered {
        fs::write(gate, "").unwrap();
        fixture.until("完成交接", |now| now["state"] == "listening").await
    } else {
        fixture.snapshot().await
    };
    (pending, current)
}

/// 启动方还没读取最终回执时，监管者已经可能在重拉入口，甚至已被另一启动请求替换。
pub async fn cancellation_wins_over_a_buffered_launch_reply() {
    for replace in [false, true] {
        let fixture = Fixture::new();
        let signal = Abort::new();
        let (pending, first) = pause_launch(&fixture, &signal, true).await;
        let next = if replace {
            fixture.stop(&first).await.unwrap();
            let other = Launch { request_id: "other".into(), ..fixture.start(json!({})) };
            launch(&kernel(), other, &Abort::new()).await.unwrap()
        } else {
            kill(first["childPID"].as_u64().unwrap());
            fixture.until("自动重启", |now| now["state"] == "listening" && now["runID"] != first["runID"]).await
        };
        assert_eq!(next["supervisorID"] != first["supervisorID"], replace);
        signal.abort(Fault::aborted("用户取消"));
        let cancelled = pending.await.unwrap_err();
        assert_eq!((cancelled.code(), cancelled.unknown), ("ABORT_ERR", false));
        let current = fixture.snapshot().await;
        if replace {
            assert_eq!(current["runID"], next["runID"], "不能停止别的启动请求");
            fixture.stop(&next).await.unwrap();
        } else {
            assert_eq!(current["state"], "absent", "取消回执前必须收回自动重启的一代");
        }
        fixture.finish().await;
    }
}

/// 只推进本进程中的启动期限，不让下一阶段的回收期限也随之跳过。
async fn expire_startup() {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(16)).await;
    tokio::time::resume();
}

pub async fn failed_cleanup_overrides_cancellation_and_timeout() {
    for (buffered, timeout) in [(false, false), (true, false), (false, true)] {
        let fixture = Fixture::new();
        let signal = Abort::new();
        let (pending, _) = pause_launch(&fixture, &signal, buffered).await;
        // 记录已损坏，监管者退出时无法核实文件归属，不能把它当作清理成功。
        let record = fixture.file("client.pid");
        fs::write(&record, "broken").unwrap();
        if timeout {
            expire_startup().await;
        } else {
            signal.abort(Fault::aborted("用户取消"));
        }
        let fault = pending.await.unwrap_err();
        assert_eq!((fault.code(), fault.unknown), ("ERR_CONTROL", true), "{buffered} {timeout}");
        assert_eq!(fault.to_string(), "无法确认监管记录和控制通道已清理。");
        assert_eq!(fs::read_to_string(&record).unwrap(), "broken");
        fs::remove_file(record).unwrap();
        fixture.finish().await;
    }

    // 套接字路径被目录占据，保留 unlink 的实际错误码，但不得把路径带给控制台。
    let fixture = Fixture::new();
    let signal = Abort::new();
    let (pending, live) = pause_launch(&fixture, &signal, true).await;
    let socket = fixture.file(&format!(".wataru-{}.sock", live["pid"]));
    fs::remove_file(&socket).unwrap();
    fs::create_dir(&socket).unwrap();
    let expected = Fault::from(fs::remove_file(&socket).unwrap_err());
    signal.abort(Fault::aborted("用户取消"));
    let fault = pending.await.unwrap_err();
    assert_eq!((fault.code(), fault.unknown), (expected.code(), true));
    assert_eq!(fault.to_string(), "无法确认监管记录和控制通道已清理。");
    fs::remove_dir(socket).unwrap();
    fixture.finish().await;
}

pub async fn a_dead_supervisors_buffered_reply_cannot_confirm_start_or_cancellation() {
    for cancel in [true, false] {
        let fixture = Fixture::new();
        let signal = Abort::new();
        let (pending, live) = pause_launch(&fixture, &signal, true).await;
        kill(live["pid"].as_u64().unwrap());
        let worker = live["childPID"].as_u64().unwrap() as u32;
        eventually("入口随监管者退出", async || (!alive(worker)).then_some(())).await;
        if cancel {
            signal.abort(Fault::aborted("用户取消"));
        }
        let fault = pending.await.unwrap_err();
        assert_eq!((fault.code(), fault.unknown), ("ERR_STARTUP", true));
        let next = fixture.launch().await;
        fixture.stop(&next).await.unwrap();
        fixture.finish().await;
    }
}

pub async fn a_frozen_supervisor_cannot_block_cancellation() {
    let fixture = Fixture::new();
    let (kernel, signal) = (kernel(), Abort::new());
    let start = fixture.start(json!({"mute": true}));
    let mut pending = std::pin::pin!(launch(&kernel, start, &signal));
    let worker = tokio::select! {
        reply = &mut pending => panic!("监听前就得到了回执：{reply:?}"),
        worker = eventually("入口启动", async || fixture.workers().pop()) => worker,
    };
    let pid = Pid::from_raw(worker["supervisor"].as_i64().unwrap() as i32).unwrap();
    kill_process(pid, Signal::STOP).unwrap();
    signal.abort(Fault::aborted("用户取消"));
    tokio::time::pause();
    tokio::select! {
        biased;
        reply = &mut pending => panic!("没有等待监管者退出：{reply:?}"),
        () = tokio::time::advance(Duration::from_secs(23)) => {}
    }
    // 在宽限期内检查等待；跨过期限后，进程可能在 advance 返回前就被回收。
    assert!(test_kill_process(pid).is_ok(), "期限前监管者必须仍在运行");
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::time::resume();
    let fault = within(Duration::from_secs(3), pending).await.expect("撤销启动没有期限").unwrap_err();
    assert_eq!((fault.code(), fault.unknown), ("ERR_STARTUP", true));
    assert!(test_kill_process(pid).is_err(), "必须回收本次派生的监管者");
    let next = fixture.launch().await;
    fixture.stop(&next).await.unwrap();
    fixture.finish().await;
}

pub async fn a_lost_worker_or_a_wrong_claim_is_never_published() {
    for lost in [true, false] {
        let fixture = Fixture::new();
        let mut starter = Starter::spawn(&fixture);
        let mut offer = starter.offer(&fixture.start(json!({}))).await;
        let pending = fixture.snapshot().await;
        assert_eq!(pending["supervisorID"], offer["supervisorID"]);
        assert_eq!((&pending["runID"], &pending["state"]), (&offer["runID"], &json!("starting")));
        if lost {
            kill(pending["childPID"].as_u64().unwrap());
        } else {
            offer["runID"] = "wrong-generation".into();
        }
        starter.send(json!({"accept": offer}));
        let reply = starter.receive().await;
        assert_eq!(reply, json!({"error": {"code": "ERR_STARTUP", "unknown": true}}));
        starter.exit_code().await;
        let current = fixture.snapshot().await;
        assert_eq!(current["state"], "absent");
        let kinds = kinds(&current);
        assert!(!kinds.contains(&"service.listening") && !kinds.contains(&"service.restarting"), "{kinds:?}");
        fixture.finish().await;
    }
}

pub async fn a_worker_lost_after_the_claim_is_reported_as_unknown() {
    let fixture = Fixture::new();
    let lost = launch(&kernel(), fixture.start(json!({"exitOnSample": 44})), &Abort::new()).await.unwrap_err();
    assert_eq!((lost.code(), lost.unknown), ("ERR_STARTUP", true));
    let view = fixture.snapshot().await;
    assert_eq!(view["state"], "absent");
    assert_eq!(kinds(&view), ["service.starting", "service.exited", "service.stopping", "service.stopped"]);
    assert!(fixture.log("client").contains("子进程退出（code=44 signal=null 存活 "));
    fixture.finish().await;
}

pub async fn a_supervisor_killed_during_the_handoff_is_reported_as_unknown() {
    let fixture = Fixture::new();
    let crash = async {
        let worker = eventually("入口启动", async || fixture.workers().pop()).await;
        kill(worker["supervisor"].as_u64().unwrap());
    };
    let (kernel, signal) = (kernel(), Abort::new());
    let (lost, ()) = tokio::join!(launch(&kernel, fixture.start(json!({"mute": true})), &signal), crash);
    let lost = lost.unwrap_err();
    assert_eq!((lost.code(), lost.unknown, lost.to_string().as_str()), ("ERR_STARTUP", true, "无法确认监听结果"));
    // 入口随监管进程结束，遗留的记录不影响下一次启动。
    let live = fixture.launch().await;
    fixture.stop(&live).await.unwrap();
    fixture.finish().await;
}

pub async fn a_start_that_never_completes_times_out() {
    // 没有监听就没有提议，可以确定没有交接。
    let fixture = Fixture::new();
    let kernel = kernel();
    let freeze = async {
        eventually("入口启动", async || fixture.workers().pop()).await;
        expire_startup().await;
    };
    let signal = Abort::new();
    let (late, ()) = tokio::join!(launch(&kernel, fixture.start(json!({"mute": true})), &signal), freeze);
    let late = late.unwrap_err();
    assert_eq!((late.code(), late.unknown, late.to_string().as_str()), ("ETIMEDOUT", false, "等待后台启动超时"));
    fixture.finish().await;

    let fixture = Fixture::new();
    let freeze = async {
        eventually("首次采样", async || fixture.received("sample").pop()).await;
        expire_startup().await;
    };
    let (late, ()) = tokio::join!(launch(&kernel, fixture.start(json!({"samples": 0})), &signal), freeze);
    let late = late.unwrap_err();
    assert_eq!((late.code(), late.unknown), ("ETIMEDOUT", true));
    fixture.finish().await;
}

/// 一次检查。`replies` 由入口替身原样发回。
fn probe(fixture: &Fixture, expected: &Value, id: &str, replies: Value) -> Control {
    let probe = json!({"mode": "quick", "probeID": id, "replies": replies});
    fixture.act_on(expected, "probe", "probe", probe)
}

pub async fn leaving_a_probe_withdraws_only_that_probe() {
    let fixture = Fixture::new();
    let ready = fixture.launch().await;
    let stage = json!({"probeID": "probe-1", "caseID": "connect-1", "protocol": "CONNECT", "stage": "TCP/TLS"});
    let mut event = stage.clone();
    event["source"] = "probe".into();
    event["kind"] = "probe.stage".into();
    event["message"] = "正在检查链路".into();
    let step = json!({"type": "probeProgress", "data": stage, "event": event});
    let kernel = kernel();
    let (left, kept) = (Abort::new(), Abort::new());
    let mut progress = Vec::new();
    let first = command(&kernel, probe(&fixture, &ready, "probe-1", json!([step])), &left, |item| {
        progress.push(item);
        left.abort(Fault::aborted("离开"));
    });
    let second = command(&kernel, probe(&fixture, &ready, "probe-2", json!([])), &kept, |_| {});
    let observe = async {
        let withdrawn = eventually("撤销检查", async || fixture.received("cancel").pop()).await;
        let probes = fixture.received("probe");
        let of = |id: &str| probes.iter().find(|message| message["probe"]["probeID"] == id).unwrap()["id"].clone();
        assert_eq!(withdrawn["id"], of("probe-1"));
        // 另一次检查不受影响，仍在等入口答复。
        let current = fixture.snapshot().await;
        assert_eq!((&current["runID"], &current["metrics"]["activeCount"]), (&ready["runID"], &json!(0)));
        let event = current["events"].as_array().unwrap().last().unwrap();
        assert_eq!((&event["kind"], &event["stage"]), (&json!("probe.stage"), &json!("TCP/TLS")));
        assert_eq!((&event["probeID"], &event["caseID"]), (&json!("probe-1"), &json!("connect-1")));
        assert_eq!(event["runID"], ready["runID"]);
        assert_eq!(fixture.received("cancel").len(), 1);
        kept.abort(Fault::aborted("离开"));
        eventually("撤销第二次检查", async || (fixture.received("cancel").len() == 2).then_some(())).await;
    };
    let (first, second, ()) = tokio::join!(first, second, observe);
    assert_eq!(first.unwrap_err().code(), "ABORT_ERR");
    assert_eq!(second.unwrap_err().code(), "ABORT_ERR");
    assert_eq!(progress, [stage]);

    // 各分项的结论取自归因之后的进度。
    let item = json!({"probeID": "next", "caseID": "connect-1", "outcome": "failed", "code": "ETIMEDOUT"});
    let event = json!({"source": "probe", "kind": "probe.failed", "message": "检查失败"});
    let done = json!({"type": "probeProgress", "data": item, "event": event});
    let reply = json!([done, {"type": "probeResult", "data": {"probeID": "next", "results": []}}]);
    let result = json!({"probeID": "next", "results": [item]});
    assert_eq!(fixture.send(probe(&fixture, &ready, "next", reply)).await.unwrap(), result);
    let reply = json!([{"type": "probeResult", "error": {"code": "ERR_PROBE_CONFIG", "message": "无法执行链路检查"}}]);
    let refused = fixture.send(probe(&fixture, &ready, "bad", reply)).await.unwrap_err();
    assert_eq!((refused.code(), refused.unknown), ("ERR_PROBE_CONFIG", false));
    assert_eq!(refused.to_string(), "无法执行链路检查");
    fixture.stop(&ready).await.unwrap();
    fixture.finish().await;
}

pub async fn requests_waiting_for_a_lost_worker_are_answered() {
    let fixture = Fixture::new();
    let kernel = kernel();
    let start = fixture.start(json!({"samples": 1}));
    let ready = launch(&kernel, start, &Abort::new()).await.unwrap();
    let crash = async {
        eventually("请求送达入口", async || {
            (fixture.received("sample").len() == 2 && !fixture.received("probe").is_empty()).then_some(())
        })
        .await;
        kill(ready["childPID"].as_u64().unwrap());
    };
    let waiting = fixture.send(probe(&fixture, &ready, "lost", json!([])));
    let (snapshot, probe, ()) = tokio::join!(fixture.snapshot(), waiting, crash);
    assert_eq!((&snapshot["state"], snapshot.get("metrics")), (&json!("backoff"), None));
    let lost = probe.unwrap_err();
    assert_eq!((lost.code(), lost.unknown, lost.to_string().as_str()), ("ERR_WORKER_EXIT", false, "客户端已退出"));
    assert_eq!(fixture.stop(&snapshot).await.unwrap()["state"], "absent");
    fixture.finish().await;
}

pub async fn a_probe_in_flight_is_answered_when_the_instance_stops() {
    let fixture = Fixture::new();
    let ready = fixture.launch().await;
    let stop = async {
        eventually("检查送达入口", async || fixture.received("probe").pop()).await;
        fixture.stop(&ready).await.unwrap()
    };
    let (interrupted, stopped) = tokio::join!(fixture.send(probe(&fixture, &ready, "late", json!([]))), stop);
    let interrupted = interrupted.unwrap_err();
    assert_eq!((interrupted.code(), interrupted.unknown), ("ERR_WORKER_EXIT", false));
    assert_eq!(stopped["state"], "absent");
    fixture.finish().await;
}

pub async fn a_missing_sample_does_not_hide_the_instance() {
    let fixture = Fixture::new();
    let ready = launch(&kernel(), fixture.start(json!({"samples": 1})), &Abort::new()).await.unwrap();
    let snapshot = fixture.snapshot().await;
    assert_eq!((&snapshot["state"], &snapshot["runID"]), (&json!("listening"), &ready["runID"]));
    assert_eq!(snapshot["boundPort"], ready["boundPort"]);
    assert!(snapshot.get("metrics").is_none(), "没有采样不等于计数为零");
    fixture.stop(&ready).await.unwrap();
    fixture.finish().await;
}

pub async fn a_command_line_instance_refuses_desktop_requests() {
    let fixture = Fixture::new();
    let owner = fixture.owner("client");
    let log = fixture.file("client.log").into_os_string().into_string().unwrap();
    let worker = fixture.worker(0, json!({}));
    let own: Vec<_> = owner.iter().map(String::as_str).collect();
    let args: Vec<_> = own.iter().copied().chain(["--log", &log, "--detach", "--"]).collect();
    let args: Vec<_> = args.into_iter().chain(worker.iter().map(String::as_str)).collect();
    let started = fixture.daemon(&args).await;
    let refused = fixture.send(fixture.control("snapshot")).await.unwrap_err();
    assert_eq!((refused.code(), refused.unknown), ("ERR_CONTROL", true));
    let status: Vec<_> = own.iter().copied().chain(["--status"]).collect();
    assert_eq!(running(&fixture.daemon(&status).await.text), running(&started.text));
    let stop: Vec<_> = own.iter().copied().chain(["--stop"]).collect();
    assert_eq!(fixture.daemon(&stop).await.code, Some(0));
    fixture.finish().await;
}

/// 命令行也能查询和停止桌面实例。
pub async fn a_desktop_instance_answers_the_command_line() {
    let fixture = Fixture::new();
    let live = fixture.launch().await;
    let owner = fixture.owner("client");
    let run = async |action: &str| {
        let args: Vec<_> = owner.iter().map(String::as_str).chain([action]).collect();
        fixture.daemon(&args).await
    };
    let (port, daemon, worker) = running(&run("--status").await.text);
    assert_eq!(json!([port, daemon, worker]), json!([live["boundPort"], live["pid"], live["childPID"]]));
    assert_eq!(run("--stop").await.text, "client 已停止\n");
    assert_eq!(kinds(&fixture.snapshot().await).last(), Some(&"service.stopped"));
    fixture.finish().await;
}

pub async fn an_unrecognized_reply_is_not_an_absent_instance() {
    let fixture = Fixture::new();
    let own = std::process::id();
    let pid_file = fixture.file("client.pid");
    fs::write(&pid_file, own.to_string()).unwrap();
    let short = std::env::temp_dir().join(format!("odd-{own}.sock"));
    let _ = fs::remove_file(&short);
    let listener = tokio::net::UnixListener::bind(&short).unwrap();
    fs::rename(&short, fixture.file(&format!(".wataru-{own}.sock"))).unwrap();
    for (reply, message) in [
        ("null\n", "监管应答无法识别"),
        ("not json\n", "监管应答无法识别"),
        ("{}\n", "监管应答无法识别"),
        ("{\"data\":{\"state\":", "未收到完整监管应答"),
        ("", "未收到完整监管应答"),
    ] {
        let answer = async {
            let mut stream = BufReader::new(listener.accept().await.unwrap().0);
            let mut request = String::new();
            stream.read_line(&mut request).await.unwrap();
            stream.write_all(reply.as_bytes()).await.unwrap();
        };
        let (refused, ()) = tokio::join!(fixture.send(fixture.control("snapshot")), answer);
        let refused = refused.unwrap_err();
        assert_eq!((refused.code(), refused.unknown), ("ERR_CONTROL", true), "{reply}");
        assert_eq!(refused.to_string(), message, "{reply}");
    }
    assert_eq!(recorded_pid(&pid_file), Some(own));
    // 权限错误同样不能当作未启动。
    fs::write(&pid_file, "0x12").unwrap();
    let refused = fixture.send(fixture.control("stop")).await.unwrap_err();
    assert_eq!((refused.unknown, refused.to_string().as_str()), (true, "无法访问监管通道"));
}

pub async fn malformed_control_requests_change_nothing() {
    let fixture = Fixture::new();
    let live = fixture.launch().await;
    let pid = live["pid"].as_u64().unwrap() as u32;
    let entry = kernel().directory.join("client.js");
    let raw = Raw { pid_file: fixture.file("client.pid"), pid };
    let refused = |code: &str, message: &str| json!({"error": {"code": code, "message": message, "unknown": true}});
    assert_eq!(raw.line("nonsense\n").await, refused("ERR_CONTROL", "监管请求无法识别"));
    assert_eq!(raw.line("null\n").await, refused("ERR_OWNER", "监管入口不匹配"));
    let request = |entry: &str, action: &str| {
        let body = json!({"entry": entry, "pidFile": raw.pid_file, "action": action, "expected": live});
        format!("{body}\n")
    };
    assert_eq!(raw.line(&request("/other/client.js", "stop")).await, refused("ERR_OWNER", "监管入口不匹配"));
    let entry = entry.to_str().unwrap();
    let unknown = json!({"error": {"code": "ERR_ACTION", "message": "未知监管操作"}});
    assert_eq!(raw.line(&request(entry, "restart")).await, unknown);
    let broken = json!({"error": {"code": "ERR_CONTROL"}});
    assert_eq!(raw.line(&request(entry, "apply")).await["error"]["code"], broken["error"]["code"]);
    // 只有命令行请求以 FIN 结束。没有换行的桌面请求不会被执行。
    let truncated = request(entry, "stop");
    assert_eq!(raw.closed(truncated.trim_end()).await, "1 监管请求与当前入口或状态不符");
    assert_eq!(raw.closed("").await, "1 监管请求与当前入口或状态不符");
    assert_eq!(fixture.snapshot().await["runID"], live["runID"]);
    fixture.stop(&live).await.unwrap();
    fixture.finish().await;
}

pub async fn a_caller_that_stops_reading_cannot_hold_the_supervisor() {
    let fixture = Fixture::new();
    // 足以填满套接字缓冲区的事件记录。
    let row = json!({"supervisorID": "previous", "seq": 1, "message": "测".repeat(400)});
    fs::write(fixture.file("client.events.ndjson"), format!("{row}\n").repeat(1000)).unwrap();
    let live = fixture.launch().await;
    let raw = Raw { pid_file: fixture.file("client.pid"), pid: live["pid"].as_u64().unwrap() as u32 };
    let request = json!({"entry": kernel().directory.join("client.js"), "pidFile": raw.pid_file, "action": "snapshot"});
    let stalled = raw.send(&format!("{request}\n")).await;
    eventually("采样完成", async || (fixture.received("sample").len() == 2).then_some(())).await;
    assert_eq!(fixture.stop(&live).await.unwrap()["state"], "absent");
    // 归属已经释放，可以立即再次启动。
    let next = fixture.launch().await;
    fixture.stop(&next).await.unwrap();
    fixture.finish().await;
    drop(stalled);
}

pub async fn an_instance_outlives_the_console_that_started_it() {
    let fixture = Fixture::new();
    let work = serde_json::to_string(&fixture.start(json!({})).work).unwrap();
    let console = Command::new(kernel().program)
        .args(["console", fixture.state.to_str().unwrap(), &work])
        .current_dir(&fixture.root)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let output = console.wait_with_output().await.unwrap();
    assert!(output.status.success());
    let live: Value = serde_json::from_slice(&output.stdout).unwrap();
    let data = fixture.snapshot().await;
    assert_eq!((&data["runID"], &data["metrics"]["activeCount"]), (&live["runID"], &json!(0)));
    let mut stale = data.clone();
    stale["runID"] = "stale".into();
    assert_eq!(fixture.stop(&stale).await.unwrap_err().code(), "ERR_CONFLICT");
    assert_eq!(fixture.stop(&data).await.unwrap()["state"], "absent");
    fixture.finish().await;
}

/// 最终应答写不出去时，没有人知道实例的存在，不能让它继续运行。
#[cfg(target_os = "linux")]
pub async fn an_undelivered_result_stops_the_instance() {
    use std::{
        net::Shutdown,
        os::{fd::OwnedFd, unix::net::UnixStream as StdStream},
    };
    let fixture = Fixture::new();
    let (ours, theirs) = StdStream::pair().unwrap();
    let mut child = Command::new(kernel().program)
        .arg("supervise")
        .current_dir(&fixture.root)
        .env(ipc::ENV, "stdin")
        .stdin(OwnedFd::from(theirs))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    ours.set_nonblocking(true).unwrap();
    let control = ours.try_clone().unwrap();
    let mut parent = BufReader::new(UnixStream::from_std(ours).unwrap());
    let start = fixture.start(json!({}));
    parent.write_all(format!("{}\n", request(&start)).as_bytes()).await.unwrap();
    let mut line = String::new();
    parent.read_line(&mut line).await.unwrap();
    let offer: Value = serde_json::from_str(&line).unwrap();
    // 只停止接收，监管进程看不到断开，但再也写不进来。macOS 上仍能写入，构造不出这种情形。
    control.shutdown(Shutdown::Read).unwrap();
    parent.write_all(format!("{}\n", json!({"accept": offer["offer"]})).as_bytes()).await.unwrap();
    child.wait().await.unwrap();
    let current = fixture.snapshot().await;
    assert_eq!(current["state"], "absent");
    assert_eq!(kinds(&current), ["service.starting", "service.listening", "service.stopping", "service.stopped"]);
    fixture.finish().await;
}

/// 出口与入口在同一状态目录里也各有各的记录，互不影响。
pub async fn an_exit_is_supervised_apart_from_the_entry() {
    let fixture = Fixture::new();
    let entry = fixture.launch().await;
    let start = Launch {
        state_dir: fixture.state.clone(),
        request_id: "exit-1".into(),
        route_id: String::new(),
        config_revision: "e1".into(),
        work: Work::Server(Exit { args: fixture.worker(0, json!({})), connector: None }),
    };
    let exit = launch(&kernel(), start, &Abort::new()).await.unwrap();
    assert_eq!((&exit["state"], &exit["routeID"]), (&json!("listening"), &json!("")));
    assert_eq!(exit["metrics"]["activeCount"], 0);
    assert!(["selection", "generation", "outside", "connector"].iter().all(|field| exit.get(*field).is_none()));
    assert_eq!(exit["events"][0]["message"], "正在启动网络出口");
    assert!(exit["events"][0].get("routeID").is_none());
    let control = |action: &str| Control {
        expected: Some(exit.clone()),
        ..Control::new(Role::Server, fixture.state.clone(), action)
    };
    // 出口没有选路，入口的动作对它无效。
    for action in ["apply", "probe", "networkChanged"] {
        assert_eq!(fixture.send(control(action)).await.unwrap_err().code(), "ERR_ACTION");
    }
    assert_eq!(fixture.send(control("stop")).await.unwrap()["state"], "absent");
    assert_eq!(fixture.snapshot().await["runID"], entry["runID"]);
    let log = fixture.log("server");
    assert!(log.contains("监控 /nonexistent/Wataru.app/内核 core/server.js"), "{log}");
    fixture.stop(&entry).await.unwrap();
    assert!(fixture.files().contains(&"server.events.ndjson".to_owned()));
    fixture.finish().await;
}

/// 不经客户端封装，直接向控制通道写入。
struct Raw {
    pid_file: PathBuf,
    pid: u32,
}

impl Raw {
    async fn send(&self, request: &str) -> UnixStream {
        let mut stream = instance::connect(&self.pid_file, self.pid).unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        stream
    }

    async fn line(&self, request: &str) -> Value {
        let mut stream = BufReader::new(self.send(request).await);
        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        serde_json::from_str(&line).unwrap()
    }

    async fn closed(&self, request: &str) -> String {
        let mut stream = self.send(request).await;
        stream.shutdown().await.unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).await.unwrap();
        reply
    }
}

pub async fn a_stuck_worker_is_killed_before_the_stop_is_answered() {
    let fixture = Fixture::new();
    let live = launch(&kernel(), fixture.start(json!({"stubborn": true})), &Abort::new()).await.unwrap();
    let began = std::time::Instant::now();
    let stop = fixture.stop(&live);
    let watch = async {
        let stopping = fixture.until("正在停止", |now| now["state"] == "stopping").await;
        assert_eq!(stopping["childPID"], live["childPID"]);
        assert!(stopping.get("boundPort").is_none());
        assert_eq!(fixture.stop(&stopping).await.unwrap_err().code(), "ERR_CONFLICT");
    };
    let (stopped, ()) = tokio::join!(stop, watch);
    assert_eq!(stopped.unwrap()["state"], "absent");
    assert!(began.elapsed() >= Duration::from_millis(4_900));
    assert!(!alive(live["childPID"].as_u64().unwrap() as u32));
    fixture.finish().await;
}
