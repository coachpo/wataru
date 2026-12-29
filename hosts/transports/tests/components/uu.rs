//! UU 组件的一次性命令。

use crate::stage::{Frozen, Stage, is_alive};
use serde_json::{Value, json};
use std::{cell::Cell, collections::BTreeMap, env, fs, os::unix::fs::PermissionsExt};
use wataru_base::{Abort, Fault};
use wataru_transports::uu::{Command, check, run};

#[tokio::test]
async fn only_a_matching_component_passes_the_check() {
    let stage = Stage::new();
    let dir = stage.path("state");
    let version =
        |name: &str, data: Value| stage.script(name, &format!("echo '{}'", json!({"event": "result", "data": data})));
    let good = version("good", json!({"name": "uu-client", "version": "0.1.0", "control": 1}));
    check(&good, &dir).await.unwrap();

    for data in [json!({"name": "uu-client", "control": 2}), json!({"name": "uu-host", "control": 1}), json!(null)] {
        let fault = check(&version("other", data), &dir).await.unwrap_err();
        assert_eq!(fault.code(), "ERR_PROJECT");
        assert_eq!(fault.to_string(), "内置 UU 组件与 Wataru 不配套，请重新安装应用。");
        assert_eq!((fault.field.as_deref(), fault.capability.as_deref()), (Some("corePath"), Some("uu")));
    }

    let plain = stage.path("plain");
    fs::write(&plain, "not a program").unwrap();
    fs::set_permissions(&plain, fs::Permissions::from_mode(0o755)).unwrap();
    let locked = version("locked", json!({"name": "uu-client", "control": 1}));
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o644)).unwrap();
    let silent = stage.script("silent", "exit 0");
    for helper in [stage.path("absent"), plain, locked, silent] {
        let fault = check(&helper, &dir).await.unwrap_err();
        assert_eq!(fault.code(), "ERR_UU_HELPER", "{helper}");
        assert_eq!(fault.to_string(), "内置 UU 组件无法运行，请重新安装应用。");
    }
}

#[tokio::test]
async fn login_hands_over_events_in_order_and_keeps_the_component_isolated() {
    let stage = Stage::new();
    let (component, dir) = (stage.fake("uu", ""), stage.path("state"));
    let (signal, mut seen) = (Abort::new(), Vec::new());
    let work = run(&component.path, &dir, Command::Login, &signal, |event| seen.push(event));
    let qr = json!({"event": "qr", "width": 21, "modules": "01".repeat(220) + "1"});
    let scanned = json!({"event": "progress", "state": "scanned"});
    let script = async {
        let mut puppet = component.started().await;
        assert_eq!(puppet.args(), ["--json", "--state-dir", &dir, "login"]);
        // 测试进程本身带有 HOME 等变量，组件只能得到这两个。
        let own = ["LANG", "PATH"].into_iter().filter_map(|name| Some((name.to_owned(), env::var(name).ok()?)));
        assert_eq!(puppet.env(), own.collect::<BTreeMap<_, _>>());
        puppet.print(&qr).await;
        puppet.print("{\"event\":\"qr\",\"wid").await;
        puppet.print(&scanned).await;
        puppet.print(json!({"event": "result", "data": {"state": "authorized"}})).await;
        puppet.exit(0).await;
    };
    let (result, ()) = tokio::join!(work, script);
    assert_eq!(result.unwrap(), json!({"state": "authorized"}));
    assert_eq!(seen, [qr, scanned]);
}

#[tokio::test]
async fn short_commands_return_the_answer_or_the_reason() {
    let stage = Stage::new();
    let answer = |name: &str, event: Value, status: i32| stage.script(name, &format!("echo '{event}'; exit {status}"));
    let execute = async |helper: &str, command| run(helper, "/state", command, &Abort::new(), |_| {}).await;

    let devices = json!({"devices": [{"id": "linux-1", "name": "书房 Linux", "online": true}]});
    let helper = answer("devices", json!({"event": "result", "data": devices}), 0);
    assert_eq!(execute(&helper, Command::Devices).await.unwrap(), devices);

    // 组件说明原因后立即退出，最后一行不能丢。
    let helper = answer("denied", json!({"event": "error", "code": "login_required", "message": "sign in"}), 1);
    for command in [Command::Devices, Command::Logout, Command::Status].repeat(10) {
        let fault = execute(&helper, command).await.unwrap_err();
        assert_eq!((fault.code(), fault.to_string().as_str()), ("ERR_UU_LOGIN_REQUIRED", "sign in"));
    }

    let fault = execute(&stage.script("broken", "exit 1"), Command::Status).await.unwrap_err();
    assert_eq!((fault.code(), fault.to_string().as_str()), ("ERR_UU_HELPER", "内置 UU 组件没有应答"));
    let fault = execute(&stage.path("absent"), Command::Status).await.unwrap_err();
    assert_eq!((fault.code(), fault.to_string().as_str()), ("ERR_UU_HELPER", "无法启动内置 UU 组件"));
}

#[tokio::test]
async fn a_cancelled_login_returns_only_after_the_component_has_exited() {
    let stage = Stage::new();
    // 时钟不走动，组件不会因为宽限期结束而被终止。
    let _clock = Frozen::new();
    let (component, dir) = (stage.fake("uu", ""), stage.path("state"));
    let (signal, released) = (Abort::new(), Cell::new(false));
    let work = async {
        let result = run(&component.path, &dir, Command::Login, &signal, |_| {}).await;
        assert!(released.get(), "组件退出之前就回报了取消");
        result
    };
    let script = async {
        let mut puppet = component.started().await;
        let pid = puppet.pid();
        signal.abort(Fault::aborted("用户离开"));
        assert_eq!(puppet.heard().await, None, "取消以关闭标准输入表示");
        // 取消与结果交错时仍以取消为准。
        puppet.print(json!({"event": "result", "data": {"state": "authorized"}})).await;
        released.set(true);
        puppet.exit(0).await;
        pid
    };
    let (result, pid) = tokio::join!(work, script);
    let fault = result.unwrap_err();
    assert_eq!((fault.code(), fault.to_string().as_str()), ("ABORT_ERR", "操作已取消"));
    assert!(!is_alive(pid));

    // 已经取消的命令不再启动组件。
    let again = run(&component.path, &dir, Command::Login, &signal, |_| {}).await;
    assert_eq!(again.unwrap_err().code(), "ABORT_ERR");
    assert!(component.is_idle());
}
