//! `core/bin/tunnel` 与真实内核配合时的行为。脚本只在本测试的状态目录中工作。

mod support;

use serde_json::json;
use std::{collections::BTreeMap, fs, process::Output, time::Duration};
use support::*;
use tokio::{
    io::AsyncReadExt,
    net::{TcpListener, TcpStream},
    process::Command,
};
use wataru_lab::{
    HOST,
    console::Scratch,
    fixture,
    role::{Role, program},
    soon,
    target::Tcp,
    until,
};

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../bin/tunnel");

struct Wrapper {
    scratch: Scratch,
    env: BTreeMap<&'static str, String>,
}

/// `status` 报告的一行。
#[derive(Debug, PartialEq)]
struct Status {
    supervisor: u32,
    worker: u32,
    port: u16,
}

impl Wrapper {
    fn new() -> Self {
        let scratch = Scratch::new();
        let state = scratch.state().to_str().unwrap().to_owned();
        let env = BTreeMap::from([
            ("PATH", "/usr/bin:/bin".to_owned()),
            ("HOME", scratch.path().to_str().unwrap().to_owned()),
            ("WATARU_CORE", CORE.to_owned()),
            ("TUNNEL_STATE_DIR", state),
            ("TUNNEL_ENV", "/nonexistent".to_owned()),
            ("TUNNEL_TOKEN_FILE", scratch.token()),
            ("TUNNEL_TLS_CERT_FILE", fixture::path("tls-server.pem")),
            ("TUNNEL_TLS_KEY_FILE", fixture::path("tls-server-key.pem")),
            ("TUNNEL_TLS_CA_FILE", fixture::path("tls-ca.pem")),
            ("TUNNEL_TLS_SERVER_NAME", fixture::NAME.to_owned()),
            ("TUNNEL_SERVER_PORT", "0".to_owned()),
            ("TUNNEL_LOCAL_PORT", "0".to_owned()),
        ]);
        Self { scratch, env }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(SCRIPT);
        command.args(args).env_clear().envs(&self.env).current_dir(self.scratch.path());
        command
    }

    async fn run(&self, args: &[&str]) -> Output {
        let output = soon(self.command(args).output()).await.unwrap();
        let text = [&output.stdout[..], &output.stderr].concat();
        assert!(!String::from_utf8_lossy(&text).contains(fixture::TOKEN), "输出包含凭据");
        output
    }

    /// 必须成功的命令，返回标准输出。
    async fn ok(&self, args: &[&str]) -> String {
        let output = self.run(args).await;
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap()
    }

    /// 必须以 `code` 失败的命令，返回全部输出。
    async fn fails(&self, args: &[&str], code: i32) -> String {
        let output = self.run(args).await;
        assert_eq!(output.status.code(), Some(code), "{args:?}: {output:?}");
        String::from_utf8([output.stdout, output.stderr].concat()).unwrap()
    }

    fn files(&self) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(self.scratch.state())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn log(&self, role: &str) -> String {
        fs::read_to_string(self.scratch.state().join(format!("{role}.log"))).unwrap()
    }
}

#[tokio::test]
async fn unusable_arguments_from_the_wrapper_do_not_echo_the_value() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let wrapper = Wrapper::new();
    for action in ["fg", "start"] {
        let mut command = wrapper.command(&[action, "client"]);
        let invalid = OsStr::from_bytes(b"not-for-logs\xff");
        let output = soon(command.env("TUNNEL_TARGET", invalid).output()).await.unwrap();
        let text = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{action}: {text}");
        assert!(text.contains("UTF-8") && !text.contains("not-for-logs"), "{action}: {text}");
        assert!(!wrapper.scratch.state().join("client.pid").exists());
    }
}

/// 解析 `运行中 监听 127.0.0.1:1234 pid=1 child=2`。
fn status(text: &str) -> Status {
    let number = |marker: &str| {
        let (_, rest) = text.split_once(marker).unwrap_or_else(|| panic!("缺少 {marker}：{text}"));
        rest.chars().take_while(char::is_ascii_digit).collect::<String>()
    };
    let (_, address) = text.split_once("运行中 监听 ").unwrap_or_else(|| panic!("没有运行：{text}"));
    let port = address.split_whitespace().next().unwrap().rsplit(':').next().unwrap();
    Status {
        supervisor: number(" pid=").parse().unwrap(),
        worker: number(" child=").parse().unwrap(),
        port: port.parse().unwrap(),
    }
}

async fn kill(pid: u32) {
    assert!(Command::new("kill").args(["-9", &pid.to_string()]).status().await.unwrap().success());
}

#[tokio::test]
async fn both_roles_start_recover_and_stop() {
    let mut wrapper = Wrapper::new();
    let echo = Tcp::echo().await;
    wrapper.env.insert("TUNNEL_TARGET", format!("{HOST}:{}", echo.port));
    wrapper.env.insert("TUNNEL_SERVER", format!("{HOST}:1"));
    let token = wrapper.env.remove("TUNNEL_TOKEN_FILE").unwrap();
    assert!(!wrapper.fails(&["start", "client"], 1).await.contains("固定 TCP 映射"));
    wrapper.env.insert("TUNNEL_TOKEN_FILE", token);
    let ca = wrapper.env.insert("TUNNEL_TLS_CA_FILE", "/nonexistent.pem".into()).unwrap();
    assert!(wrapper.fails(&["start", "client"], 1).await.contains("ENOENT"));
    wrapper.env.insert("TUNNEL_TLS_CA_FILE", ca);
    assert_eq!(wrapper.files(), ["client.log"], "失败的启动不得留下监管记录");

    // 固定端口，重新拉起后客户端仍能到达。
    let vacant = TcpListener::bind((HOST, 0)).await.unwrap().local_addr().unwrap().port();
    wrapper.env.insert("TUNNEL_SERVER_PORT", vacant.to_string());
    wrapper.env.remove("TUNNEL_SERVER");
    let server = status(&wrapper.ok(&["start", "server"]).await);
    assert_eq!(server.port, vacant);
    let client = status(&wrapper.ok(&["start", "client"]).await);
    assert_eq!(status(&wrapper.ok(&["start", "client"]).await), client, "重复启动不得另起实例");
    round_trip(client.port, b"first").await;

    for role in [&server, &client] {
        kill(role.worker).await;
    }
    for role in ["server", "client"] {
        until("角色重新监听", Duration::from_secs(20), || wrapper.log(role).matches("已监听").count() >= 2).await;
    }
    // 角色的日志和就绪通知分两路送达，监管者可能稍后才更新状态。
    let recovered = async |role: &str| loop {
        let output = wrapper.run(&["status", role]).await;
        if output.status.success() {
            return status(&String::from_utf8(output.stdout).unwrap());
        }
    };
    let (again, back) = (soon(recovered("server")).await, soon(recovered("client")).await);
    assert_eq!((again.supervisor, again.port, back.supervisor), (server.supervisor, server.port, client.supervisor));
    assert!(again.worker != server.worker && back.worker != client.worker);
    round_trip(back.port, b"recovered").await;

    let restarted = status(&wrapper.ok(&["restart", "client"]).await);
    assert_ne!(restarted.supervisor, client.supervisor);
    wrapper.ok(&["stop", "server"]).await;
    wrapper.fails(&["status"], 1).await;
    wrapper.ok(&["down"]).await;
    assert_eq!(wrapper.files(), ["client.log", "server.log"]);
}

/// 终端所在目录被删除或替换之后，仍要能查询和停止运行中的实例，不能误报未运行并清掉它的记录。
#[tokio::test]
async fn a_deleted_working_directory_does_not_hide_the_instance() {
    let mut wrapper = Wrapper::new();
    // 较深的状态目录要切换过去才能连接套接字，这时只能报告当前目录不可用。
    let deep = wrapper.scratch.state().join("deep".repeat(30));
    fs::create_dir(&deep).unwrap();
    for (state, reachable) in [(wrapper.scratch.state(), true), (deep, false)] {
        wrapper.env.insert("TUNNEL_STATE_DIR", state.to_str().unwrap().into());
        let server = status(&wrapper.ok(&["start", "server"]).await);
        let gone = wrapper.scratch.path().join("gone");
        for (action, code) in [("status", 0), ("stop", 0)] {
            fs::create_dir(&gone).unwrap();
            let mut command = Command::new("/bin/sh");
            command.args(["-c", r#"rmdir "$PWD" && exec "$0" "$@""#, SCRIPT, action, "server"]);
            command.env_clear().envs(&wrapper.env).current_dir(&gone);
            let output = soon(command.output()).await.unwrap();
            let text = String::from_utf8([output.stdout, output.stderr].concat()).unwrap();
            assert_eq!(output.status.code() == Some(code), reachable, "{action}: {text}");
            assert!(!text.contains("未运行") || reachable && action == "stop", "{action}: {text}");
        }
        if !reachable {
            assert_eq!(status(&wrapper.ok(&["status", "server"]).await), server);
            wrapper.ok(&["stop", "server"]).await;
        }
        assert!(TcpListener::bind((HOST, server.port)).await.is_ok(), "实例没有真正停止");
    }
}

/// 后台实例不能占着启动者的管道或文件锁，否则启动者一直等不到它们释放。
#[tokio::test]
async fn a_background_instance_keeps_none_of_the_starters_descriptors() {
    let wrapper = Wrapper::new();
    let mut command = Command::new("/bin/sh");
    command.args(["-c", r#""$0" start server 9>&1 >/dev/null"#, SCRIPT]).env_clear().envs(&wrapper.env);
    // 实例仍在运行时，管道就要读到末尾。
    let output = soon(command.output()).await.unwrap();
    assert!(output.status.success(), "{output:?}");
    status(&wrapper.ok(&["status", "server"]).await);
    wrapper.ok(&["stop", "server"]).await;
}

/// 拨号地址写成自己的监听端口时，要么在就绪之前拒绝，要么在拨号时发现，绝不连接自己。
#[tokio::test]
async fn an_entry_never_dials_its_own_listener() {
    let port = TcpListener::bind((HOST, 0)).await.unwrap().local_addr().unwrap().port();
    let args = |host: &str, server: &str| {
        let ca = fixture::path("tls-ca.pem");
        let (port, server) = (port.to_string(), format!("{server}:{port}"));
        let target = format!("{HOST}:8080");
        [
            "--host",
            host,
            "--port",
            &port,
            "--server",
            &server,
            "--target",
            &target,
            "--ca-file",
            &ca,
            "--server-name",
            fixture::NAME,
        ]
        .map(str::to_owned)
    };
    for (host, server) in [("::", "0.0.0.0"), (HOST, HOST), ("::", "[::ffff:0.0.0.0]"), ("0.0.0.0", "localhost")] {
        let mut command = Command::new(CORE);
        command.arg("client").args(args(host, server)).env_clear().env("TUNNEL_TOKEN", fixture::TOKEN);
        let output = soon(command.output()).await.unwrap();
        let text = String::from_utf8([output.stdout, output.stderr].concat()).unwrap();
        assert!(output.status.code() == Some(1) && !text.contains("已监听"), "{host} → {server}: {text}");
    }
    // 只有解析之后才能看出是自己。
    let mut entry = Role::start(&[CORE.to_owned(), "client".to_owned()], &args(HOST, "127.1")).await;
    let mut app = TcpStream::connect((HOST, entry.port)).await.unwrap();
    assert!(soon(app.read_u8()).await.is_err());
    until("记录原因", Duration::from_secs(5), || entry.log().contains("ERR_SELF")).await;
    assert!(!entry.log().contains("连接数已达上限"), "{}", entry.log());
    assert!(entry.stop().await.success());
}

#[tokio::test]
async fn hints_only_mention_addresses_an_application_can_use() {
    let mut wrapper = Wrapper::new();
    wrapper.env.insert("TUNNEL_SERVER", format!("{HOST}:1"));
    // 动态端口在启动前未知，不提示。
    for target in [Some(format!("{HOST}:8080")), None] {
        match target {
            Some(target) => drop(wrapper.env.insert("TUNNEL_TARGET", target)),
            None => drop(wrapper.env.remove("TUNNEL_TARGET")),
        }
        let text = wrapper.ok(&["start", "client"]).await;
        assert_ne!(status(&text).port, 0);
        assert!(!text.contains("固定 TCP 映射:") && !text.contains("本机代理用法:"), "{text}");
        wrapper.ok(&["stop", "client"]).await;
    }
    wrapper.env.insert("TUNNEL_TARGET", format!("{HOST}:8080"));
    for (host, shown) in [
        ("0.0.0.0", "127.0.0.1"),
        ("0:0:0:0:0:0:0:0", "[::1]"),
        ("::ffff:0.0.0.0", "[::ffff:127.0.0.1]"),
        ("0:0:0:0:0:0:0:1", "[0:0:0:0:0:0:0:1]"),
    ] {
        let port = TcpListener::bind((host, 0)).await.unwrap().local_addr().unwrap().port();
        wrapper.env.insert("TUNNEL_LOCAL_HOST", host.into());
        wrapper.env.insert("TUNNEL_LOCAL_PORT", port.to_string());
        let text = wrapper.ok(&["start", "client"]).await;
        wrapper.ok(&["stop", "client"]).await;
        assert!(text.contains(&format!("固定 TCP 映射: {shown}:{port} → {HOST}:8080")), "{host}: {text}");
    }
}

#[tokio::test]
async fn the_foreground_role_reads_the_private_settings_file() {
    let mut wrapper = Wrapper::new();
    let (echo, exit) = (Tcp::echo().await, core().exit(HOST, 0, &[]).await);
    let port = TcpListener::bind((HOST, 0)).await.unwrap().local_addr().unwrap().port();
    let settings = wrapper.scratch.path().join("private env");
    let quoted = |value: &str| format!("'{value}'");
    let lines = [
        format!("TUNNEL_TOKEN_FILE={}", quoted(&wrapper.scratch.token())),
        format!("TUNNEL_TLS_CA_FILE={}", quoted(&fixture::path("tls-ca.pem"))),
        "TUNNEL_TLS_SERVER_NAME=localhost".to_owned(),
        format!("TUNNEL_SERVER={HOST}:{}", exit.port),
        format!("TUNNEL_LOCAL_PORT={port}"),
        format!("TUNNEL_TARGET={HOST}:{}", echo.port),
    ];
    fs::write(&settings, lines.join("\n")).unwrap();
    wrapper.env.retain(|name, _| !name.starts_with("TUNNEL_TLS") && *name != "TUNNEL_TOKEN_FILE");
    wrapper.env.insert("TUNNEL_ENV", settings.to_str().unwrap().into());
    let mut child = wrapper.command(&["fg", "client"]).kill_on_drop(true).spawn().unwrap();
    until("前台入口监听", Duration::from_secs(20), || std::net::TcpStream::connect((HOST, port)).is_ok()).await;
    round_trip(port, b"foreground").await;
    // 脚本把自己换成内核，信号直接到达角色。
    let pid = child.id().unwrap();
    assert_eq!(program(pid), Some(fs::canonicalize(CORE).unwrap()));
    assert!(Command::new("kill").arg(pid.to_string()).status().await.unwrap().success());
    assert!(soon(child.wait()).await.unwrap().success());
    assert_eq!(json!(wrapper.files()), json!([]));
}
