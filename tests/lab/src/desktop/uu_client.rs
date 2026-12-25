//! 内置 UU 组件的替身：机器接口与 `uu-client` 相同，不连接任何 UU 服务。
//!
//! 行为由状态目录里的 `script.json` 决定，运行中可以改写，未写明的字段取正常值：
//! - `identity`、`session`、`route`、`target_state`、`device_online`、`error`、`devices`：照样报告；
//! - `forward`：会话接到本机的这个端口；
//! - `scan`：登录进度，`"confirmed"` 表示已在手机上确认；
//! - `fail`：以这个错误码结束命令；`version`：改写版本应答；
//! - `hang`：不监听也不报告；`crash`：突然消失；`stubborn`：忽略停止要求。
//!
//! 每次常驻运行在 `runs` 里留下一行进程号，采纳新的脚本后写入 `applied`。

use rustix::process::{Signal, getpid, kill_process};
use serde_json::{Map, Value, json};
use std::{
    env,
    fs::{self, OpenOptions},
    future::pending,
    io::Write,
    path::Path,
    process::exit,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::{Duration, SystemTime},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader, copy_bidirectional, stdin},
    net::{TcpListener, TcpStream},
    signal::unix::{SignalKind, signal},
    sync::watch,
    time::interval,
};
use twinferry_base::sock::reset;
use twinferry_lab::HOST;

const POLL: Duration = Duration::from_millis(10);

type Script = Map<String, Value>;

pub async fn main(args: &[&str]) -> ! {
    let ["--json", "--state-dir", directory, command, options @ ..] = args else { fail("invalid_config") };
    let directory = Path::new(directory);
    if !directory.is_absolute() {
        fail("invalid_config");
    }
    if ["TUNNEL_TOKEN", "HOME"].iter().any(|name| env::var_os(name).is_some_and(|value| !value.is_empty())) {
        fail("leaked_environment");
    }
    let script = read(directory);
    let data = match *command {
        "run" => run(directory, script, options).await,
        "login" => login(directory).await,
        "version" => {
            let mut version = json!({"name": "uu-client", "version": "test", "control": 1});
            if let (Some(version), Some(Value::Object(changes))) = (version.as_object_mut(), script.get("version")) {
                version.extend(changes.clone());
            }
            version
        }
        _ if script.contains_key("fail") => fail(text(&script, "fail")),
        "devices" => json!({"devices": script["devices"]}),
        "logout" => json!({"state": "login_required"}),
        "status" => json!({"role": "client", "session": "stopped", "identity": script["identity"]}),
        _ => fail("invalid_config"),
    };
    emit(&json!({"event": "result", "data": data}));
    exit(0)
}

fn emit(event: &Value) {
    println!("{event}");
}

fn fail(code: &str) -> ! {
    emit(&json!({"event": "error", "code": code, "message": format!("synthetic {code}")}));
    exit(1)
}

fn read(directory: &Path) -> Script {
    let normal = json!({
        "identity": "authorized", "session": "connected", "route": "p2p", "target_state": "accepted",
        "device_online": true, "error": null,
        "devices": [{"id": "linux-1", "name": "书房 Linux", "online": true}, {"id": "linux-2", "online": false}],
    });
    let Value::Object(mut script) = normal else { unreachable!("字面量是对象") };
    if let Ok(changes) = fs::read(directory.join("script.json")) {
        script.extend(serde_json::from_slice::<Script>(&changes).expect("script.json 是 JSON 对象"));
    }
    script
}

fn text<'a>(script: &'a Script, key: &str) -> &'a str {
    script.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn enabled(script: &Script, key: &str) -> bool {
    script.get(key) == Some(&Value::Bool(true))
}

/// 等到标准输入结束，途中的内容不需要。
async fn abandoned() {
    let mut lines = BufReader::new(stdin()).lines();
    while matches!(lines.next_line().await, Ok(Some(_))) {}
}

/// 显示一张固定的二维码，随脚本推进到扫码和确认。标准输入关闭表示控制台放弃登录。
async fn login(directory: &Path) -> Value {
    emit(&json!({"event": "qr", "width": 21, "modules": "01".repeat(220) + "1"}));
    let confirmed = async {
        let mut poll = interval(POLL);
        let mut scanned = false;
        loop {
            poll.tick().await;
            let script = read(directory);
            if script.contains_key("fail") {
                fail(text(&script, "fail"));
            }
            if script.contains_key("scan") && !scanned {
                emit(&json!({"event": "progress", "state": "scanned"}));
                scanned = true;
            }
            if text(&script, "scan") == "confirmed" {
                return json!({"state": "authorized"});
            }
        }
    };
    tokio::select! {
        data = confirmed => data,
        () = abandoned() => fail("cancelled"),
    }
}

/// 常驻的会话。
struct Session<'a> {
    script: Script,
    /// 本地端点，没有监听时不报告状态。
    listen: Option<String>,
    device: Option<&'a str>,
    target: Option<&'a str>,
    generation: u64,
    /// 收到的索取次数。
    asked: u64,
    connections: Arc<AtomicUsize>,
}

fn is_connected(script: &Script) -> bool {
    text(script, "session") == "connected"
}

impl Session<'_> {
    fn report(&self) {
        let Some(listen) = &self.listen else { return };
        let script = &self.script;
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("时钟晚于 1970 年");
        let retry_at = (text(script, "session") == "reconnecting").then_some(now.as_millis() as u64 + 1000);
        emit(&json!({
            "event": "state", "asked": self.asked,
            "state": {
                "role": "client", "version": "test", "control": 1, "listen": listen,
                "generation": self.generation, "device": self.device, "target": self.target,
                "identity": script["identity"], "session": script["session"], "route": script["route"],
                "target_state": script["target_state"], "device_online": script["device_online"],
                "error": script["error"], "retry_at": retry_at,
                "streams": {"active": self.connections.load(Relaxed), "connecting": 0, "draining": 0},
            },
        }));
    }

    /// 监管者要求退出。
    fn quit(&self) {
        if !enabled(&self.script, "stubborn") {
            exit(0);
        }
    }
}

async fn run(directory: &Path, script: Script, options: &[&str]) -> ! {
    let mut runs = OpenOptions::new().append(true).create(true).open(directory.join("runs")).expect("登记进程号");
    runs.write_all(format!("{}\n", std::process::id()).as_bytes()).expect("登记进程号");
    if script.contains_key("fail") {
        fail(text(&script, "fail"));
    }
    let listener = if enabled(&script, "hang") {
        None
    } else {
        Some(TcpListener::bind((HOST, 0)).await.expect("监听会话端口"))
    };
    let option = |name: &str| options.iter().skip_while(|option| **option != name).nth(1).copied();
    let mut session = Session {
        listen: listener.as_ref().map(|listener| listener.local_addr().expect("已监听").to_string()),
        device: option("--device"),
        target: option("--target"),
        generation: is_connected(&script).into(),
        asked: 0,
        connections: Arc::default(),
        script,
    };
    session.report();
    // 会话断开时复位全部连接。
    let cut = watch::Sender::new(());
    let mut terminate = signal(SignalKind::terminate()).expect("登记 SIGTERM");
    let mut requests = BufReader::new(stdin()).lines();
    let mut attended = true;
    let mut poll = interval(POLL);
    loop {
        let accepted = async {
            match &listener {
                Some(listener) => listener.accept().await.expect("接入会话").0,
                None => pending().await,
            }
        };
        tokio::select! {
            stream = accepted => {
                let script = &session.script;
                if is_connected(script) && text(script, "target_state") == "accepted" {
                    let port = script.get("forward").and_then(Value::as_u64).expect("脚本给出 forward");
                    let port = u16::try_from(port).expect("forward 是端口");
                    tokio::spawn(carry(stream, port, cut.subscribe(), session.connections.clone()));
                } else {
                    reset(stream, false);
                }
            }
            line = requests.next_line(), if attended => if matches!(line, Ok(Some(_))) {
                session.asked += 1;
                session.report();
            } else {
                attended = false;
                session.quit();
            },
            _ = terminate.recv() => session.quit(),
            _ = poll.tick() => {
                let next = read(directory);
                if next == session.script {
                    continue;
                }
                if enabled(&next, "crash") {
                    let _ = kill_process(getpid(), Signal::KILL);
                }
                let connected = is_connected(&next);
                session.generation += u64::from(connected && !is_connected(&session.script));
                if !connected {
                    cut.send_replace(());
                }
                session.script = next;
                session.report();
                fs::write(directory.join("applied"), json!(session.script).to_string()).expect("确认已采纳脚本");
            }
        }
    }
}

/// 把一条连接接到本机端口，两个方向各自结束。
async fn carry(mut near: TcpStream, port: u16, mut cut: watch::Receiver<()>, connections: Arc<AtomicUsize>) {
    connections.fetch_add(1, Relaxed);
    if let Ok(mut far) = TcpStream::connect((HOST, port)).await {
        for stream in [&near, &far] {
            let _ = stream.set_nodelay(true);
        }
        let severed = tokio::select! {
            _ = copy_bidirectional(&mut near, &mut far) => false,
            _ = cut.changed() => true,
        };
        if severed {
            reset(near, false);
            reset(far, false);
        }
    }
    connections.fetch_sub(1, Relaxed);
}
