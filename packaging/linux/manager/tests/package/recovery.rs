//! 异常退出、监管者消失与启动交接。

use crate::support::{User, eventually, gone, kill, pid, script, soon};
use rustix::process::Signal;
use serde_json::{Value, json};
use std::{fs, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    process::Child,
    time::timeout,
};

#[tokio::test]
async fn a_crashed_component_recovers_alone() {
    let user = User::configured(&["--uu"]).await;
    let before = user.manage(&["start"], 0).await["components"].clone();
    let server = pid(&before["server"]["pid"]);
    kill(server, Signal::KILL);
    let exited = user.until("server", |component| component.get("lastExit").is_some()).await;
    assert_eq!((&exited["lastExit"]["code"], &exited["lastExit"]["signal"]), (&Value::Null, &json!("SIGKILL")));
    // 等待重启期间再次启动不算失败。
    assert_eq!(user.run(&["server", "start"]).await.json()["errors"], json!([]));
    let recovered = user.until("server", |component| component["state"] == "listening").await;
    assert_ne!(recovered["pid"], server);
    assert_eq!((&recovered["restarts"], recovered.get("retryAt")), (&json!(1), None));
    let status = user.manage(&["status"], 0).await;
    assert_eq!(status["components"]["uu"]["pid"], before["uu"]["pid"]);

    // 单独操作一个组件不影响另一个。
    let stopped = user.manage(&["uu", "stop"], 0).await;
    assert!(stopped["manager"].is_number() && stopped["components"]["uu"]["state"] == "stopped");
    assert_eq!(user.manage(&["uu", "status"], 3).await["unmanagedUU"]["session"], "stopped");
    assert_eq!(user.manage(&["status"], 1).await["components"]["server"]["pid"], recovered["pid"]);
    let started = user.manage(&["uu", "start"], 0).await;
    assert_ne!(started["components"]["uu"]["pid"], before["uu"]["pid"]);
    user.stop().await;
}

#[tokio::test]
async fn status_observes_an_exit_while_waiting_for_another_component() {
    let user = User::configured(&["--uu"]).await;
    let before = user.manage(&["start"], 0).await["components"].clone();
    let server = pid(&before["server"]["pid"]);
    let host = user.root.join("bin/uu-host");
    // 只阻塞接下来的状态查询，不影响已启动的 uu-host。
    fs::remove_file(&host).unwrap();
    script(
        &host,
        r#"
[ "$1" = status ] || exit 1
: > "$0.asked"
while [ ! -f "$0.answer" ]; do sleep 0.02; done
echo '{"session":"ready"}'"#,
    );
    let crash = async {
        eventually("UU 状态查询", async || host.with_extension("asked").exists().then_some(())).await;
        // 即使触发自动重试也无法恢复监听。
        fs::remove_file(user.config_file().with_file_name("identity/server-key.pem")).unwrap();
        kill(server, Signal::KILL);
        eventually("监管者确认出口退出", async || {
            user.log("server").contains("退出 code=null signal=SIGKILL").then_some(())
        })
        .await;
        fs::write(host.with_extension("answer"), "").unwrap();
    };
    let (report, ()) = tokio::join!(user.manage(&["status"], 1), crash);
    let server = &report["components"]["server"];
    assert_eq!(server["state"], "backoff");
    assert_eq!(server["lastExit"]["signal"], "SIGKILL");
    assert_eq!((server.get("pid"), server.get("listening")), (None, None));
    let uu = &report["components"]["uu"];
    assert_eq!(uu["pid"], before["uu"]["pid"]);
    assert_eq!(uu["account"]["session"], "ready");
    user.stop().await;
}

#[tokio::test]
async fn exits_are_seen_even_if_the_caller_ignores_its_children() {
    let user = User::configured(&["--uu"]).await;
    // 忽略 SIGCHLD 会继承下来，系统随即自行回收子进程。
    let ignoring = |args: &[&str]| user.command_after("exec /usr/bin/env --ignore-signal=CHLD \"$0\" \"$@\"", args);
    assert_eq!(user.finish(ignoring(&["version"])).await.code, 0);
    let started = user.finish(ignoring(&["start"])).await.json();
    assert_eq!(started["errors"], json!([]));
    kill(pid(&started["components"]["uu"]["pid"]), Signal::KILL);
    let exited = user.until("uu", |component| component.get("lastExit").is_some()).await;
    assert_eq!(exited["lastExit"]["signal"], "SIGKILL");
    user.stop().await;
}

#[tokio::test]
async fn a_waiting_restart_is_checked_again_and_can_be_cut_short() {
    let user = User::configured(&[]).await;
    let server = pid(&user.manage(&["start"], 0).await["components"]["server"]["pid"]);
    let key = user.config_file().with_file_name("identity/server-key.pem");
    let saved = fs::read(&key).unwrap();
    fs::remove_file(&key).unwrap();
    kill(server, Signal::KILL);
    // 自动重启同样要通过检查。失败继续等待，不放弃。
    let retried = |component: &Value| component["state"] == "backoff" && component["restarts"] != 0;
    let failed = user.until("server", retried).await;
    assert!(failed["error"].as_str().unwrap().starts_with("ENOENT"), "{failed}");
    assert_eq!(failed.get("pid"), None);
    let doctor = user.manage(&["doctor"], 1).await;
    assert_eq!(doctor["checks"]["server"]["error"], failed["error"]);
    fs::write(&key, saved).unwrap();
    let restarted = user.manage(&["server", "restart"], 0).await;
    assert_eq!(restarted["components"]["server"]["state"], "listening");
    assert_eq!(restarted["components"]["server"].get("error"), None);
    let current = &restarted["components"]["server"]["pid"];
    kill(pid(current), Signal::KILL);
    user.until("server", |component| component["pid"] != *current).await;
    // 停止同时撤销等待中的重启。
    user.stop().await;
}

#[tokio::test]
async fn a_killed_manager_takes_its_components_along() {
    let user = User::configured(&["--uu"]).await;
    fs::write(user.home.join("card"), "9").unwrap();
    user.setup(&["--cloudflare-token", "card"]).await;
    let report = user.manage(&["start"], 0).await;
    let manager = pid(&report["manager"]);
    kill(manager, Signal::KILL);
    for role in ["server", "uu", "cloudflare"] {
        gone(pid(&report["components"][role]["pid"])).await;
    }
    assert!(user.log("server").contains("收到 disconnect，正在关闭…\n"));
    // 失效记录不算在运行，查询也不清理它。
    gone(manager).await;
    assert_eq!(user.manage(&["status"], 3).await["manager"], Value::Null);
    assert_eq!(fs::read_to_string(user.pid_file()).unwrap(), format!("{manager}\n"));
    let socket = user.state().join(format!(".wataru-{manager}.sock"));
    assert!(socket.exists());
    assert_ne!(user.manage(&["start"], 0).await["manager"], manager);
    assert!(!socket.exists());
    user.stop().await;
}

#[tokio::test]
async fn a_foreground_manager_is_the_command_itself() {
    let user = User::configured(&[]).await;
    let mut command = user.command(&["run"]);
    let mut foreground = command.stdout(Stdio::piped()).spawn().unwrap();
    let id = foreground.id().unwrap();
    let mut output = BufReader::new(foreground.stdout.take().unwrap());
    let mut first = String::new();
    while !first.ends_with("\n}\n") {
        assert!(output.read_line(&mut first).await.unwrap() > 0);
    }
    let report: Value = serde_json::from_str(&first).unwrap();
    assert_eq!((&report["manager"], &report["errors"]), (&json!(id), &json!([])));
    assert_eq!(user.manage(&["status"], 0).await["manager"], id);
    // 已有实例时不能再运行一个。
    assert_eq!(user.run(&["run"]).await.reason(), "监管状态已变化，请重新查询");
    kill(id, Signal::TERM);
    kill(id, Signal::INT);
    assert_eq!(soon("前台监管者退出", foreground.wait()).await.unwrap().code(), Some(0));
    let mut rest = String::new();
    output.read_to_string(&mut rest).await.unwrap();
    assert_eq!(rest, "");
    assert!(!user.pid_file().exists());

    // 由管理命令停止时同样以 0 退出，进程管理器不会再次拉起。
    let mut foreground = user.command(&["run"]).stdout(Stdio::null()).spawn().unwrap();
    eventually("前台监管者", async || (user.run(&["status"]).await.code == 0).then_some(())).await;
    user.stop().await;
    assert_eq!(soon("前台监管者退出", foreground.wait()).await.unwrap().code(), Some(0));

    fs::remove_file(user.config_file().with_file_name("identity/client.token")).unwrap();
    let failed = user.run(&["run"]).await;
    assert_eq!((failed.code, &failed.json()["manager"]), (1, &Value::Null));
}

#[tokio::test]
async fn a_start_nobody_waits_for_is_withdrawn() {
    let user = User::configured(&["--uu"]).await;
    let gate = user.hold_uu();
    let mut start = user.command(&["start"]).stdout(Stdio::null()).spawn().unwrap();
    let manager = user.starting().await;
    start.kill().await.unwrap();
    fs::write(&gate, "").unwrap();
    gone(manager).await;
    assert!(!user.pid_file().exists());
    assert!(user.log("server").contains("收到 SIGTERM，正在关闭…\n"));
    assert_eq!(user.manage(&["status"], 3).await["manager"], Value::Null);
}

async fn answer(mut stream: UnixStream) -> Value {
    let mut answer = Vec::new();
    soon("应答", stream.read_to_end(&mut answer)).await.unwrap();
    serde_json::from_slice(&answer).unwrap()
}

/// 等到监管者已经启动出口，正在等待永不应答的 UU 配置检查。
async fn stuck_check(user: &User) -> (Child, u32, u32) {
    let checker = user.root.join("bin/uu-host");
    script(&checker, "[ \"$1\" = check-config ] || exit 2\ntrap '' TERM\necho $$ > \"$0.pid\"\nexec sleep 60");
    let start = user.command(&["start"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let checking = eventually("UU 配置检查", async || {
        fs::read_to_string(checker.with_extension("pid")).ok()?.trim().parse().ok()
    })
    .await;
    let manager = fs::read_to_string(user.pid_file()).unwrap().trim().parse().unwrap();
    (start, manager, checking)
}

#[tokio::test]
async fn a_stuck_check_cannot_block_a_queued_stop() {
    let user = User::configured(&["--uu"]).await;
    let (start, manager, checking) = stuck_check(&user).await;
    let stop = user.submit(manager, "stop").await;
    let output = timeout(Duration::from_secs(10), start.wait_with_output()).await.expect("配置检查未结束").unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stderr.is_empty());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["manager"], manager);
    assert_eq!(report["components"]["server"]["state"], "listening");
    assert_eq!(report["components"]["uu"]["state"], "failed");
    assert_eq!(report["errors"], json!(["检查 uu-host 配置超时（5000ms）"]));
    let stopped = answer(stop).await;
    assert_eq!(stopped["manager"], Value::Null);
    assert_eq!(stopped["errors"], json!([]));
    assert_eq!(stopped["components"]["server"]["state"], "stopped");
    gone(checking).await;
    gone(manager).await;
    assert!(!user.pid_file().exists());
    assert_eq!(user.log("uu"), "");
}

#[tokio::test]
async fn a_stuck_check_does_not_outlive_its_manager() {
    let user = User::configured(&["--uu"]).await;
    let (start, manager, checking) = stuck_check(&user).await;
    kill(manager, Signal::KILL);
    let output = soon("启动命令退出", start.wait_with_output()).await.unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("监管启动失败"));
    timeout(Duration::from_secs(5), gone(checking)).await.expect("监管者退出后仍有配置检查进程");
}

#[tokio::test]
async fn operations_are_carried_out_in_order() {
    let user = User::configured(&["--uu"]).await;
    let gate = user.hold_uu();
    let start = user.command(&["start"]).stdout(Stdio::null()).spawn().unwrap();
    let manager = user.starting().await;
    // 前一个操作结束之后才轮到下一个。监管者决定退出之后，排在后面的得到明确的答复。
    let status = user.submit(manager, "status").await;
    let stop = user.submit(manager, "stop").await;
    let late = user.submit(manager, "start").await;
    fs::write(&gate, "").unwrap();
    assert_eq!(soon("启动命令退出", start.wait_with_output()).await.unwrap().status.code(), Some(0));
    let status = answer(status).await;
    assert_eq!((&status["manager"], &status["components"]["uu"]["state"]), (&json!(manager), &json!("running")));
    assert_eq!(answer(stop).await["manager"], Value::Null);
    assert_eq!(answer(late).await, json!({ "error": "服务正在停止" }));
    gone(manager).await;
}

#[tokio::test]
async fn a_signal_lets_the_start_in_progress_finish() {
    let user = User::configured(&["--uu"]).await;
    let gate = user.hold_uu();
    let foreground = user.command(&["run"]).stdout(Stdio::piped()).spawn().unwrap();
    let manager = user.starting().await;
    assert_eq!(foreground.id(), Some(manager));
    kill(manager, Signal::TERM);
    fs::write(&gate, "").unwrap();
    let output = soon("前台监管者退出", foreground.wait_with_output()).await.unwrap();
    assert_eq!(output.status.code(), Some(0));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["components"]["uu"]["state"], "running");
    assert!(!user.pid_file().exists());
}

#[tokio::test]
async fn a_manager_that_cannot_start_is_reported() {
    let user = User::configured(&[]).await;
    fs::create_dir_all(user.state()).unwrap();
    fs::write(user.pid_file(), "not a pid\n").unwrap();
    let expected = format!("pid 文件内容无效: {}", user.pid_file().display());
    for args in [&["status"][..], &["start"], &["run"], &["setup"], &["install"]] {
        assert_eq!(user.run(args).await.reason(), expected, "{args:?}");
    }
    fs::remove_file(user.pid_file()).unwrap();
    let direct = user.run(&["manager"]).await;
    assert_eq!(direct.reason(), "后台监管者只能由 wataru start 启动");
}

#[tokio::test]
async fn startup_and_cleanup_failures_are_both_reported() {
    let user = User::configured(&["--uu"]).await;
    // 检查时 PID 已发布。让组件检查和随后的实例清理依次失败。
    script(&user.root.join("bin/uu-host"), "echo invalid > manager.pid\necho 'bad configuration' >&2\nexit 1");
    let report = user.manage(&["uu", "start"], 1).await;
    assert_eq!(report["manager"], Value::Null);
    let error = report["components"]["uu"]["error"].as_str().unwrap();
    assert!(error.contains("bad configuration"));
    assert_eq!(report["errors"], json!([error, format!("pid 文件内容无效: {}", user.pid_file().display())]));
}

#[tokio::test]
async fn a_vanished_working_directory_is_not_a_stopped_manager() {
    let user = User::configured(&[]).await;
    let manager = user.manage(&["start"], 0).await["manager"].clone();
    for args in [&["status"][..], &["stop"], &["setup"]] {
        let command = user.command_after("PATH=/usr/bin:/bin; mkdir gone && cd gone && rmdir ../gone", args);
        assert!(user.finish(command).await.reason().contains("当前目录已不可用，请换一个目录执行"));
    }
    assert_eq!(user.manage(&["status"], 0).await["manager"], manager);
    user.stop().await;
}

#[tokio::test]
async fn null_is_not_permission_to_manage_every_component() {
    let user = User::configured(&["--uu"]).await;
    let before = user.manage(&["start"], 0).await;
    let manager = pid(&before["manager"]);
    for action in ["restart", "stop"] {
        let request = json!({
            "root": user.root, "configFile": user.config_file(), "pidFile": user.pid_file(),
            "action": action, "role": null,
        });
        let mut stream = user.connect(manager);
        stream.write_all(request.to_string().as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
        assert_eq!(answer(stream).await, json!({"error": "未知监管请求"}));
        assert_eq!(user.manage(&["status"], 0).await, before);
    }
    user.stop().await;
}

#[tokio::test]
async fn an_unfinished_request_delays_nobody() {
    let user = User::configured(&[]).await;
    let manager = pid(&user.manage(&["start"], 0).await["manager"]);
    let mut idle = user.connect(manager);
    idle.write_all(b"{\"action\":").await.unwrap();
    let began = tokio::time::Instant::now();
    user.manage(&["status"], 0).await;
    // 查询已经得到答复，而那条请求仍在等待。
    let waiting = idle.try_read(&mut [0]).unwrap_err();
    assert_eq!(waiting.kind(), std::io::ErrorKind::WouldBlock);

    for (request, expected) in
        [("{", "未知监管请求"), ("{\"action\":\"stop\"}", "监管实例归属不符，请使用原程序和原状态目录停止服务")]
    {
        let mut stream = user.connect(manager);
        stream.write_all(request.as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
        assert_eq!(answer(stream).await, json!({ "error": expected }));
    }
    let mut left = Vec::new();
    soon("断开", idle.read_to_end(&mut left)).await.unwrap();
    assert!(left.is_empty() && began.elapsed() >= Duration::from_secs(4));
    user.stop().await;
}
