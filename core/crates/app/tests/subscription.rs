//! 订阅校验作为独立进程的行为：一个请求进，一行 JSON 出，结论同时体现在退出码上。

use serde_json::json;
use std::{
    io::Write,
    process::{Command, Stdio},
};

/// 退出码和标准输出的原文。标准错误必须为空。
fn validate(request: &str) -> (Option<i32>, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_twinferry-core"))
        .args(["subscription", "validate"])
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(request.as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(String::from_utf8(output.stderr).unwrap(), "");
    (output.status.code(), String::from_utf8(output.stdout).unwrap())
}

#[test]
fn a_candidate_is_judged_by_exit_code_and_one_line_of_json() {
    let id = "0A1B2C3D-4E5F-6071-8293-000000000001";
    let request = |target: &str| {
        let rule = json!({ "type": "MATCH", "value": "", "policy": "P", "noResolve": false, "line": 7 });
        let source =
            json!({ "id": id, "allowResolve": false, "rules": [rule], "providers": [], "mapping": { "P": target } });
        json!({ "targets": ["entry"], "snapshot": { "version": 1, "revision": id, "sources": [source] } }).to_string()
    };
    assert_eq!(validate(&request("entry")), (Some(0), "{\"valid\":true}\n".to_owned()));
    let failed = json!({ "valid": false, "error": "请重新关联本机入口或启用的策略组", "sourceID": id, "line": 7 });
    assert_eq!(validate(&request("removed-entry")), (Some(1), format!("{failed}\n")));
    assert_eq!(validate("{"), (Some(1), "{\"valid\":false,\"error\":\"候选订阅数据无效\"}\n".to_owned()));
}
