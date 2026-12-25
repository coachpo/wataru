//! 内置 cloudflared 的替身，只在回环模拟 `access tcp` 和交互式登录。真实 Access 授权必须另行验收。
//!
//! 行为由 HOME 里的 `script.json` 决定，每条连接重新读取：
//! - `login`：登录时给出的提示，`fail`、`denied` 随后失败，`hang`、`browser` 停住不退出；
//! - `forward`：连接接到本机的这个端口，没有时原样回传；
//! - `error`：接入后只写出这类提示并断开；
//! - `hang`：不监听；`crash`：立即退出；`stubborn`：忽略 SIGTERM。
//!
//! 每次运行在 `runs.jsonl` 里留下一行，每条连接在 `connections` 里留下一行。

use serde_json::{Map, Value, json};
use std::{
    env,
    fs::{self, OpenOptions},
    future::pending,
    io::Write,
    os::unix::process::parent_id,
    path::{Path, PathBuf},
    process::exit,
    sync::Arc,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy, copy_bidirectional},
    net::{TcpListener, TcpStream},
    signal::unix::{SignalKind, signal},
};
use twinferry_lab::HOST;

/// 真正的 cloudflared 也认前几类变量，其余是内核自己的运行参数，都不能出现在它的环境里。
const FORBIDDEN: [&str; 7] =
    ["TUNNEL_", "CF_", "CLOUDFLARE_", "HTTP_PROXY", "HTTPS_PROXY", "TWINFERRY_", "SIMPLE_TUNNEL_"];

type Script = Map<String, Value>;

pub async fn main(args: &[&str]) -> ! {
    let leaked = env::vars_os().any(|(name, _)| {
        let name = name.to_string_lossy().to_ascii_uppercase();
        FORBIDDEN.iter().any(|prefix| name.starts_with(prefix))
    });
    if leaked {
        exit(2);
    }
    if args.first() == Some(&"--version") {
        println!("cloudflared version 2026.12.2 (synthetic)");
        exit(0);
    }
    let home = PathBuf::from(env::var_os("HOME").unwrap_or_default());
    if !home.is_absolute() || args.first() != Some(&"access") {
        exit(3);
    }
    match args.get(1) {
        Some(&"login") => login(&home, args).await,
        Some(&"tcp") => forward(home, args).await,
        _ => exit(5),
    }
}

fn read(home: &Path) -> Script {
    let script = fs::read(home.join("script.json"));
    script.map_or_else(|_| Script::new(), |script| serde_json::from_slice(&script).expect("script.json 是 JSON 对象"))
}

fn text<'a>(script: &'a Script, key: &str) -> &'a str {
    script.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn enabled(script: &Script, key: &str) -> bool {
    script.get(key) == Some(&Value::Bool(true))
}

fn append(file: PathBuf, line: &str) {
    let mut file = OpenOptions::new().append(true).create(true).open(file).expect("写入记录");
    file.write_all(format!("{line}\n").as_bytes()).expect("写入记录");
}

fn record(home: &Path, args: &[&str], details: Value) {
    let mut entry = json!({"args": args, "pid": std::process::id(), "parent": parent_id()});
    if let (Some(entry), Value::Object(details)) = (entry.as_object_mut(), details) {
        entry.extend(details);
    }
    append(home.join("runs.jsonl"), &entry.to_string());
}

/// 与真正的 cloudflared 一样，提示后面跟着一次性链接。它不得出现在任何应答、日志或事件里。
fn hint(kind: &str) {
    let message = match kind {
        "browser" => "Please open the following URL and log in with your Cloudflare account:",
        "login" => "A browser window should have opened at the following URL:",
        "denied" => "ERR Access denied",
        "fail" => "ERR failed to connect to origin",
        _ => return,
    };
    let lines = format!("{message}\nhttps://access.example.test/private-onetime-link\n");
    std::io::stderr().write_all(lines.as_bytes()).expect("写出提示");
}

async fn login(home: &Path, args: &[&str]) -> ! {
    let script = read(home);
    let outcome = text(&script, "login");
    record(home, args, script.get("login").map_or_else(|| json!({}), |login| json!({"login": login})));
    hint(outcome);
    match outcome {
        "fail" | "denied" => exit(1),
        "hang" | "browser" => pending().await,
        _ => {
            println!("synthetic-secret-jwt");
            exit(0)
        }
    }
}

async fn forward(home: PathBuf, args: &[&str]) -> ! {
    let script = read(&home);
    // 登记之后系统的默认处理不再生效，收到也不理会。
    let _ignored = enabled(&script, "stubborn").then(|| signal(SignalKind::terminate()).expect("登记 SIGTERM"));
    if enabled(&script, "crash") {
        exit(1);
    }
    if enabled(&script, "hang") {
        record(&home, args, json!({"pending": true}));
        pending().await
    }
    let address = args.iter().skip_while(|arg| **arg != "--url").nth(1).copied().unwrap_or_default();
    let Some(port) = address.strip_prefix("127.0.0.1:") else { exit(4) };
    // 真正的 cloudflared 只写出配置的地址，端口须从它实际持有的套接字读取。
    eprintln!("INF Start Websocket listener host=127.0.0.1:0");
    let listener = TcpListener::bind((HOST, port.parse().expect("端口"))).await.expect("监听本地端点");
    record(&home, args, json!({"port": listener.local_addr().expect("已监听").port()}));
    let home = Arc::new(home);
    loop {
        let (stream, _) = listener.accept().await.expect("接入连接");
        tokio::spawn(serve(stream, home.clone()));
    }
}

async fn serve(mut client: TcpStream, home: Arc<PathBuf>) {
    append(home.join("connections"), "1");
    let script = read(&home);
    let _ = client.set_nodelay(true);
    if let Some(error) = script.get("error").and_then(Value::as_str) {
        hint(error);
        let _ = client.shutdown().await;
        // 等对端也结束，直接关闭会使它收到复位。
        while client.read(&mut [0; 4096]).await.is_ok_and(|count| count > 0) {}
        return;
    }
    let Some(port) = script.get("forward").and_then(Value::as_u64) else {
        let (mut read, mut write) = client.split();
        let _ = copy(&mut read, &mut write).await;
        let _ = write.shutdown().await;
        return;
    };
    let port = u16::try_from(port).expect("forward 是端口");
    if let Ok(mut origin) = TcpStream::connect((HOST, port)).await {
        let _ = origin.set_nodelay(true);
        let _ = copy_bidirectional(&mut client, &mut origin).await;
    }
}
