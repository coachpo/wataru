//! 启动、查询、停止，以及组件之间的隔离。

use crate::support::{User, environment, eventually, gone, kill, mode, pid};
use rustix::process::Signal;
use serde_json::{Value, json};
use std::{cell::Cell, collections::BTreeSet, fs, net::SocketAddr};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    process::Command,
    select,
};
use wataru_base::{
    Abort, Target,
    config::{Env, HEARTBEAT, load_token},
    resolve::Resolver,
};
use wataru_tunnel::open::{Exit, Identity, open_tcp};

/// 用 `setup` 交给客户端的材料经出口往返一次，核对半关闭之后仍能收到应答。
async fn traffic(profile: &Value) {
    let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let text = |field: &str| profile[field].as_str().unwrap();
    let token = load_token(Some(text("tokenFile")), &Env::default()).unwrap();
    let port = profile["port"].as_u64().unwrap().try_into().unwrap();
    let exit = Exit {
        server: Target::new(text("address"), port),
        resolver: Resolver::new(std::time::Duration::ZERO),
        identity: Identity::load(text("serverName"), Some(text("caFile")), token).unwrap(),
        avoid: None,
        connect: std::time::Duration::from_secs(5),
        heartbeat: HEARTBEAT,
        stall: wataru_base::config::STALL,
    };
    let target = Target::new("127.0.0.1", site.local_addr().unwrap().port());
    let echo = async {
        let (mut stream, _) = site.accept().await.unwrap();
        let mut request = Vec::new();
        stream.read_to_end(&mut request).await.unwrap();
        stream.write_all(&request).await.unwrap();
    };
    let client = async {
        let tunnel = open_tcp(&exit, &target, &Abort::new(), &|_| {}).await.unwrap();
        let payload = vec![7; 40_000];
        tunnel.write(payload.clone()).await.unwrap();
        tunnel.finish();
        let mut answer = Vec::new();
        while let Some(chunk) = tunnel.read().await.unwrap() {
            answer.extend_from_slice(&chunk);
        }
        assert_eq!(answer, payload);
    };
    tokio::join!(echo, client);
}

#[tokio::test]
async fn components_run_until_they_are_stopped() {
    let user = User::new();
    let profile = user.setup(&["--name", "127.0.0.1", "--port", &user.port, "--uu", "--udp"]).await;
    let started = user.manage(&["start"], 0).await;
    let manager = pid(&started["manager"]);
    let [server, uu, cloudflare] = ["server", "uu", "cloudflare"].map(|role| &started["components"][role]);
    assert_eq!(server["listening"], json!({ "host": "127.0.0.1", "port": profile["port"] }));
    assert_eq!((&server["state"], &uu["state"]), (&json!("listening"), &json!("running")));
    assert_eq!(uu["account"], json!({ "role": "host", "session": "waiting_login" }));
    assert_eq!(*cloudflare, json!({ "enabled": false, "state": "disabled", "restarts": 0 }));
    assert_eq!(started["errors"], json!([]));

    // 重复启动不改变正在运行的进程。
    assert_eq!(user.manage(&["start"], 0).await, started);
    assert_eq!(user.manage(&["status"], 0).await, started);
    let single = user.manage(&["server", "status"], 0).await;
    assert_eq!(single, json!({ "manager": manager, "components": { "server": server }, "errors": [] }));
    let refused = user.manage(&["cloudflare", "start"], 1).await;
    assert_eq!(refused["errors"], json!(["cloudflare 未启用，请先运行 wataru setup"]));
    assert_eq!(user.manage(&["cloudflare", "stop"], 0).await["errors"], json!([]));

    let doctor = user.manage(&["doctor"], 0).await;
    let expected = json!({ "capabilities": { "udp": true, "ip": false }, "mtu": 0, "peerAddress": "127.0.0.1" });
    assert_eq!(doctor["checks"]["server"]["authenticated"], expected);
    assert_eq!(doctor["checks"]["server"]["fingerprint"], profile["fingerprint"]);
    assert_eq!(doctor["checks"]["uu"], json!({ "valid": true, "role": "host" }));
    assert_eq!((&doctor["manager"], &doctor["components"]), (&json!(manager), &started["components"]));
    traffic(&profile).await;

    for args in [&["setup", "--no-uu"][..], &["install"], &["uninstall"]] {
        let reason = if args[0] == "setup" {
            "配置前请先用 wataru stop 停止服务"
        } else {
            "切换安装目录前请先停止服务"
        };
        assert_eq!(user.run(args).await.reason(), reason);
    }
    let restarted = user.manage(&["restart"], 0).await;
    assert_eq!(restarted["manager"], manager);
    assert_ne!(restarted["components"]["server"]["pid"], server["pid"]);
    traffic(&profile).await;

    let stopped = user.manage(&["stop"], 0).await;
    let exit = &stopped["components"]["server"]["lastExit"];
    assert_eq!((&exit["code"], &exit["signal"]), (&json!(0), &Value::Null));
    assert_eq!((&stopped["manager"], &stopped["components"]["uu"]["state"]), (&Value::Null, &json!("stopped")));
    gone(manager).await;
    let left: BTreeSet<_> =
        fs::read_dir(user.state()).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
    assert_eq!(left, BTreeSet::from(["manager.log", "server.log", "uu.log"].map(str::to_owned)));
    assert_eq!(user.log("manager"), "");
    let log = user.log("server");
    let pid = pid(&server["pid"]);
    assert!(log.contains(&format!("Z [wataru] 启动 pid={pid}\n")), "{log}");
    assert!(log.contains("收到 SIGTERM，正在关闭…\n") && log.contains("Z [wataru] 退出 code=0 signal=null\n"), "{log}");
    assert_eq!(
        user.manage(&["status"], 3).await["components"]["server"],
        json!({ "enabled": true, "state": "stopped", "restarts": 0 })
    );
}

#[tokio::test]
async fn a_wildcard_listener_is_probed_through_loopback() {
    let user = User::configured(&["--host", "0.0.0.0"]).await;
    let started = user.manage(&["start"], 0).await;
    assert_eq!(started["components"]["server"]["listening"]["host"], "0.0.0.0");
    let doctor = user.manage(&["doctor"], 0).await;
    assert_eq!(doctor["checks"]["server"]["authenticated"]["peerAddress"], "127.0.0.1");
    // 出口换了凭据而没有重启，诊断不能说它可用。
    let token = user.config_file().with_file_name("identity/client.token");
    fs::write(&token, "_jgluoPAuWfa9knrocl1d8UL95tDSN4u25CmhQnCAzU\n").unwrap();
    let doctor = user.manage(&["doctor"], 1).await;
    assert_eq!(doctor["checks"]["server"], json!({ "error": "客户端凭据认证失败" }));
    assert_eq!(doctor["components"]["server"]["state"], "listening");
    user.stop().await;
}

#[tokio::test]
async fn one_component_can_run_without_the_others() {
    let user = User::configured(&["--uu"]).await;
    let started = user.manage(&["uu", "start"], 0).await;
    assert_eq!(started["components"].as_object().unwrap().len(), 1);
    let status = user.manage(&["status"], 1).await;
    let states = ["server", "uu"].map(|role| &status["components"][role]["state"]);
    assert_eq!((&status["manager"], states), (&started["manager"], [&json!("stopped"), &json!("running")]));
    // 最后一个组件停止后，监管者随之退出。
    assert_eq!(user.manage(&["uu", "stop"], 0).await["manager"], Value::Null);
    gone(pid(&started["manager"])).await;
}

#[tokio::test]
async fn processes_receive_only_what_their_role_needs() {
    let user = User::configured(&["--uu"]).await;
    fs::write(user.home.join("card"), "9").unwrap();
    user.setup(&["--cloudflare-token", "card"]).await;
    let command = user.command_after("umask 022; ulimit -Sn 256", &["start"]);
    let report = user.finish(command).await.json();
    let manager = pid(&report["manager"]);
    let component = |role: &str| pid(&report["components"][role]["pid"]);
    let names = |list: &[&str]| list.iter().map(|name| (*name).to_owned()).collect::<BTreeSet<_>>();
    let shell = ["HOME", "LANG", "PATH", "TERM", "XDG_CONFIG_HOME", "XDG_STATE_HOME"];
    assert_eq!(environment(manager), names(&[&shell[..], &["WATARU_CHANNEL"]].concat()));
    let server = names(&["LANG", "PATH", "WATARU_SUPERVISED", "WATARU_CHANNEL"]);
    assert_eq!(environment(component("server")), server);
    let uu = names(&["HOME", "LANG", "PATH", "TERM", "XDG_STATE_HOME"]);
    assert_eq!(environment(component("uu")), uu);
    assert_eq!(environment(component("cloudflare")), names(&["HOME", "LANG", "PATH"]));

    let program = fs::canonicalize(user.root.join("bin/wataru")).unwrap();
    for pid in [manager, component("server")] {
        assert_eq!(fs::read_link(format!("/proc/{pid}/exe")).unwrap(), program);
    }
    for pid in [manager, component("server"), component("uu"), component("cloudflare")] {
        assert_eq!(fs::read_link(format!("/proc/{pid}/cwd")).unwrap(), user.state());
        // 组件自己创建的文件也只有本用户可以访问。
        let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
        assert!(status.contains("\nUmask:\t0077\n"), "{status}");
        // 每条连接至少占两个描述符，不能停在调用者的软上限。
        let limits = fs::read_to_string(format!("/proc/{pid}/limits")).unwrap();
        let files = limits.lines().find(|line| line.starts_with("Max open files")).unwrap();
        assert!(files.split_whitespace().nth(3).unwrap().parse::<u64>().unwrap() > 256, "{files}");
    }
    // 会话首领就是监管者自己，启动命令所在的终端关闭不影响它。
    let stat = fs::read_to_string(format!("/proc/{manager}/stat")).unwrap();
    assert_eq!(stat.rsplit(") ").next().unwrap().split(' ').nth(3), Some(&*manager.to_string()));
    let socket = user.state().join(format!(".wataru-{manager}.sock"));
    for (path, expected) in [
        (user.state(), 0o700),
        (user.state().join("cloudflare"), 0o700),
        (socket, 0o600),
        (user.pid_file(), 0o600),
        (user.state().join("manager.log"), 0o600),
        (user.state().join("uu.log"), 0o600),
    ] {
        assert_eq!(mode(&path), expected, "{}", path.display());
    }
    let arguments = fs::read(format!("/proc/{}/cmdline", component("server"))).unwrap();
    let arguments = String::from_utf8(arguments).unwrap();
    assert!(arguments.contains("\0--token-file\0") && !arguments.contains("--udp"), "{arguments}");
    let card = user.home.join("card");
    let line = format!(
        "arguments: tunnel --config {} --no-autoupdate --metrics 127.0.0.1:0 --grace-period 5s run --token-file {}\n",
        user.root.join("examples/cloudflared.yml").display(),
        card.display()
    );
    assert!(user.log("cloudflare").contains(&line));
    user.stop().await;
}

#[tokio::test]
async fn a_background_manager_does_not_hold_the_callers_pipes() {
    let user = User::configured(&[]).await;
    // 调用者把其他描述符也留给了命令，例如测试框架或日志管道。
    let command = user.command_after("exec 3>&1 4>&2", &["start"]);
    // 管道读到结束才返回。监管者若仍占着写端，这里会一直等待。
    let report = user.finish(command).await;
    assert_eq!(report.code, 0, "{report:?}");
    user.stop().await;
}

#[tokio::test]
async fn an_occupied_port_is_not_mistaken_for_the_exit() {
    let user = User::new();
    let busy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address: SocketAddr = busy.local_addr().unwrap();
    user.setup(&["--name", "127.0.0.1", "--port", &address.port().to_string(), "--uu"]).await;
    let report = user.manage(&["start"], 1).await;
    assert_eq!(report["manager"], Value::Null);
    let log = user.state().join("server.log");
    assert_eq!(report["errors"], json!([format!("server 启动失败，详见 {}", log.display())]));
    // 没有出口时不启动其他组件。
    let states = ["server", "uu"].map(|role| &report["components"][role]["state"]);
    assert_eq!(states, [&json!("failed"), &json!("stopped")]);
    assert_eq!(report["components"]["server"]["lastExit"]["code"], 1);
    assert!(user.log("server").contains(&format!("错误: 端口 {} 已被占用\n", address.port())));
    assert!(!user.pid_file().exists());
    // 停机时的诊断只看配置，不算故障。
    assert_eq!(user.manage(&["doctor"], 0).await["manager"], Value::Null);
}

#[tokio::test]
async fn replaced_certificates_are_refused_at_every_start() {
    let user = User::configured(&[]).await;
    let ca = user.config_file().with_file_name("identity/ca.pem");
    let saved = fs::read(&ca).unwrap();
    fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../core/test/fixtures/tls-ca.pem"), &ca).unwrap();
    let doctor = user.manage(&["doctor"], 1).await;
    let reason = doctor["checks"]["server"]["error"].as_str().unwrap();
    assert!(reason.starts_with("客户端 TLS 信任校验失败："), "{reason}");
    let report = user.manage(&["start"], 1).await;
    assert_eq!((&report["manager"], &report["errors"]), (&Value::Null, &json!([reason])));
    fs::write(&ca, saved).unwrap();
    // 没有监管者时，重启等同启动。
    assert_eq!(user.manage(&["restart"], 0).await["components"]["server"]["state"], "listening");
    user.stop().await;
}

#[tokio::test]
async fn an_independent_uu_host_is_neither_adopted_nor_stopped() {
    let user = User::configured(&["--uu"]).await;
    let mut command = Command::new(user.root.join("bin/uu-host"));
    command.arg("run").env("XDG_STATE_HOME", user.home.join("state")).kill_on_drop(true);
    let mut standalone = command.spawn().unwrap();
    let status = eventually("独立实例", async || {
        let report = user.run(&["uu", "status"]).await.json();
        (report["unmanagedUU"]["session"] == "waiting_login").then_some(report)
    })
    .await;
    assert_eq!(status["components"]["uu"]["state"], "stopped");
    assert_eq!(user.manage(&["status"], 3).await.get("unmanagedUU"), None);
    let partial = user.manage(&["start"], 1).await;
    assert_eq!(partial["errors"], json!(["账号已有 uu-host 实例；请先停止原实例，不会接管已有进程"]));
    let states = ["server", "uu"].map(|role| &partial["components"][role]["state"]);
    assert_eq!(states, [&json!("listening"), &json!("failed")]);
    user.manage(&["uu", "restart"], 1).await;
    user.stop().await;
    assert!(standalone.try_wait().unwrap().is_none());
    kill(standalone.id().unwrap(), Signal::TERM);
    standalone.wait().await.unwrap();
}

#[tokio::test]
async fn the_connector_reports_its_own_failures_and_readiness() {
    let user = User::configured(&["--uu"]).await;
    let card = user.home.join("connector.token");
    fs::write(&card, "invalid").unwrap();
    user.setup(&["--cloudflare-token", card.to_str().unwrap()]).await;
    let partial = user.manage(&["start"], 1).await;
    let states = ["server", "uu", "cloudflare"].map(|role| &partial["components"][role]["state"]);
    assert_eq!(states, [&json!("listening"), &json!("running"), &json!("failed")]);
    assert_eq!(partial["errors"], json!(["Cloudflare 连接器令牌格式错误"]));
    assert_eq!(partial["components"]["cloudflare"].get("edgeReady"), None);
    assert_eq!(
        user.manage(&["cloudflare", "status"], 1).await["components"]["cloudflare"]["error"],
        partial["errors"][0]
    );
    assert_eq!(
        user.manage(&["doctor"], 1).await["checks"]["cloudflare"],
        json!({ "tokenFile": card, "readable": true })
    );

    // 就绪接口由本代连接器报告的端口查询。
    let ready = TcpListener::bind("127.0.0.1:0").await.unwrap();
    fs::write(&card, ready.local_addr().unwrap().port().to_string()).unwrap();
    let status = Cell::new("503 Service Unavailable");
    let endpoint = async {
        loop {
            let (mut stream, _) = ready.accept().await.unwrap();
            let answer = format!("HTTP/1.1 {}\r\nContent-Length: 0\r\n\r\n", status.get());
            stream.write_all(answer.as_bytes()).await.unwrap();
        }
    };
    let queries = async {
        let restarted = user.manage(&["cloudflare", "restart"], 0).await;
        assert_eq!(restarted["components"]["cloudflare"]["state"], "running");
        assert_eq!(restarted["components"]["cloudflare"].get("error"), None);
        // 端口在就绪之后才报告，此前为空。
        user.until("cloudflare", |component| component["edgeReady"] == false).await;
        status.set("200 OK");
        user.until("cloudflare", |component| component["edgeReady"] == true).await;
    };
    select! {
        () = queries => {}
        () = endpoint => unreachable!("一直应答"),
    }
    drop(ready);
    let component = user.manage(&["cloudflare", "status"], 0).await["components"]["cloudflare"].clone();
    assert_eq!(component["edgeReady"], Value::Null);
    assert!(component.as_object().unwrap().contains_key("edgeReady"));

    // 连接器反复退出不影响其他组件。
    fs::write(&card, "offline").unwrap();
    user.run(&["cloudflare", "restart"]).await;
    let waiting = |component: &Value| component["state"] == "backoff" && component["restarts"] != 0;
    let component = user.until("cloudflare", waiting).await;
    assert_eq!((&component["lastExit"]["code"], component.get("pid")), (&json!(1), None));
    assert!(component["retryAt"].as_str().unwrap().ends_with('Z'));
    let status = user.run(&["status"]).await.json();
    for role in ["server", "uu"] {
        assert_eq!(status["components"][role]["pid"], partial["components"][role]["pid"]);
    }
    assert!(user.run(&["cloudflare", "logs"]).await.stdout.contains("ERR edge discovery: no such host\n"));
    user.stop().await;
}
