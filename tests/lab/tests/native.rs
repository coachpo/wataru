//! 控制台测试使用的出口、目标和更新后的内核。

mod support;

use serde_json::{Value, json};
use std::{fs, os::unix::fs::symlink, time::Duration};
use support::{LAB, Running, Stage};
use tokio::{io::AsyncWriteExt, process::Command};
use twinferry_base::{Target, config::Token};
use twinferry_lab::{HOST, datagram, route::Hop, soon, target::NAME, until};
use twinferry_tunnel::{Tunnel, open::Exit};

const PATIENCE: Duration = Duration::from_secs(10);

/// 使用夹具写出的凭据连接它的出口。
fn exit(stage: &Stage, port: u16, token: &str) -> Exit {
    let mut exit = datagram::exit(HOST, port);
    exit.identity.token = Token::parse(&stage.read(token)).unwrap();
    exit
}

async fn request(tunnel: &Tunnel, address: &str) {
    let request = format!("GET {address} HTTP/1.1\r\nHost: site.test\r\nConnection: close\r\n\r\n");
    tunnel.write(request.into_bytes()).await.unwrap();
}

async fn page(tunnel: Tunnel, address: &str) -> String {
    request(&tunnel, address).await;
    let mut page = Vec::new();
    while let Some(chunk) = soon(tunnel.read()).await.unwrap() {
        page.extend_from_slice(&chunk);
    }
    String::from_utf8(page).unwrap()
}

#[tokio::test]
async fn the_named_exit_serves_a_site_and_leaves_marks() {
    let stage = Stage::new();
    let mut command = Command::new(LAB);
    command.args(["native", "named"]).current_dir(stage.path()).env("TUNNEL_STATE_DIR", stage.path().join("state"));
    let mut process = Running::start(&mut command);
    until("公布端口", PATIENCE, || stage.path().join("ports.json").exists()).await;
    let ports: Value = serde_json::from_str(&stage.read("ports.json")).unwrap();
    let [port, plain, _] = ["exit", "plain", "secure"].map(|key| u16::try_from(ports[key].as_u64().unwrap()).unwrap());
    let marked = |name: &str| stage.path().join(name).exists();

    let stranger = exit(&stage, port, "wrong.token");
    assert_eq!(datagram::tcp(&stranger, Target::new(HOST, plain)).await.err().unwrap().code(), "ERR_TUNNEL_AUTH");
    let known = exit(&stage, port, "client.token");
    let direct = page(datagram::tcp(&known, Target::new(HOST, plain)).await.unwrap(), "/ok").await;
    assert!(direct.starts_with("HTTP/1.1 200 ") && direct.ends_with("\r\n\r\nlocal-fixture") && !marked("resolved"));
    let named = page(datagram::tcp(&known, Target::new(NAME, plain)).await.unwrap(), "/missing").await;
    assert!(named.starts_with("HTTP/1.1 404 ") && marked("resolved"));

    let check = datagram::tcp(&known, Target::new(NAME, plain)).await.unwrap();
    request(&check, "/pending").await;
    until("检查到达目标", PATIENCE, || marked("waiting")).await;
    assert!(!marked("cancelled"));
    drop(check);
    until("目标看到检查离开", PATIENCE, || marked("cancelled")).await;

    // 固定映射只是一段转发，业务停在响应中，直到映射断开。
    let mapping = Hop::start(plain, 0).await;
    let command = format!("fixed {}\n", mapping.port);
    process.input.as_mut().unwrap().write_all(command.as_bytes()).await.unwrap();
    until("业务收到正文", PATIENCE, || marked("business")).await;
    assert!(!marked("released"));
    mapping.sever();
    until("业务结束", PATIENCE, || marked("released")).await;

    process.input = None;
    let (status, errors) = process.ended().await;
    assert!(status.success(), "{errors}");
}

#[tokio::test]
async fn a_kernel_is_replaced_on_disk_after_it_has_started() {
    let stage = Stage::new();
    // 像真正的适配器那样，每次应答都询问自己所在位置上的程序。
    let script = r#"#!/bin/sh
if [ "$1" = version ]; then echo current; exit; fi
while read -r request; do printf '{"outcome":"succeeded","version":"%s","role":"%s"}\n' "$("$0" version)" "$1"; done
"#;
    let kernel = stage.program("twinferry-core", script);
    let mut updated =
        Running::start(Command::new(LAB).arg("updated").arg(&kernel).args(["desktop", "--state-dir", "/"]));
    updated.input.as_mut().unwrap().write_all(b"{}\n").await.unwrap();
    assert_eq!(updated.event().await, json!({"outcome": "succeeded", "version": "0.0.1", "role": "desktop"}));
    updated.input = None;
    let (status, errors) = updated.ended().await;
    assert!(status.success(), "{errors}");
    assert_eq!(fs::read_dir(stage.path()).unwrap().count(), 1, "副本没有删除");
    assert_eq!(fs::read_to_string(kernel).unwrap(), script);
}

/// 测试中途失败时留下的实例。监管者逐字核对启动它的一方使用的路径，在 macOS 上当前目录往往是另一种写法。
#[tokio::test]
async fn an_instance_left_behind_is_stopped_under_the_paths_the_app_used() {
    let stage = Stage::new();
    // 第一次停止恰逢状态变化。
    let script = r#"#!/bin/sh
echo "$0 $*" > "$3/launched"
refused=
while read -r request; do
  id=${request#*'"requestID":"'} data='{"state":"absent"}'
  case $request in *'"action":"stop"'*)
    if [ -z "$refused" ]; then
      refused=1
      printf '{"requestID":"%s","outcome":"failed","error":{"code":"ERR_CONFLICT"}}\n' "${id%%\"*}"
      continue
    fi
    rm "$3/client.pid" ;;
  esac
  if [ -e "$3/client.pid" ]; then data='{"state":"listening"}'; fi
  printf '{"requestID":"%s","outcome":"succeeded","data":%s}\n' "${id%%\"*}" "$data"
done
"#;
    let kernel = stage.program("kernel", script);
    let app = stage.path().join("app");
    fs::create_dir(stage.path().join("real")).unwrap();
    symlink("real", &app).unwrap();

    let state = app.join("state");
    let mut command = Command::new(LAB);
    command.args(["native", "named"]).current_dir(&app).env("TWINFERRY_CORE", &kernel).env("TUNNEL_STATE_DIR", &state);
    let mut process = Running::start(&mut command);
    until("公布端口", PATIENCE, || app.join("ports.json").exists()).await;
    fs::create_dir(&state).unwrap();
    fs::write(state.join("client.pid"), "1\n").unwrap();
    process.input = None;
    let (status, errors) = process.ended().await;
    assert_eq!(status.code(), Some(1), "留下实例的测试不算成功");
    assert!(!state.join("client.pid").exists(), "{errors}");
    let launched = fs::read_to_string(state.join("launched")).unwrap();
    let state = state.to_str().unwrap();
    assert_eq!(launched, format!("{}/reclaim desktop --state-dir {state}\n", app.to_str().unwrap()));
}
