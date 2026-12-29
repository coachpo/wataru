//! 命令行监管：后台启动、查询、停止、退避和强制结束。

use crate::{
    kernel,
    support::{Fixture, Output, alive, eventually, kill, recorded_pid, running},
};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};
use std::{fs, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    net::{TcpListener, TcpStream},
    process::{Child, Command},
    time::Instant,
};
use wataru_base::clock::within;
use wataru_process::instance;

fn strings(parts: &[&[String]], tail: &[&str]) -> Vec<String> {
    parts.iter().flat_map(|part| part.iter().cloned()).chain(tail.iter().map(|text| text.to_string())).collect()
}

fn signal_process(child: &Child, signal: Signal) {
    let pid = Pid::from_raw(child.id().unwrap() as i32).unwrap();
    kill_process(pid, signal).unwrap();
}

fn borrowed(args: &[String]) -> Vec<&str> {
    args.iter().map(String::as_str).collect()
}

impl Fixture {
    async fn manage(&self, role: &'static str, action: &str) -> Output {
        self.daemon(&borrowed(&strings(&[&self.owner(role)], &[action]))).await
    }

    fn detached(&self, role: &'static str, port: u16, behave: Value) -> Vec<String> {
        let log = self.file(&format!("{role}.log")).into_os_string().into_string().unwrap();
        let fast = ["--restart-delay=50", "--max-delay=200", "--detach", "--log", &log, "--"];
        strings(&[&strings(&[&self.owner(role)], &fast), &self.worker(port, behave)], &[])
    }

    async fn start_detached(&self, role: &'static str, port: u16, behave: Value) -> Output {
        self.daemon(&borrowed(&self.detached(role, port, behave))).await
    }
}

pub async fn failed_starts_are_reported_and_leave_only_the_log() {
    let fixture = Fixture::new();
    let failed = fixture.start_detached("client", 0, json!({"fail": "ERR_CONFIG"})).await;
    assert_eq!(failed.code, Some(1), "{}", failed.text);
    assert!(
        failed.text.contains("错误: 后台启动失败，详见 ") && !failed.text.contains("已转入后台"),
        "{}",
        failed.text
    );
    assert_eq!(fixture.files(), ["client.log"]);
    assert!(fixture.log("client").contains("错误: ERR_CONFIG"));
    assert_eq!(fixture.workers().len(), 1, "首次启动失败不重试");
    fixture.finish().await;
}

pub async fn background_roles_recover_with_the_same_supervisor() {
    let fixture = Fixture::new();
    let reserved = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
    let mut before = Vec::new();
    for (role, port) in [("server", reserved), ("client", 0)] {
        let started = fixture.start_detached(role, port, json!({})).await;
        assert_eq!(started.code, Some(0), "{}", started.text);
        assert!(started.text.starts_with(&format!("{role} 已转入后台: 运行中 监听 127.0.0.1:")), "{}", started.text);
        assert!(started.text.ends_with(&format!("日志: {}\n", fixture.file(&format!("{role}.log")).display())));
        let status = fixture.manage(role, "--status").await;
        assert_eq!(status.code, Some(0));
        let (port, daemon, worker) = running(&status.text);
        assert_eq!(status.text, format!("{role} 运行中 监听 127.0.0.1:{port} pid={daemon} child={worker}\n"));
        assert_eq!(running(&started.text), (port, daemon, worker));
        assert_eq!(recorded_pid(&fixture.file(&format!("{role}.pid"))), Some(daemon));
        before.push((role, port, daemon, worker));
    }
    assert_eq!(before[0].1, reserved);
    // 已在运行的实例不受重复启动影响。
    let again = fixture.start_detached("client", 0, json!({})).await;
    assert_eq!(again.code, Some(1));
    assert!(again.text.contains(&format!("已有守护进程在运行（pid={}）。请先停止它", before[1].2)), "{}", again.text);

    for (.., worker) in &before {
        kill((*worker).into());
    }
    for (role, port, daemon, worker) in &before {
        let (new_port, new_daemon, new_worker) = eventually("自动恢复", async || {
            let status = fixture.manage(role, "--status").await;
            (status.code == Some(0)).then(|| running(&status.text)).filter(|now| now.2 != *worker)
        })
        .await;
        assert_eq!(new_daemon, *daemon);
        assert_ne!(new_worker, *worker);
        if *role == "server" {
            assert_eq!(new_port, *port);
        }
        fixture.logged(role, "signal=SIGKILL").await;
        fixture.logged(role, "后拉起（累计第 1 次重启）").await;
    }
    for role in ["client", "server"] {
        let stopped = fixture.manage(role, "--stop").await;
        assert_eq!((stopped.code, stopped.text), (Some(0), format!("{role} 已停止\n")));
        let absent = fixture.manage(role, "--status").await;
        assert_eq!((absent.code, absent.text), (Some(3), format!("{role} 未运行\n")));
        let repeated = fixture.manage(role, "--stop").await;
        assert_eq!((repeated.code, repeated.text), (Some(0), format!("{role} 未运行\n")));
    }
    assert_eq!(fixture.files(), ["client.log", "server.log"]);
    fixture.finish().await;
}

pub async fn a_busy_port_is_retried_and_reported_until_it_is_free() {
    let fixture = Fixture::new();
    let blocker = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = blocker.local_addr().unwrap().port();
    let delays = ["--restart-delay", "50", "--max-delay", "200", "--"];
    let args = strings(&[&strings(&[&fixture.owner("server")], &delays), &fixture.worker(port, json!({}))], &[]);
    let mut daemon = fixture
        .command(&borrowed(&args))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(daemon.stdout.take().unwrap()).lines();
    let mut seen = async |text: &str| while !output.next_line().await.unwrap().unwrap().contains(text) {};
    seen("100ms 后拉起（累计第 1 次重启）").await;
    seen("200ms 后拉起（累计第 2 次重启）").await;
    seen("200ms 后拉起（累计第 3 次重启）").await;
    let status = fixture.manage("server", "--status").await;
    assert_eq!(status.code, Some(1));
    assert!(status.text.starts_with("server 尚未监听（启动或退避中） pid="), "{}", status.text);
    assert_eq!(fixture.start_detached("server", port, json!({})).await.code, Some(1));
    // 查询只经过控制通道，不占用业务端口。
    assert!(within(Duration::ZERO, blocker.accept()).await.is_none());

    drop(blocker);
    seen("已监听").await;
    // 入口的日志和就绪通知分两路送达，状态可能稍后才更新。
    let status = eventually("状态更新为运行中", async || {
        Some(fixture.manage("server", "--status").await).filter(|status| status.code == Some(0))
    });
    let (actual, supervisor, worker) = running(&status.await.text);
    assert_eq!((actual, Some(supervisor)), (port, daemon.id()));

    // 监管者被强制结束后，入口自行退出，输出随之读尽。
    kill(supervisor.into());
    while output.next_line().await.unwrap().is_some() {}
    daemon.wait().await.unwrap();
    // 输出在进程收尾途中关闭，稍后进程才消失。
    eventually("入口退出", async || (!alive(worker)).then_some(())).await;
    let fresh = fixture.start_detached("server", port, json!({})).await;
    assert_eq!(running(&fresh.text).0, port);
    assert_eq!(fixture.manage("server", "--stop").await.code, Some(0));
    assert_eq!(fixture.files(), ["server.log"]);
    fixture.finish().await;
}

pub async fn arguments_after_the_separator_belong_to_the_role() {
    let fixture = Fixture::new();
    let missing = fixture.file("missing/daemon.pid").into_os_string().into_string().unwrap();
    let log = fixture.file("client.log").into_os_string().into_string().unwrap();
    let args = strings(&[&fixture.worker(0, json!({}))], &["--detach", "--stop"]);
    let launch = |pid_file: &str| {
        let own = ["--entry", "client", "--pid-file", pid_file, "--log", &log, "--detach", "--"].map(str::to_owned);
        strings(&[&own, &args], &[])
    };
    let refused = fixture.daemon(&borrowed(&launch(&missing))).await;
    assert_eq!(refused.code, Some(1), "{}", refused.text);
    assert!(fixture.workers().is_empty(), "归属文件无法创建时不能拉起入口");

    let started = fixture.daemon(&borrowed(&launch(fixture.file("client.pid").to_str().unwrap()))).await;
    assert_eq!(started.code, Some(0), "{}", started.text);
    let [worker] = &fixture.workers()[..] else { panic!("应当只有一个入口") };
    assert_eq!(worker["args"], json!(args));
    assert_eq!(worker["supervised"], "1");
    assert_eq!((&worker["desktop"], &worker["network"]), (&Value::Null, &Value::Null));
    // 相对路径参数以启动命令所在的目录为准。系统报告的是解析过符号链接的路径，macOS 的临时目录就是一个链接。
    assert_eq!(worker["directory"], json!(fixture.root.canonicalize().unwrap()));
    assert!(!fixture.log("client").contains("--behave"), "日志不回显参数");

    // 入口不同就不是同一个实例。
    let other = ["--entry", "server", "--pid-file", fixture.file("client.pid").to_str().unwrap()].map(str::to_owned);
    let refused = fixture.daemon(&borrowed(&strings(&[&other], &["--stop"]))).await;
    assert_eq!((refused.code, refused.text.as_str()), (Some(1), "server 监管请求与当前入口或状态不符\n"));
    assert_eq!(fixture.manage("client", "--stop").await.code, Some(0));
    fixture.finish().await;
}

pub async fn a_reused_pid_is_neither_trusted_nor_stopped() {
    let fixture = Fixture::new();
    let mut placeholder = Command::new("sleep").arg("60").kill_on_drop(true).spawn().unwrap();
    let pid = placeholder.id().unwrap();
    fs::write(fixture.file("client.pid"), pid.to_string()).unwrap();
    assert_eq!(fixture.manage("client", "--status").await.code, Some(3));
    assert_eq!(recorded_pid(&fixture.file("client.pid")), Some(pid), "查询不清理记录");
    let started = fixture.start_detached("client", 0, json!({})).await;
    assert_ne!(running(&started.text).1, pid);
    assert_eq!(fixture.manage("client", "--stop").await.code, Some(0));
    assert!(placeholder.try_wait().unwrap().is_none());
    assert_eq!(fixture.files(), ["client.log"]);
    fixture.finish().await;
}

/// 命令所在的目录可能已被删除。此时连不上说明不了实例是否存在，不能当成失效记录清理。
pub async fn a_removed_working_directory_does_not_hide_a_live_instance() {
    let fixture = Fixture::new();
    let started = fixture.start_detached("client", 0, json!({})).await;
    let (_, daemon, _) = running(&started.text);
    // 与 `bin/tunnel` 一样全部使用绝对路径，参数本身不依赖当前目录。
    let paths = [kernel().directory.join("client.js"), fixture.file("client.pid"), fixture.file("client.log")];
    let [entry, pid_file, log] = paths.each_ref().map(|path| path.to_str().unwrap());
    for action in ["--status", "--stop", "--detach"] {
        let args = ["--entry", entry, "--pid-file", pid_file, "--log", log, action];
        let refused = fixture.daemon_after("mkdir gone && cd gone && rmdir ../gone", &args).await;
        assert_eq!(refused.code, Some(1), "{action}: {}", refused.text);
        assert!(refused.text.contains(&format!("无法联系守护进程 pid={daemon}")), "{action}: {}", refused.text);
    }
    assert_eq!(running(&fixture.manage("client", "--status").await.text), running(&started.text));
    assert_eq!(fixture.manage("client", "--stop").await.code, Some(0));
    fixture.finish().await;
}

/// 启动环境忽略 SIGCHLD 时，系统会自行回收子进程。监管者仍要知道入口何时、怎样退出。
pub async fn recovery_does_not_depend_on_inherited_signal_settings() {
    let fixture = Fixture::new();
    let args = fixture.detached("client", 0, json!({}));
    let mut command = fixture.command(&borrowed(&args));
    let ignore = || {
        // SAFETY: `signal` 可以在派生之后、执行新程序之前调用。
        unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
        Ok(())
    };
    // SAFETY: 闭包只执行上面这一次系统调用。
    unsafe { command.pre_exec(ignore) };
    let started = Output::of(command).await;
    assert_eq!(started.code, Some(0), "{}", started.text);
    let (_, daemon, worker) = running(&started.text);
    kill(worker.into());
    let recovered = eventually("自动恢复", async || {
        let status = fixture.manage("client", "--status").await;
        (status.code == Some(0)).then(|| running(&status.text)).filter(|now| now.2 != worker)
    })
    .await;
    assert_eq!(recovered.1, daemon);
    fixture.logged("client", "子进程退出（code=null signal=SIGKILL 存活 ").await;
    assert_eq!(fixture.manage("client", "--stop").await.code, Some(0));
    fixture.finish().await;
}

pub async fn a_stuck_role_is_killed_before_the_stop_is_answered() {
    let fixture = Fixture::new();
    let started = fixture.start_detached("client", 0, json!({"stubborn": true})).await;
    let (_, daemon, worker) = running(&started.text);
    let began = Instant::now();
    let stop = fixture.manage("client", "--stop");
    let watch = async {
        eventually("开始停止", async || {
            let status = fixture.manage("client", "--status").await;
            let expected = format!("client 正在停止 pid={daemon} child={worker}\n");
            (status.code == Some(1) && status.text == expected).then_some(())
        })
        .await;
        // 停止期间不接受第二次停止，也不能被当成失效记录接管。
        let second = fixture.manage("client", "--stop").await;
        assert_eq!((second.code, second.text.as_str()), (Some(1), "client 监管请求与当前入口或状态不符\n"));
        let restart = fixture.start_detached("client", 0, json!({})).await;
        assert!(restart.text.contains("已有守护进程在运行"), "{}", restart.text);
        assert!(alive(worker));
    };
    let (stopped, ()) = tokio::join!(stop, watch);
    assert_eq!((stopped.code, stopped.text.as_str()), (Some(0), "client 已停止\n"));
    assert!(began.elapsed() >= Duration::from_millis(4_900));
    assert!(!alive(worker));
    assert_eq!(fixture.files(), ["client.log"]);
    fixture.logged("client", "子进程 5000ms 内没有退出，强制结束").await;
    fixture.finish().await;
}

pub async fn a_start_is_withdrawn_when_its_launcher_leaves() {
    let fixture = Fixture::new();
    let args = fixture.detached("client", 0, json!({"mute": true}));
    let mut launcher = fixture.command(&borrowed(&args)).stdin(Stdio::null()).stdout(Stdio::null()).spawn().unwrap();
    let worker = eventually("入口启动", async || fixture.workers().pop()).await;
    kill(launcher.id().unwrap().into());
    launcher.wait().await.unwrap();
    eventually("后台进程收尾", async || (fixture.files() == ["client.log"]).then_some(())).await;
    assert!(!alive(worker["pid"].as_u64().unwrap() as u32));
    fixture.finish().await;
}

pub async fn interrupted_detach_waits_for_the_supervisor_to_exit() {
    for signal in [Signal::INT, Signal::TERM] {
        let fixture = Fixture::new();
        let args = fixture.detached("client", 0, json!({"mute": true}));
        let mut launcher = fixture
            .command(&borrowed(&args))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let worker = eventually("入口启动", async || fixture.workers().pop()).await;
        signal_process(&launcher, signal);
        assert_eq!(launcher.wait().await.unwrap().code(), Some(1));
        assert!(!alive(worker["supervisor"].as_u64().unwrap() as u32));
        assert!(!alive(worker["pid"].as_u64().unwrap() as u32));
        assert_eq!(fixture.files(), ["client.log"]);
        fixture.finish().await;
    }
}

pub async fn a_start_that_never_listens_is_given_up() {
    let fixture = Fixture::new();
    let given_up = fixture.start_detached("client", 0, json!({"mute": true})).await;
    assert_eq!(given_up.code, Some(1));
    assert!(given_up.text.contains("等待后台启动超过 15000ms"), "{}", given_up.text);
    assert!(given_up.text.contains("后台启动失败"), "{}", given_up.text);
    // 后台进程退出之后命令才返回。
    assert_eq!(fixture.files(), ["client.log"]);
    fixture.finish().await;
}

pub async fn signals_are_forwarded_and_the_exit_code_is_kept() {
    let fixture = Fixture::new();
    for (signal, name) in [(Signal::INT, "SIGINT"), (Signal::TERM, "SIGTERM")] {
        let args = strings(&[&strings(&[&fixture.owner("client")], &["--"]), &fixture.worker(0, json!({}))], &[]);
        let mut daemon = fixture
            .command(&borrowed(&args))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        eventually("前台监管就绪", async || {
            (fixture.manage("client", "--status").await.code == Some(0)).then_some(())
        })
        .await;
        signal_process(&daemon, signal);
        let mut output = String::new();
        daemon.stdout.take().unwrap().read_to_string(&mut output).await.unwrap();
        assert!(output.contains(&format!("[daemon] 收到 {name}，转发给子进程并等待退出（不会再拉起）")), "{output}");
        assert!(output.contains(&format!("入口收到 {name}")), "{output}");
        assert_eq!(daemon.wait().await.unwrap().code(), Some(0));
        assert!(fixture.files().is_empty());
    }
    // 等待重启期间没有子进程，正常停止不能沿用上一代的失败退出码。
    let worker = fixture.worker(0, json!({"fail": "ERR_CONFIG"}));
    let slow = ["--restart-delay=60000", "--max-delay=60000", "--"];
    let args = strings(&[&strings(&[&fixture.owner("client")], &slow), &worker], &[]);
    let mut daemon = fixture.command(&borrowed(&args)).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let mut output = BufReader::new(daemon.stdout.take().unwrap()).lines();
    while !output.next_line().await.unwrap().unwrap().contains("后拉起") {}
    signal_process(&daemon, Signal::TERM);
    assert_eq!(daemon.wait().await.unwrap().code(), Some(0));
    fixture.finish().await;
}

pub async fn invalid_commands_fail_before_touching_an_instance() {
    let fixture = Fixture::new();
    let help = fixture.daemon(&["--help"]).await;
    assert_eq!(help.code, Some(0));
    assert!(help.text.starts_with("用法: wataru-core daemon [守护参数] [-- 隧道程序参数]\n"));
    let refused = fixture.daemon(&["--entry", "custom.js", "--detach"]).await;
    assert_eq!(refused.code, Some(1));
    assert!(refused.text.ends_with("错误: 不支持的入口 custom.js，请使用 server 或 client\n"), "{}", refused.text);
    // 状态未知的记录既不查询也不清理。
    fs::write(fixture.file("client.pid"), "garbage").unwrap();
    for action in ["--status", "--stop", "--detach"] {
        let refused = fixture.manage("client", action).await;
        assert_eq!(refused.code, Some(1), "{action}");
        assert!(refused.text.contains("pid 文件内容无效"), "{}", refused.text);
    }
    assert_eq!(fixture.files(), ["client.pid"]);
    fs::remove_file(fixture.file("client.pid")).unwrap();
    fixture.finish().await;
}

/// 无关连接不发请求也不离开时，其他请求仍能立即得到应答。
pub async fn idle_control_connections_block_nobody() {
    let fixture = Fixture::new();
    let started = fixture.start_detached("client", 0, json!({})).await;
    let (port, daemon, _) = running(&started.text);
    let idle: Vec<_> = (0..100).map(|_| instance::connect(&fixture.file("client.pid"), daemon).unwrap()).collect();
    let began = Instant::now();
    assert_eq!(fixture.manage("client", "--status").await.code, Some(0));
    drop(TcpStream::connect(("127.0.0.1", port)).await.unwrap());
    assert_eq!(fixture.manage("client", "--stop").await.code, Some(0));
    // 空闲连接 8 秒后才会被断开，应答不能等到那时。
    assert!(began.elapsed() < Duration::from_secs(6));
    drop(idle);
    fixture.finish().await;
}

/// 没有人读取日志时，内核不等待也不无限排队：放不下的行只计数，恢复后补记，之后的日志照常写出。
pub async fn a_stalled_log_reader_is_told_what_it_missed() {
    const LINES: usize = 4096;
    let line = "a".repeat(4096);
    let mut child = Command::new(kernel().program)
        .args(["flood-log", &LINES.to_string(), &line.len().to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut notes = BufReader::new(child.stderr.take().unwrap()).lines();
    let mut note = async || within(Duration::from_secs(20), notes.next_line()).await.unwrap().unwrap().unwrap();
    assert_eq!(note().await, "写完");
    let mut output = String::new();
    child.stdout.take().unwrap().read_to_string(&mut output).await.unwrap();
    assert!(child.wait().await.unwrap().success());
    let kept = output.lines().filter(|text| text.ends_with(&line)).count();
    let skipped: usize = note().await.parse().unwrap();
    assert_eq!(kept + skipped, LINES);
    // 64 KiB 的队列，加上系统管道自己的缓冲。
    assert!((1..=64).contains(&kept), "{kept}");
    assert!(output.contains(&format!("日志输出恢复，背压期间跳过 {skipped} 条\n")));
    assert!(output.contains(" 恢复之后\n"));
}
