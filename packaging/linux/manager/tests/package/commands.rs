//! 命令文法、输出约定与不依赖监管者的命令。

use crate::support::{User, script};
use serde_json::{Value, json};
use std::{collections::BTreeSet, fs};

#[tokio::test]
async fn usage_errors_show_the_help_and_exit_with_one() {
    let user = User::new();
    let help = user.run(&["help"]).await;
    assert_eq!((help.code, &*help.stderr), (0, ""));
    assert!(help.stdout.starts_with("用法：twinferry <命令>"));
    for alias in ["--help", "-h"] {
        assert_eq!(user.run(&[alias]).await.stdout, help.stdout);
    }
    for args in [
        &["nonsense"][..],
        &["--version"],
        &["ip"],
        &["ip", "status", "now"],
        &["status", "extra"],
        &["help", "extra"],
        &["server", "setup"],
        &["server", "setup", "--udp"],
        &["server", "--host", "127.0.0.1"],
        &["uu", "doctor"],
        &["server", "login"],
        &["uu", "login", "extra"],
        &["cloudflare", "install"],
    ] {
        assert_eq!(user.run(args).await.reason(), help.stdout.trim_end(), "{args:?}");
    }
    // 用法错误不留下任何文件。
    assert_eq!(fs::read_dir(&user.home).unwrap().count(), 0);
}

#[tokio::test]
async fn queries_work_before_anything_is_configured() {
    let user = User::new();
    let empty = json!({ "manager": null, "components": {}, "errors": [] });
    assert_eq!(user.manage(&[], 3).await, empty);
    assert_eq!(user.manage(&["status"], 3).await, empty);
    assert_eq!(user.manage(&["stop"], 0).await, empty);
    let logs = user.run(&["logs"]).await;
    assert_eq!((logs.code, &*logs.stdout), (0, ""));
    let uu = user.manage(&["uu"], 3).await;
    assert_eq!(uu["unmanagedUU"], json!({ "role": "host", "session": "stopped" }));
    for args in [&["doctor"][..], &["ip", "status"], &["uu", "login"], &["start"], &["restart"], &["run"]] {
        assert_eq!(user.run(args).await.reason(), "请先运行 twinferry setup", "{args:?}");
    }
    assert!(!user.pid_file().exists());
}

#[tokio::test]
async fn the_version_covers_every_component() {
    let user = User::new();
    let output = user.run(&["version"]).await;
    let arch = if cfg!(target_arch = "x86_64") { "x64" } else { "arm64" };
    let expected = format!(
        "{{\n  \"twinferry\": \"1.2.3\",\n  \"arch\": \"{arch}\",\n  \"uu\": \"uu-host 0.0.0\",\n  \
         \"cloudflared\": \"cloudflared version 0.0.0 (test)\"\n}}\n"
    );
    assert_eq!(output.stdout, expected);
    fs::remove_file(user.root.join("bin/uu-host")).unwrap();
    let missing = user.root.join("bin/uu-host");
    assert_eq!(user.run(&["version"]).await.reason(), format!("spawn {} ENOENT", missing.display()));
}

#[tokio::test]
async fn a_reader_that_leaves_early_does_not_change_the_result() {
    let user = User::new();
    for (args, code) in [(&["status"][..], 3), (&["version"], 0), (&["nonsense"], 1)] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let mut command = user.command(args);
        let status = command.stdout(writer.try_clone().unwrap()).stderr(writer).status().await.unwrap();
        assert_eq!(status.code(), Some(code), "{args:?}");
    }
}

#[tokio::test]
async fn logs_show_the_last_lines_of_each_component() {
    let user = User::new();
    fs::create_dir_all(user.state()).unwrap();
    let lines = |from: u32| (from..=100).map(|line| format!("第 {line} 行\n")).collect::<String>();
    fs::write(user.state().join("uu.log"), lines(1)).unwrap();
    let single = user.run(&["logs"]).await;
    assert_eq!((single.code, single.stdout), (0, lines(21)));
    fs::write(user.state().join("server.log"), "出口\n").unwrap();
    fs::write(user.state().join("manager.log"), "不属于任何组件\n").unwrap();
    let all = user.run(&["logs"]).await.stdout;
    let title = |role: &str| format!("==> {} <==\n", user.state().join(format!("{role}.log")).display());
    assert_eq!(all, format!("{}出口\n\n{}{}", title("server"), title("uu"), lines(21)));
    assert_eq!(user.run(&["server", "logs"]).await.stdout, "出口\n");
    assert_eq!(user.run(&["cloudflare", "logs"]).await.stdout, "");
}

#[tokio::test]
async fn logging_in_hands_the_terminal_to_the_component() {
    let config = "valid.toml";
    let user = User::new();
    fs::write(user.home.join(config), "valid").unwrap();
    user.setup(&["--name", "127.0.0.1", "--uu-config", config, "--no-uu"]).await;
    // 未启用时也能先登录；退出码原样传回。
    let output = user.run(&["uu", "login"]).await;
    let path = user.home.join(config);
    assert_eq!((output.code, output.stdout), (7, format!("login --config {}\n", path.display())));
    script(&user.root.join("bin/uu-host"), "kill -KILL $$");
    assert_eq!(user.run(&["uu", "login"]).await.code, 1);
}

#[tokio::test]
async fn the_ip_status_reports_what_the_exit_would_need() {
    let user = User::configured(&[]).await;
    let status = user.manage(&["ip", "status"], 0).await;
    let keys: BTreeSet<_> = status.as_object().unwrap().keys().map(String::as_str).collect();
    let common = ["configured", "maxMTU", "tunDevice", "activeMTU", "forward4", "forward6"];
    assert_eq!(keys, BTreeSet::from(common));
    assert_eq!(
        (&status["configured"], &status["maxMTU"], &status["activeMTU"]),
        (&json!(false), &json!(1280), &Value::Null)
    );

    let helper = user.root.join("bin/twinferry-tun");
    let refused = user.run(&["setup", "--tun", "--mtu", "1400"]).await;
    assert!(refused.reason().starts_with("ENOENT: no such file or directory"), "{refused:?}");
    script(&helper, "[ \"$*\" = --check ] || exit 9\necho ' missing effective CAP_NET_ADMIN ' >&2\nexit 1\n");
    assert_eq!(user.setup(&["--tun", "--mtu", "1400"]).await["mtu"], 1400);
    let status = user.manage(&["ip", "status"], 0).await;
    assert_eq!((&status["maxMTU"], &status["helperReady"]), (&json!(1400), &json!(false)));
    assert_eq!(status["helperError"], "missing effective CAP_NET_ADMIN");
    let doctor = user.manage(&["doctor"], 1).await;
    assert_eq!((&doctor["checks"]["ip"], &doctor["checks"]["server"]["mtu"]), (&status, &json!(1400)));

    script(&helper, "exit 0\n");
    let doctor = user.manage(&["doctor"], 0).await;
    assert_eq!(doctor["checks"]["ip"]["helperReady"], true);
    assert_eq!(doctor["checks"]["ip"].get("helperError"), None);
}
