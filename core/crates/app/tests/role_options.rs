//! 从进程边界核对角色帮助、命令行覆盖和环境变量的编码。

use std::{ffi::OsStr, fs, os::unix::ffi::OsStrExt, process::Stdio};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
};
use wataru_lab::{console::Scratch, fixture, soon};

const CORE: &str = env!("CARGO_BIN_EXE_wataru-core");

fn command(role: &str) -> Command {
    let mut command = Command::new(CORE);
    command.arg(role).env_clear().kill_on_drop(true);
    command
}

fn invalid() -> &'static OsStr {
    OsStr::from_bytes(b"not-for-logs\xff")
}

async fn rejects_value(command: &mut Command, name: &str) {
    let output = soon(command.env(name, invalid()).output()).await.unwrap();
    assert_eq!(output.status.code(), Some(1), "{name}: {output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let message = String::from_utf8(output.stderr).unwrap();
    assert!(message.contains(name) && message.contains("UTF-8"), "{name}: {message}");
    assert!(!message.contains("not-for-logs"), "{name}: {message}");
}

#[tokio::test]
async fn null_policy_is_refused_before_listening() {
    let scratch = Scratch::new();
    let file = scratch.path().join("policy.json");
    fs::write(&file, "null").unwrap();
    let mut child = command("client")
        .env("TUNNEL_TOKEN", fixture::TOKEN)
        .args(["--server=127.0.0.1:1", "--port=0", "--policy-file"])
        .arg(&file)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
    assert!(soon(out.next_line()).await.unwrap().is_none(), "无效策略不得启用监听");
    let output = soon(child.wait_with_output()).await.unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("分流模式"));
}

#[tokio::test]
async fn invalid_server_settings_cannot_remove_limits_or_select_another_token() {
    for name in [
        "TUNNEL_ALLOW_TARGET",
        "TUNNEL_TOKEN_FILE",
        "TUNNEL_TOKEN",
        "TUNNEL_HOST",
        "TUNNEL_PORT",
        "TUNNEL_CONNECT_TIMEOUT_MS",
        "TUNNEL_HEARTBEAT_TIMEOUT_MS",
        "TUNNEL_STALL_TIMEOUT_MS",
        "TUNNEL_MAX_CONNECTIONS",
        "TUNNEL_DNS_TTL",
        "TUNNEL_TLS_CERT_FILE",
        "TUNNEL_TLS_KEY_FILE",
    ] {
        rejects_value(command("server").env("TUNNEL_TOKEN", fixture::TOKEN), name).await;
    }
}

#[tokio::test]
async fn invalid_client_settings_cannot_select_another_target_or_trust_store() {
    for name in ["TUNNEL_TARGET", "TUNNEL_SERVER", "TUNNEL_TLS_SERVER_NAME", "TUNNEL_TLS_CA_FILE"] {
        let mut client = command("client");
        client.env("TUNNEL_SERVER", "localhost").env("TUNNEL_TOKEN", fixture::TOKEN);
        // 即使错误地跳过了无效配置，也要在开始监听之前结束进程。
        client.args(["--policy-file", "/nonexistent/policy.json"]);
        rejects_value(&mut client, name).await;
    }
}

#[tokio::test]
async fn unused_and_overridden_values_do_not_prevent_a_restricted_start() {
    let scratch = Scratch::new();
    let mut server = command("server");
    for name in
        ["TUNNEL_TARGET", "TUNNEL_HOST", "TUNNEL_PORT", "TUNNEL_TOKEN_FILE", "TUNNEL_TOKEN", "TUNNEL_ALLOW_TARGET"]
    {
        server.env(name, invalid());
    }
    let mut child = server
        .args(["-h", "127.0.0.1", "--port=0", "--allow-target", "a.test:80"])
        .args(["--token-file", &scratch.token()])
        .args(["--cert-file", &fixture::path("tls-server.pem"), "--key-file", &fixture::path("tls-server-key.pem")])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    soon(async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if line.contains("仅允许目标 a.test:80") {
                return;
            }
        }
        panic!("出口未按指定限制启动");
    })
    .await;
    child.kill().await.unwrap();
}

async fn help(command: &mut Command, usage: &str) {
    let output = soon(command.env("TUNNEL_HOST", invalid()).output()).await.unwrap();
    assert!(output.status.success() && output.stderr.is_empty(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.starts_with(&format!("用法: {usage}")), "{text}");
}

#[tokio::test]
async fn each_public_role_shows_its_own_usage() {
    for role in ["client", "server", "daemon", "loopback", "version"] {
        help(command(role).arg("--help"), &format!("wataru-core {role}")).await;
    }
}

#[tokio::test]
async fn rules_requires_an_output_before_accessing_any_release() {
    let scratch = Scratch::new();
    for args in [vec!["", "absent"], vec![""]] {
        let output = soon(command("rules").current_dir(scratch.state()).args(args).output()).await.unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        let message = String::from_utf8(output.stderr).unwrap();
        assert!(message.contains("用法: wataru-core rules 输出文件"), "{message}");
    }
}

#[tokio::test]
async fn rules_help_neither_needs_a_release_nor_touches_output_files() {
    let scratch = Scratch::new();
    for flag in ["--help", "-h"] {
        let file = scratch.state().join(flag);
        fs::write(&file, "keep").unwrap();
        for args in [vec![flag], vec![flag, "absent"], vec!["out.json", flag]] {
            help(command("rules").current_dir(scratch.state()).args(args), "wataru-core rules ").await;
            assert_eq!(fs::read_to_string(&file).unwrap(), "keep");
            assert!(!scratch.state().join("out.json").exists());
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn packaged_server_help_uses_the_installed_command() {
    let scratch = Scratch::new();
    let server = scratch.path().join("wataru-server");
    std::os::unix::fs::symlink(CORE, &server).unwrap();
    help(Command::new(server).env_clear().arg("--help"), "wataru-server ").await;
}
