//! 组件替身的机器接口。macOS 测试把它们交给真正的内核使用，替身出错时在那里很难分辨。

mod support;

use serde_json::{Value, json};
use std::{io::ErrorKind, process::Stdio, time::Duration};
use support::{Running, Stage};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    process::Command,
};
use twinferry_lab::{HOST, soon, target::Tcp, until};

const PATIENCE: Duration = Duration::from_secs(10);

fn uu(stage: &Stage, command: &[&str]) -> Command {
    let mut process = stage.component("uu-client");
    process.args(["--json", "--state-dir"]).arg(stage.path()).args(command);
    process
}

fn access(stage: &Stage, args: &[&str]) -> Command {
    let mut process = stage.component("cloudflared");
    process.args(args).env("HOME", stage.path());
    process
}

/// 运行一次性命令，返回它唯一的一行应答和退出码。
async fn answer(command: &mut Command) -> (Value, i32) {
    let output = soon(command.stdin(Stdio::null()).output()).await.unwrap();
    (serde_json::from_slice(&output.stdout).unwrap(), output.status.code().unwrap())
}

#[tokio::test]
async fn one_shot_uu_commands_report_what_the_script_says() {
    let stage = Stage::new();
    let result = |data: Value| (json!({"event": "result", "data": data}), 0);
    let refused = |code: &str| (json!({"event": "error", "code": code, "message": format!("synthetic {code}")}), 1);
    let version = json!({"name": "uu-client", "version": "test", "control": 1});
    assert_eq!(answer(&mut uu(&stage, &["version"])).await, result(version));
    let status = json!({"role": "client", "session": "stopped", "identity": "authorized"});
    assert_eq!(answer(&mut uu(&stage, &["status"])).await, result(status));
    assert_eq!(answer(&mut uu(&stage, &["logout"])).await, result(json!({"state": "login_required"})));
    let (devices, _) = answer(&mut uu(&stage, &["devices"])).await;
    assert_eq!(devices["data"]["devices"][0], json!({"id": "linux-1", "name": "书房 Linux", "online": true}));

    stage.script(&json!({"identity": "login_required", "version": {"control": 2}, "devices": []}));
    assert_eq!(answer(&mut uu(&stage, &["version"])).await.0["data"]["control"], 2);
    assert_eq!(answer(&mut uu(&stage, &["status"])).await.0["data"]["identity"], "login_required");
    assert_eq!(answer(&mut uu(&stage, &["devices"])).await, result(json!({"devices": []})));
    stage.script(&json!({"fail": "service_unreachable"}));
    assert_eq!(answer(&mut uu(&stage, &["devices"])).await, refused("service_unreachable"));

    assert_eq!(answer(&mut uu(&stage, &["unknown"])).await.1, 1);
    assert_eq!(answer(uu(&stage, &["status"]).env("HOME", "/")).await, refused("leaked_environment"));
    let mut relative = stage.component("uu-client");
    assert_eq!(answer(relative.args(["--json", "--state-dir", "uu", "status"])).await, refused("invalid_config"));
}

#[tokio::test]
async fn a_uu_login_follows_the_script_and_ends_with_its_input() {
    let stage = Stage::new();
    let mut login = Running::start(&mut uu(&stage, &["login"]));
    let code = login.event().await;
    assert_eq!((&code["event"], &code["width"]), (&json!("qr"), &json!(21)));
    assert_eq!(code["modules"].as_str().map(str::len), Some(21 * 21));
    stage.script(&json!({"scan": true}));
    assert_eq!(login.event().await, json!({"event": "progress", "state": "scanned"}));
    stage.script(&json!({"scan": "confirmed"}));
    assert_eq!(login.event().await, json!({"event": "result", "data": {"state": "authorized"}}));
    assert!(login.ended().await.0.success());

    stage.script(&json!({}));
    let mut abandoned = Running::start(&mut uu(&stage, &["login"]));
    abandoned.event().await;
    abandoned.input = None;
    assert_eq!(abandoned.event().await["code"], "cancelled");
    assert_eq!(abandoned.ended().await.0.code(), Some(1));
}

#[tokio::test]
async fn a_uu_session_carries_connections_until_it_is_lost() {
    let stage = Stage::new();
    let echo = Tcp::echo().await;
    let script = |session: &str| json!({"session": session, "forward": echo.port});
    stage.script(&script("connected"));
    let args = ["run", "--device", "linux-1", "--target", "127.0.0.1:57723", "--avoid-port", "1"];
    let mut session = Running::start(&mut uu(&stage, &args));
    let state = session.event().await["state"].take();
    for (key, value) in [("device", "linux-1"), ("target", "127.0.0.1:57723"), ("session", "connected")] {
        assert_eq!(state[key], value);
    }
    assert_eq!((&state["generation"], &state["retry_at"]), (&json!(1), &Value::Null));
    assert_eq!(stage.read("runs"), format!("{}\n", session.pid()));

    let address = state["listen"].as_str().unwrap().to_owned();
    let mut carried = TcpStream::connect(&address).await.unwrap();
    carried.write_all(b"through the session").await.unwrap();
    let mut back = [0; 19];
    soon(carried.read_exact(&mut back)).await.unwrap();
    assert_eq!(&back, b"through the session");
    session.input.as_mut().unwrap().write_all(b"\n").await.unwrap();
    let asked = session.event().await;
    assert_eq!((&asked["asked"], &asked["state"]["streams"]["active"]), (&json!(1), &json!(1)));

    // 会话中断时已有的连接复位，之后的连接也不会接通。
    stage.script(&script("reconnecting"));
    let lost = session.event().await["state"].take();
    assert!(lost["session"] == "reconnecting" && lost["retry_at"].is_u64());
    assert_eq!(soon(carried.read(&mut back)).await.unwrap_err().kind(), ErrorKind::ConnectionReset);
    // 复位可能赶在建立连接返回之前。
    let refused = async { TcpStream::connect(&address).await?.read(&mut back).await };
    assert_eq!(soon(refused).await.unwrap_err().kind(), ErrorKind::ConnectionReset);
    stage.script(&script("connected"));
    assert_eq!(session.event().await["state"]["generation"], 2);

    session.input = None;
    assert!(session.ended().await.0.success());
}

#[tokio::test]
async fn cloudflared_logins_print_hints_that_must_stay_private() {
    let stage = Stage::new();
    let version = soon(access(&stage, &["--version"]).output()).await.unwrap();
    assert_eq!(version.stdout, b"cloudflared version 2026.12.2 (synthetic)\n");
    for (login, code, hint) in [
        (None, 0, ""),
        (Some("login"), 0, "A browser window should have opened"),
        (Some("denied"), 1, "ERR Access denied"),
        (Some("fail"), 1, "ERR failed to connect to origin"),
    ] {
        stage.script(&login.map_or_else(|| json!({}), |login| json!({"login": login})));
        let output = soon(access(&stage, &["access", "login", "https://access.example.test"]).output()).await.unwrap();
        assert_eq!(output.status.code(), Some(code), "{login:?}");
        let (token, hints) = (String::from_utf8(output.stdout).unwrap(), String::from_utf8(output.stderr).unwrap());
        assert_eq!(token, if code == 0 { "synthetic-secret-jwt\n" } else { "" });
        assert!(hints.starts_with(hint) && hints.contains("private-onetime-link") == login.is_some(), "{hints}");
    }
    let calls = stage.read("runs.jsonl");
    let calls: Vec<Value> = calls.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(calls.len(), 4);
    assert_eq!((&calls[0]["args"][1], &calls[0]["login"]), (&json!("login"), &Value::Null));
    assert_eq!((&calls[2]["parent"], &calls[2]["login"]), (&json!(std::process::id()), &json!("denied")));

    for (name, value) in [("TUNNEL_TOKEN", "x"), ("cf_access", "x"), ("TWINFERRY_CHANNEL", "stdin")] {
        let output = soon(access(&stage, &["--version"]).env(name, value).output()).await.unwrap();
        assert_eq!(output.status.code(), Some(2), "{name}");
    }
}

#[tokio::test]
async fn cloudflared_forwards_what_the_script_allows() {
    let stage = Stage::new();
    let origin = Tcp::start(|mut stream| async move {
        let _ = stream.write_all(b"origin").await;
        let _ = stream.shutdown().await;
    })
    .await;
    let args = ["access", "tcp", "--hostname", "access.example.test", "--url", "127.0.0.1:0"];
    let running = Running::start(&mut access(&stage, &args));
    until("登记监听端口", PATIENCE, || stage.read("runs.jsonl").ends_with('\n')).await;
    let started: Value = serde_json::from_str(&stage.read("runs.jsonl")).unwrap();
    assert_eq!((&started["args"], &started["pid"]), (&json!(args), &json!(running.pid())));
    let port = u16::try_from(started["port"].as_u64().unwrap()).unwrap();
    let exchange = async || {
        let mut stream = TcpStream::connect((HOST, port)).await.unwrap();
        stream.write_all(b"hello").await.unwrap();
        stream.shutdown().await.unwrap();
        let mut back = String::new();
        soon(stream.read_to_string(&mut back)).await.unwrap();
        back
    };
    assert_eq!(exchange().await, "hello");
    stage.script(&json!({"forward": origin.port}));
    assert_eq!(exchange().await, "origin");
    stage.script(&json!({"forward": origin.port, "error": "denied"}));
    assert_eq!(exchange().await, "");
    assert_eq!(origin.accepted(), 1);
    assert_eq!(stage.read("connections"), "1\n1\n1\n");

    let pid = rustix::process::Pid::from_raw(running.pid().cast_signed()).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
    let (_, errors) = running.ended().await;
    assert!(errors.starts_with("INF Start Websocket listener host=127.0.0.1:0\nERR Access denied\n"), "{errors}");
}
