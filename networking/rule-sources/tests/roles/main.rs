//! 两个角色作为独立进程的行为：一个请求进，一个 JSON 出，不向标准错误写任何内容。

use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Command, Stdio},
};

/// 标准输出的原文。每种失败都写在结果里，进程本身总是正常退出。
fn run(role: &str, input: impl AsRef<[u8]>) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rule-sources-fixture"))
        .arg(role)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // 请求过长时，进程不等读完就会退出。
    let _ = child.stdin.take().unwrap().write_all(input.as_ref());
    let output = child.wait_with_output().unwrap();
    assert_eq!((output.status.code(), String::from_utf8(output.stderr).unwrap()), (Some(0), String::new()));
    String::from_utf8(output.stdout).unwrap()
}

fn error(message: &str) -> String {
    json!({ "error": message }).to_string()
}

#[test]
fn a_refused_download_does_not_repeat_the_address() {
    let refused = run("download", r#"{"url":"https://u:pass@feed.example/?secret=hidden"}"#);
    assert_eq!(refused, error("仅支持无登录信息的 HTTPS 标准端口，且不允许跨站重定向。"));

    // 没有程序在监听这个端口。
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let request = json!({ "url": "https://feed.example/?secret=hidden", "port": port, "resolver": "cloudflare" });
    let failed = run("download", request.to_string());
    assert_eq!(failed, error("代理下载失败，请检查所选入口、加密 DNS 与证书。未改为直连。"));
}

#[test]
fn malformed_download_requests_are_answered_in_words() {
    for input in ["", "{", "null", "{} {}"] {
        assert_eq!(run("download", input), error("订阅请求无效。"), "{input:?}");
    }
    assert_eq!(run("download", "{}"), error("订阅地址无效。"));
    let padded = |length: usize| format!("{{}}{}", " ".repeat(length - 2));
    assert_eq!(run("download", padded(16_384)), error("订阅地址无效。"));
    assert_eq!(run("download", padded(16_385)), error("订阅地址过长。"));
}

#[test]
fn the_bundled_rules_can_be_inspected_and_restored_without_a_network() {
    let folder = std::env::temp_dir().join(format!("twinferry-roles-{}", std::process::id()));
    fs::create_dir(&folder).unwrap();
    let (file, local) = (folder.join("recommended.json"), folder.join("rules.json"));
    fs::write(&local, "local").unwrap();
    let request =
        |action: &str, file: &PathBuf| run("recommended", json!({ "action": action, "path": file }).to_string());

    let status = request("status", &file);
    assert!(!file.exists());
    let reply: Value = serde_json::from_str(status.strip_suffix('\n').unwrap()).unwrap();
    let fields: Vec<_> = reply.as_object().unwrap().keys().collect();
    assert_eq!(fields, ["ok", "source", "url", "version", "digest", "count", "bundled", "domains"]);
    assert_eq!((&reply["ok"], &reply["bundled"], &reply["count"]), (&json!(true), &json!(true), &json!(225_835)));
    assert_eq!(reply["source"], "Loyalsoldier/v2ray-rules-dat");
    assert_eq!(reply["url"], "https://api.github.com/repos/Loyalsoldier/v2ray-rules-dat/releases/latest");

    let failed = "{\"ok\":false,\"error\":\"无法读取或更新推荐规则，请检查更新线路和快照。\"}\n";
    assert_eq!(request("update", &file), failed);
    assert_eq!(request("restore", &local), failed);
    for input in ["", "{", "null", "[]", "{}"] {
        assert_eq!(run("recommended", input), failed, "{input:?}");
    }
    assert_eq!(run("recommended", " ".repeat(16_385)), failed);
    assert!(!file.exists());

    assert_eq!(request("restore", &file), status);
    assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::read(&local).unwrap(), b"local");
    fs::remove_dir_all(&folder).unwrap();
}
