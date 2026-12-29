//! 控制台适配器经真实监管者和入口运行的行为。

mod support;

use serde_json::{Value, json};
use std::{fs, net::Ipv4Addr, os::unix::fs::PermissionsExt, path::Path, time::Duration};
use support::*;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use wataru_lab::{
    HOST,
    console::{Console, Scratch, merge},
    fixture, soon,
    target::Tcp,
};

fn failure(reply: &Value) -> (&str, Option<&str>) {
    assert_eq!(reply["outcome"], "failed", "{reply}");
    (reply["error"]["code"].as_str().unwrap(), reply["error"]["field"].as_str())
}

#[tokio::test]
async fn invalid_tls_names_fail_before_starting_a_worker() {
    let scratch = Scratch::new();
    let mut console = Console::open(CORE, &scratch.state());
    for name in ["localhost..", "127.1", "fe80::1%lo0"] {
        let identity = scratch.identity(&json!({"serverName": name}));
        let config = scratch.config(1, &json!({"endpoints": [identity]}));
        for (command, request) in
            [("identity", json!({"identity": identity})), ("preflight", json!({"config": config}))]
        {
            let reply = console.send(command, request).await;
            assert_eq!(failure(&reply), ("ERR_CONFIG", Some("serverName")));
        }
    }
    console.close().await;
}

#[tokio::test]
async fn policy_defaults_only_when_omitted() {
    let scratch = Scratch::new();
    let mut console = Console::open(CORE, &scratch.state());
    let mut config = scratch.config(1, &json!({}));
    config["configuration"].as_object_mut().unwrap().remove("policy");
    console.expect("policyPreview", json!({})).await;
    console.expect("preflight", json!({"config": config})).await;
    config["configuration"]["policy"] = Value::Null;
    for (command, request) in [("policyPreview", json!({"policy": null})), ("preflight", json!({"config": config}))] {
        assert_eq!(failure(&console.send(command, request).await).0, "ERR_POLICY");
    }
    console.close().await;
}

#[tokio::test]
async fn preflight_names_the_field_and_leaves_nothing_behind() {
    let scratch = Scratch::new();
    let mut console = Console::open(CORE, &scratch.state());
    let config = |changes: Value| scratch.config(1, &changes);
    assert_eq!(console.expect("runtime", json!({})).await, json!({"version": env!("CARGO_PKG_VERSION")}));
    let identity = |changes: Value| json!({"identity": scratch.identity(&changes)});
    assert_eq!(console.expect("identity", identity(json!({"caFile": ""}))).await, json!({}));
    // 控制台据此得知内核实际会用到哪些出口和线路。
    let plan = json!({
        "routeID": "tcp", "direct": false, "routes": ["tcp"], "endpoints": ["exit"], "needsRoutes": true,
        "fixedTarget": null,
    });
    assert_eq!(console.expect("preflight", json!({"config": config(json!({}))})).await, plan);

    let ca = fixture::path("tls-ca.pem");
    for (field, value) in [("serverName", "bad/name"), ("tokenFile", &ca), ("caFile", &scratch.token())] {
        let reply = console.send("identity", identity(json!({field: value}))).await;
        assert_eq!(failure(&reply), ("ERR_CONFIG", Some(field)));
        let broken = config(json!({"endpoints": [scratch.identity(&json!({field: value}))]}));
        let reply = console.send("preflight", json!({"config": broken})).await;
        assert_eq!((failure(&reply), &reply["error"]["routeID"]), (("ERR_CONFIG", Some(field)), &json!("tcp")));
    }
    let route = config(json!({}))["configuration"]["routes"][0].clone();
    let rule = |extra: Value| json!({"mode": "smart", "rules": [merge(json!({"id": "r", "type": "domain", "value": "a.test", "action": "proxy"}), &extra)]});
    let uu = |changes: Value| {
        let settings = json!({"deviceID": "device", "exitHost": HOST, "exitPort": 57723});
        let mut route = json!({"id": "tcp", "endpointID": "exit", "kind": "uu"});
        route["uu"] = merge(settings, &changes);
        json!({"routes": [route]})
    };
    for (changes, field) in [
        (json!({"inbound": {"listenPort": 1}}), "dialPort"),
        (json!({"selection": {}}), "selection"),
        (json!({"selection": {"routeID": "missing"}}), "selection"),
        (json!({"routes": [route, route]}), "routes"),
        (json!({"policy": rule(json!({"routeID": "missing"}))}), "policy"),
        (json!({"policy": rule(json!({"endpointID": "missing"}))}), "policy"),
        (json!({"dnsServers": ["dns.test"]}), "dnsServers"),
        (json!({"bypass": ["10.0.0.0/33"], "capture": {"mode": "tun", "mtu": 1400}}), "bypass"),
        (json!({"capture": {"mode": "tun", "mtu": 1279}}), "mtu"),
        (json!({"capture": {"mode": "transparent"}, "inbound": {"fixedTarget": "a.test:1"}}), "capture"),
        (uu(json!({"deviceID": " "})), "device"),
        (uu(json!({"exitPort": 0})), "exitHost"),
        (uu(json!({"exitHost": "a b"})), "exitHost"),
    ] {
        let reply = console.send("preflight", json!({"config": config(changes.clone())})).await;
        assert_eq!(failure(&reply), ("ERR_CONFIG", Some(field)), "{changes}");
        // 被控设备不一定是 Linux，出口也可能在它能访问的另一台机器上。
        if field == "exitHost" {
            let advice = "出口端点不正确，请填写被控设备可访问的隧道服务主机和端口。";
            assert_eq!(reply["error"]["message"], advice);
        }
    }
    // 没有安装组件时不能启动用到它的线路，闲置的线路不受影响。
    let reply = console.send("preflight", json!({"config": config(uu(json!({})))})).await;
    assert_eq!(failure(&reply), ("ERR_UU_HELPER", None));
    let mut idle = uu(json!({}))["routes"][0].clone();
    idle["id"] = "idle".into();
    console.expect("preflight", json!({"config": config(json!({"routes": [route, idle]}))})).await;
    assert_eq!(console.expect("snapshot", json!({})).await["state"], "absent");
    console.close().await;
    assert_eq!(fs::read_dir(scratch.state()).unwrap().count(), 0);
}

#[tokio::test]
async fn requests_that_make_no_sense_are_refused_without_ending_the_adapter() {
    let scratch = Scratch::new();
    let mut console = Console::open(CORE, &scratch.state());
    for (id, action) in [("a", "unknown"), ("b", "")] {
        console.write(id, action, &json!({})).await;
        assert_eq!(failure(&console.reply(id).await).0, "ERR_CONTROL");
    }
    // 没有标识的请求无法对应，仍要给出应答。
    console.write("", "snapshot", &json!({})).await;
    assert_eq!(failure(&console.reply("").await).0, "ERR_REQUEST");
    assert_eq!(console.expect("snapshot", json!({})).await["state"], "absent");
    console.close().await;
}

#[tokio::test]
async fn damaged_rules_are_reported_before_anything_starts() {
    let scratch = Scratch::new();
    fs::write(scratch.state().join("rules.json"), "{}").unwrap();
    let mut console = Console::open(CORE, &scratch.state());
    let reply = console.send("preflight", json!({"config": scratch.config(1, &json!({}))})).await;
    assert_eq!(failure(&reply).0, "ERR_POLICY_DATABASE");
    assert_eq!(console.expect("snapshot", json!({})).await["state"], "absent");
    console.close().await;
}

#[tokio::test]
async fn the_whole_trust_file_is_checked() {
    let scratch = Scratch::new();
    let pem = fs::read_to_string(fixture::path("tls-ca.pem")).unwrap().trim().to_owned();
    let other = fs::read_to_string(fixture::path("tls-wrong-ca.pem")).unwrap().trim().to_owned() + "\n";
    let bundle = scratch.path().join("bundle.pem");
    let mut console = Console::open(CORE, &scratch.state());
    let identity = scratch.identity(&json!({"caFile": bundle}));
    let config = scratch.config(1, &json!({"endpoints": [identity]}));
    for (name, text, valid) in [
        ("首行 BOM、CRLF、末行无换行", format!("\u{feff}{}", pem.replace('\n', "\r\n")), true),
        ("独立注释行和证书束", format!("{other}# 信任证书\n{pem}"), true),
        ("BEGIN 前有缩进", format!(" {pem}"), false),
        ("证书束中途停止解析", format!("{other}-----BEGIN OTHER-----\n!!!!\n-----END OTHER-----\n{pem}"), false),
        ("尾证书结束行截断", format!("{other}{}", &pem[..pem.len() - 1]), false),
    ] {
        fs::write(&bundle, text).unwrap();
        for (action, extra) in [("identity", json!({"identity": identity})), ("preflight", json!({"config": config}))] {
            let reply = console.send(action, extra).await;
            if valid {
                assert_eq!(reply["outcome"], "succeeded", "{name}: {reply}");
            } else {
                assert_eq!(failure(&reply), ("ERR_CONFIG", Some("caFile")), "{name}");
            }
        }
    }
    // 前一张证书足以建立连接，也不能掩盖后续证书损坏。
    fs::write(&bundle, format!("{pem}\n{}", &other[..200])).unwrap();
    let start = json!({"config": config, "routeID": "tcp", "configRevision": "v1"});
    assert_eq!(failure(&console.send("start", start).await), ("ERR_CONFIG", Some("caFile")));
    assert_eq!(console.expect("snapshot", json!({})).await["state"], "absent");
    console.close().await;
}

/// 替换应用包之后，已运行的适配器仍能管理原实例，但不能再启动与自己不配套的内核。
#[tokio::test]
async fn a_replaced_kernel_is_refused_while_the_old_instance_stays_manageable() {
    let scratch = Scratch::new();
    let program = scratch.path().join("wataru-core");
    // 由子进程复制：并行的用例正在创建进程时，本进程持有的可写描述符会让紧接着的执行报 `ETXTBSY`。
    assert!(std::process::Command::new("/bin/cp").arg(CORE).arg(&program).status().unwrap().success());
    let mut console = Console::open(&program, &scratch.state());
    let config = scratch.config(1, &json!({}));
    let live = console.start(&config).await;
    let request = json!({"config": config, "routeID": "tcp", "configRevision": "v2"});

    let replace = |content: Option<&str>| {
        fs::remove_file(&program).unwrap();
        if let Some(content) = content {
            fs::write(&program, content).unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        }
    };
    for content in [Some("#!/bin/sh\necho 0.0.1\n"), Some("#!/bin/sh\nexit 1\n"), Some("not a program"), None] {
        replace(content);
        for action in ["runtime", "preflight", "start"] {
            let reply = console.send(action, request.clone()).await;
            assert_eq!(failure(&reply), ("ERR_CORE", Some("corePath")), "{content:?} {action}");
        }
        if content.is_none() {
            fs::write(&program, "").unwrap();
        }
    }
    let current = console.expect("snapshot", json!({})).await;
    assert_eq!((&current["state"], &current["runID"]), (&json!("listening"), &live["runID"]));
    console.stop().await;
    console.close().await;
}

#[tokio::test]
async fn a_listener_that_cannot_open_points_at_its_setting() {
    let scratch = Scratch::new();
    let mut console = Console::open(CORE, &scratch.state());
    let busy = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = busy.local_addr().unwrap().port();
    for (changes, codes, field) in [
        (json!({"listenHost": "192.0.2.1"}), &["EADDRNOTAVAIL"][..], "listenHost"),
        (json!({"listenHost": "tunnel-unassigned.invalid"}), &["ENOTFOUND", "EAI_AGAIN", "EAI_FAIL"], "listenHost"),
        (json!({"listenPort": port}), &["EADDRINUSE"], "listenPort"),
    ] {
        let config = scratch.config(1, &json!({"inbound": changes}));
        let reply = console.send("start", json!({"config": config, "routeID": "tcp", "configRevision": "v1"})).await;
        let (code, at) = failure(&reply);
        assert!(codes.contains(&code), "{changes}: {code}");
        assert_eq!(at, Some(field));
        assert_eq!(console.expect("snapshot", json!({})).await["state"], "absent", "第一轮失败不得进入退避");
    }
    console.close().await;
}

#[tokio::test]
async fn an_instance_outlives_the_console_and_is_found_again() {
    let scratch = Scratch::new();
    let exit = core().exit(HOST, 0, &[]).await;
    let target = Tcp::echo().await;
    let mut first = Console::open(CORE, &scratch.state());
    // 固定目标不受分流规则影响，回环地址也交给出口。
    let fixed = json!({"inbound": {"fixedTarget": format!("{HOST}:{}", target.port)}});
    let live = first.start(&scratch.config(exit.port, &fixed)).await;
    assert_eq!(live["outside"], json!([HOST]), "控制台据此让本地 TUN 避开线路自己的拨号");
    let entry = u16::try_from(live["boundPort"].as_u64().unwrap()).unwrap();
    round_trip(entry, b"before").await;
    first.close().await;
    round_trip(entry, b"while the console is away").await;

    let mut second = Console::open(CORE, &scratch.state());
    let current = second.expect("snapshot", json!({})).await;
    for key in ["runID", "supervisorID", "childPID", "boundPort", "outside"] {
        assert_eq!(current[key], live[key], "{key}");
    }
    assert_eq!(current["metrics"]["proxyUpBytes"], 31);
    // 标准输入在交接之后仍然有效。空出来的描述符会被之后的管道占用，辅助组件因此可能没有标准输入。
    #[cfg(target_os = "linux")]
    for pid in [fs::read_to_string(scratch.state().join("client.pid")).unwrap(), current["childPID"].to_string()] {
        let input = fs::read_link(format!("/proc/{}/fd/0", pid.trim())).unwrap();
        assert_eq!(input, Path::new("/dev/null"), "{pid}");
    }
    let stale = merge(current.clone(), &json!({"runID": "stale"}));
    assert_eq!(failure(&second.send("stop", json!({"expected": stale})).await).0, "ERR_CONFLICT");
    round_trip(entry, b"still running").await;
    second.stop().await;
    assert!(TcpStream::connect((HOST, entry)).await.is_err());
    second.close().await;
}

#[tokio::test]
async fn a_fixed_target_is_confirmed_and_refuses_proxy_checks() {
    let scratch = Scratch::new();
    let mut console = Console::open(CORE, &scratch.state());
    for target in ["", "bad", "localhost:0", "1:2:3", "[::1]:65536"] {
        let config = scratch.config(1, &json!({"inbound": {"fixedTarget": target}}));
        assert_eq!(
            failure(&console.send("preflight", json!({"config": config})).await).1,
            Some("fixedTarget"),
            "{target}"
        );
    }
    let exit = core().exit(HOST, 0, &[]).await;
    let target = Tcp::echo().await;
    let destination = format!("{HOST}:{}", target.port);
    let config = scratch.config(exit.port, &json!({"inbound": {"fixedTarget": destination}}));
    let confirmed = console.expect("preflight", json!({"config": config})).await;
    assert_eq!(confirmed["fixedTarget"], destination);
    let live = console.start(&config).await;
    let probe =
        |mode: &str, case: Value| json!({"expected": live, "probe": {"mode": mode, "probeID": "p", "cases": [case]}});
    let proxied = json!({"caseID": "c", "protocol": "CONNECT", "url": "https://example.test/"});
    assert_eq!(failure(&console.send("probe", probe("quick", proxied)).await).0, "ERR_PROBE_CONFIG");
    let checked = console.expect("probe", probe("fixed", json!({"caseID": "fixed", "protocol": "TCP"}))).await;
    assert_eq!(checked["results"][0]["outcome"], "succeeded");
    console.stop().await;
    console.close().await;
}

/// 通配监听要改连同族回环，并按四元组认出检查。认错就会把检查当成业务去拨号和计量。
#[tokio::test]
async fn a_wildcard_listener_is_checked_through_its_own_loopback() {
    let exit = core().exit(HOST, 0, &[]).await;
    let target = Tcp::echo().await;
    for host in ["0.0.0.0", "::", "::ffff:0.0.0.0"] {
        let scratch = Scratch::new();
        let mut console = Console::open(CORE, &scratch.state());
        let changes = json!({"inbound": {"listenHost": host, "fixedTarget": format!("{HOST}:{}", target.port)}});
        let live = console.start(&scratch.config(exit.port, &changes)).await;
        let probe = json!({"mode": "fixed", "probeID": "p", "cases": [{"caseID": "c", "protocol": "TCP"}]});
        let checked = console.expect("probe", json!({"expected": live, "probe": probe})).await;
        assert_eq!(checked["results"][0]["outcome"], "succeeded", "{host}: {checked}");
        let current = console.expect("snapshot", json!({})).await;
        assert_eq!((&current["metrics"]["activeCount"], &current["metrics"]["downBytes"]), (&json!(0), &json!(0)));
        let events = current["events"].as_array().unwrap();
        assert!(events.iter().all(|event| !event["kind"].as_str().unwrap().starts_with("tunnel.")), "{events:?}");
        console.stop().await;
        console.close().await;
    }
}

/// 名额已满时检查立即在本机失败，不能挂到整项期限，也不影响正在进行的业务。
#[tokio::test]
async fn a_full_entry_fails_checks_at_once_and_keeps_its_business() {
    let scratch = Scratch::new();
    let (exit, target) = (core().exit(HOST, 0, &[]).await, Tcp::echo().await);
    let mut console = Console::open(CORE, &scratch.state());
    let changes = json!({"inbound": {"maxConnections": 1, "fixedTarget": format!("{HOST}:{}", target.port)}});
    let live = console.start(&scratch.config(exit.port, &changes)).await;
    let mut business = TcpStream::connect((HOST, live["boundPort"].as_u64().unwrap() as u16)).await.unwrap();
    let mut echoed = [0; 6];
    business.write_all(b"before").await.unwrap();
    soon(business.read_exact(&mut echoed)).await.unwrap();
    let probe = json!({"mode": "fixed", "probeID": "p", "cases": [{"caseID": "c", "protocol": "TCP"}]});
    let checked = console.expect("probe", json!({"expected": live, "probe": probe})).await;
    let result = &checked["results"][0];
    assert_eq!(
        (&result["outcome"], &result["stage"], &result["code"]),
        (&json!("failed"), &json!("LOCAL"), &json!("ECONNRESET"))
    );
    business.write_all(b"after.").await.unwrap();
    soon(business.read_exact(&mut echoed)).await.unwrap();
    assert_eq!(&echoed, b"after.");
    let current = console.expect("snapshot", json!({})).await;
    let (metrics, own) = (&current["metrics"], business.local_addr().unwrap().port());
    let mut row = metrics["tunnels"][0].clone();
    assert_eq!((&row["peerPort"], &row["localPort"]), (&json!(own), &live["boundPort"]));
    assert_eq!([&metrics["activeCount"], &metrics["upBytes"], &metrics["downBytes"]], [1, 12, 12]);
    assert_eq!(metrics["recentClosed"], json!([]), "检查不留回执");
    // 业务在两次采样之间结束，仍能得知它的最终结果。
    drop(business);
    let mut metrics = soon(async {
        loop {
            let metrics = console.expect("snapshot", json!({})).await["metrics"].take();
            if metrics["activeCount"] == 0 {
                return metrics;
            }
        }
    })
    .await;
    let receipts = metrics["recentClosed"].take();
    (row["phase"], row["elapsedMs"]) = (json!("closed"), receipts[0]["elapsedMs"].clone());
    assert_eq!(receipts, json!([row]));
    console.stop().await;
    console.close().await;
}

/// 入口和出口都只有一个名额时，完整检查的各项仍能依次进行，不会被前一项占住。
#[tokio::test]
async fn full_checks_run_one_after_another_through_a_single_slot() {
    let scratch = Scratch::new();
    let exit = core().exit(HOST, 0, &["--max-connections=1".to_owned()]).await;
    let site = Tcp::start(|mut stream| async move {
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let Ok(byte) = stream.read_u8().await else { return };
            request.push(byte);
        }
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").await;
    })
    .await;
    // 第三项的目标不说 TLS，在已经建立的隧道内失败，同样要释放名额。
    let plain = Tcp::start(|mut stream| async move { drop(stream.write_all(b"not tls").await) }).await;
    let mut console = Console::open(CORE, &scratch.state());
    let live = console.start(&scratch.config(exit.port, &json!({"inbound": {"maxConnections": 1}}))).await;
    for round in 0..8 {
        let case = |id: &str, protocol: &str, url: String| json!({"caseID": id, "protocol": protocol, "url": url});
        let cases = [
            case("connect", "CONNECT", format!("https://{HOST}:{}/", plain.port)),
            case("socks", "SOCKS5", format!("http://{HOST}:{}/", site.port)),
            case("http", "HTTP", format!("http://{HOST}:{}/", site.port)),
        ];
        let probe = json!({"mode": "full", "probeID": format!("p{round}"), "cases": cases});
        let checked = console.expect("probe", json!({"expected": live, "probe": probe})).await;
        let results = checked["results"].as_array().unwrap();
        let outcomes: Vec<_> = results.iter().map(|result| (&result["stage"], &result["outcome"])).collect();
        let (stage, failed, succeeded) = (json!("RESPONSE"), json!("failed"), json!("succeeded"));
        assert_eq!(outcomes, [(&stage, &failed), (&stage, &succeeded), (&stage, &succeeded)], "{round}: {checked}");
    }
    let events = console.expect("snapshot", json!({})).await["events"].take();
    let summary = events.as_array().unwrap().iter().rfind(|event| event["kind"] == "probe.summary").unwrap().clone();
    assert_eq!(
        (&summary["passedCount"], &summary["totalCount"], &summary["outcome"]),
        (&json!(2), &json!(3), &json!("failed"))
    );
    console.stop().await;
    console.close().await;
}

/// 控制台停止读取时，大应答会积压。取消、停止和离开都不能等到排空。
#[tokio::test]
async fn a_console_that_stops_reading_can_still_cancel_and_stop() {
    let scratch = Scratch::new();
    fill_journal(&scratch.state());
    let silent = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let mut owner = Console::open(CORE, &scratch.state());
    // 建链期限远长于下面的等待，连接断开只能是因为取消。
    let port = silent.local_addr().unwrap().port();
    let config = scratch.config(port, &json!({"inbound": {"connectTimeoutMs": 60_000}}));
    let live = owner.start(&config).await;
    // 入口就绪后先探测一次线路。让它立即失败，之后的连接才来自检查。
    drop(soon(silent.accept()).await.unwrap());

    let mut console = Console::open(CORE, &scratch.state());
    let cases = [("s", "SOCKS5", "https"), ("h", "HTTP", "http"), ("c", "CONNECT", "https")]
        .map(|(id, protocol, scheme)| json!({"caseID": id, "protocol": protocol, "url": format!("{scheme}://example.test/")}));
    let probe = |id: &str| json!({"expected": live, "probe": {"probeID": id, "mode": "full", "cases": cases}});
    console.write("probe", "probe", &probe("checking")).await;
    let (stream, _) = soon(silent.accept()).await.unwrap();
    // 静默连接的进度到此为止。下一条只能是远大于管道容量的快照。
    console.probe_stage("probe", "TCP/TLS").await;
    console.write("large", "snapshot", &json!({})).await;
    console.wait_for_output().await;
    console.write("later", "probe", &probe("deferred")).await;
    console.write("probe", "cancel", &json!({})).await;
    soon(async {
        let mut byte = [0; 4096];
        while stream.readable().await.is_ok() && !matches!(stream.try_read(&mut byte), Ok(0)) {}
    })
    .await;
    // 中途取消的检查仍按计划的项数汇总。
    soon(async {
        loop {
            let events = owner.expect("snapshot", json!({})).await["events"].take();
            let summary = events.as_array().unwrap().iter().rfind(|event| event["kind"] == "probe.summary").cloned();
            if let Some(summary) = summary {
                assert_eq!((&summary["outcome"], &summary["totalCount"]), (&json!("cancelled"), &json!(3)));
                return;
            }
        }
    })
    .await;
    assert!(tokio::time::timeout(Duration::from_millis(50), silent.accept()).await.is_err(), "积压时不发起下一次检查");
    assert_eq!(console.reply("large").await["data"]["state"], "listening");
    // 排空后恢复的检查还在等 TLS，不能挡住进度或接下来的快照。
    let (_pending, _) = soon(silent.accept()).await.unwrap();
    console.probe_stage("later", "TCP/TLS").await;
    assert_eq!(console.reply("probe").await["outcome"], "cancelled");
    let current = console.expect("snapshot", json!({"cursor": live["cursor"]})).await;
    assert_eq!(current["runID"], live["runID"]);
    console.write("later", "cancel", &json!({})).await;
    assert_eq!(console.reply("later").await["outcome"], "cancelled");

    console.write("blocked", "snapshot", &json!({})).await;
    console.wait_for_output().await;
    console.write("deferred", "snapshot", &json!({})).await;
    console.write("discarded", "snapshot", &json!({})).await;
    console.write("discarded", "cancel", &json!({})).await;
    console.write("stop", "stop", &json!({"expected": live})).await;
    // 还没读完大应答，停止已经生效。
    soon(async {
        while owner.expect("snapshot", json!({})).await["state"] != "absent" {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;

    assert_eq!(console.reply("blocked").await["data"]["state"], "listening");
    assert_eq!(console.reply("stop").await["data"]["state"], "absent");
    let discarded = console.reply("discarded").await;
    assert_eq!((&discarded["outcome"], &discarded["error"]["code"]), (&json!("cancelled"), &json!("ABORT_ERR")));
    assert_eq!(console.reply("deferred").await["data"]["state"], "absent");
    console.close().await;
    owner.close().await;
}

/// 控制台在启动得到确认之前离开，不得留下无人认领的监听。
#[tokio::test]
async fn leaving_during_a_start_undoes_it() {
    for delay in [0, 20, 80] {
        let scratch = Scratch::new();
        fill_journal(&scratch.state());
        let mut console = Console::open(CORE, &scratch.state());
        let config = scratch.config(1, &json!({}));
        console.write("start", "start", &json!({"config": config, "routeID": "tcp", "configRevision": "v1"})).await;
        console.write("large", "snapshot", &json!({})).await;
        tokio::time::sleep(Duration::from_millis(delay)).await;
        console.leave();
        let started = console.reply("start").await;
        console.close().await;
        let mut later = Console::open(CORE, &scratch.state());
        let left = later.expect("snapshot", json!({})).await;
        // 确认已经送达时控制台知道它在运行，此外一律撤销。
        if started["outcome"] == "succeeded" {
            assert_eq!(left["runID"], started["data"]["runID"]);
            later.stop().await;
        } else {
            assert_eq!(started["outcome"], "cancelled");
            assert_eq!(left["state"], "absent");
            assert!(!scratch.state().join("client.pid").exists());
        }
        later.close().await;
    }
}

/// 写满保留窗口的历史事件，使一份快照超过管道容量。
fn fill_journal(state: &Path) {
    let target = format!("{}test:8080", "test.".repeat(48));
    let lines: String = (1..=1024)
        .map(|seq| {
            let event = json!({
                "supervisorID": "previous", "seq": seq, "at": "2026-01-01T00:00:00.000Z", "level": "INFO",
                "source": "client", "kind": "tunnel.opened", "message": "隧道已建立", "protocol": "TCP", "target": target,
            });
            format!("{event}\n")
        })
        .collect();
    fs::write(state.join("client.events.ndjson"), lines).unwrap();
}
