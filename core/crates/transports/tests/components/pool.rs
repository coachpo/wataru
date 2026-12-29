//! 线路池：状态、退避、停止和归因。守卫是产品的守卫，组件由木偶扮演。

use crate::stage::{
    Fake, Frozen, Run, Stage, cloudflare_route, exchange, freeze, guard, is_alive, kill, own, route, settle, signal,
    soon, state, uu_route,
};
use rustix::{
    io::Errno,
    process::{Pid, Signal, getsid, test_kill_process_group},
};
use serde_json::{Value, json};
use std::time::{Duration, SystemTime};
use wataru_base::{
    clock::iso,
    profile::{Route, RouteKind, RouteState, RouteStatus},
};
use wataru_transports::{Pool, Report};

fn report(value: Value) -> Report {
    serde_json::from_value(value).unwrap()
}

/// 有改动的字段写在 `changes`，其余与 `base` 相同。
fn changed(base: &Report, changes: Value) -> Report {
    let mut report = base.clone();
    report.extend(changes.as_object().unwrap().clone());
    report
}

fn tcp_route(id: &str, port: u16) -> Route {
    Route { dial_host: Some("127.0.0.1".to_owned()), dial_port: Some(port), ..route(id, RouteKind::Tcp) }
}

fn is_ready(status: &RouteStatus) -> bool {
    status.state == RouteState::Ready
}

fn code_is(status: &RouteStatus, code: &str) -> bool {
    status.code.as_deref() == Some(code)
}

#[tokio::test]
async fn components_forward_independently_and_a_new_session_keeps_the_process() {
    let stage = Stage::new();
    let (cloudflared, uu) = (stage.cloudflared("cloudflared", ""), stage.fake("uu-client", ""));
    let (access, account) = (stage.path("Cloudflare Access"), stage.path("UU"));
    // 用户自己维护的转发，不归线路池管理。
    let external = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = external.local_addr().unwrap().port();
    let aliased = format!("{account}/../UU/");
    let mut run = Run::new(
        vec![
            cloudflare_route("cf", &cloudflared.path, &access),
            uu_route("u1", &uu.path, &account),
            tcp_route("tcp", port),
            uu_route("u2", &uu.path, &aliased),
        ],
        guard(),
    );
    let mut tunnel = cloudflared.started().await;
    let mut client = uu.started().await;
    assert_eq!(tunnel.args(), ["access", "tcp", "--hostname", "cf.example.test", "--url", "127.0.0.1:0"]);
    let env = [("HOME", access.as_str()), ("LANG", "en_US.UTF-8"), ("PATH", "/usr/bin:/bin")];
    assert!(tunnel.env().iter().map(|(name, value)| (name.as_str(), value.as_str())).eq(env));
    let device = ["--device", "device-private-id", "--target", "127.0.0.1:57723", "--avoid-port", "57724"];
    assert_eq!(client.args(), [&["--json", "--state-dir", &account, "run"], &device[..]].concat());

    let forward = tunnel.listen().await;
    let endpoint = client.listen().await;
    client.print(state(endpoint, 0, json!({}))).await;
    let states = run.until(|states| is_ready(&states[0]) && is_ready(&states[1])).await;
    let [cloud, live, direct, duplicate] = &states[..] else { panic!() };
    let generations = states.iter().map(|status| status.component_generation);
    assert!(generations.eq([1, 1, 1, 0]));
    let endpoints = [cloud, live, direct].map(|status| (status.dial_host.as_deref().unwrap(), status.dial_port));
    assert_eq!(endpoints, [forward, endpoint, port].map(|port| ("127.0.0.1", Some(port))));
    assert_eq!(cloud.access.as_deref(), Some("unknown"));
    assert_eq!((live.path.as_deref(), &live.code), (Some("p2p"), &None));
    assert_eq!(duplicate.state, RouteState::Failed);
    assert!(code_is(duplicate, "ERR_UU_ALREADY_RUNNING"));
    // 组件给出地址之前，只排除已知的外层主机；设备侧的目标不是本地外层地址。
    let outside = run.pool.refresh_outside();
    let (outside, ()) = tokio::join!(outside, async {
        assert_eq!(client.heard().await.as_deref(), Some(""));
        client.print(state(endpoint, 1, json!({}))).await;
    });
    let outside: Vec<_> = outside.into_iter().map(|status| status.outside).collect();
    assert_eq!(outside, [vec!["cf.example.test"], vec![], vec!["127.0.0.1"], vec![]]);
    assert_eq!(tunnel.connections().await, 0, "确认端口和采样都不能主动连接，否则会触发 Access 登录");
    run.pool.start();
    for status in [cloud, live] {
        assert_eq!(exchange(status, &status.id).await.unwrap(), status.id);
    }

    let lost = json!({"session": "reconnecting", "route": "unknown", "error": {"code": "session_lost", "message": ""}});
    client.print(state(endpoint, 1, lost)).await;
    let states = run.until(|states| code_is(&states[1], "ERR_UU_SESSION_LOST")).await;
    assert_eq!((states[1].state, &states[1].path), (RouteState::Ready, &None));
    assert_eq!(exchange(cloud, "unaffected").await.unwrap(), "unaffected");
    client.print(state(endpoint, 1, json!({"generation": 2, "route": "relay"}))).await;
    let states = run.until(|states| states[1].path.as_deref() == Some("relay")).await;
    assert_eq!(states[1].uu.as_ref().unwrap().generation, 2);
    assert_eq!((states[1].component_generation, states[1].dial_port), (1, Some(endpoint)));
    assert_eq!(exchange(&states[1], "reconnected").await.unwrap(), "reconnected");

    let processes = [tunnel.pid(), tunnel.parent(), client.pid()];
    run.pool.stop().await.unwrap();
    assert!(run.pool.snapshot().iter().all(|status| status.state == RouteState::Stopped && status.outside.is_empty()));
    assert!(!processes.into_iter().any(is_alive));
    assert!(cloudflared.is_idle() && uu.is_idle(), "会话更换、重复启动和停止都不能再启动组件");
    let exposed = serde_json::to_string(&run.history()).unwrap();
    for private in ["secret-path", "device-private-id", "Cloudflare Access", "/UU"] {
        assert!(!exposed.contains(private), "{private}");
    }
    std::net::TcpStream::connect(("127.0.0.1", port)).expect("停止不影响用户自己的转发");
}

#[tokio::test]
async fn the_status_of_a_session_reaches_the_snapshot() {
    let stage = Stage::new();
    let uu = stage.fake("uu-client", "");
    let mut run = Run::new(vec![uu_route("uu", &uu.path, &stage.path("UU"))], guard());
    let mut client = uu.started().await;
    let changes = json!({
        "listen": "[::1]:4000", "session": "reconnecting", "identity": "expired", "generation": 3,
        "device_online": null, "error": {"code": "login_required", "message": ""}, "retry_at": 1_000,
        "streams": {"active": 1, "connecting": 2, "draining": 3, "credited": 9}, "outside": ["192.0.2.1", "192.0.2.1"],
    });
    client.print(state(1, 0, changes)).await;
    let states = run.until(|states| is_ready(&states[0])).await;
    let expected = json!([{
        "id": "uu", "endpointID": "exit", "kind": "uu", "componentGeneration": 1, "state": "ready",
        "dialHost": "::1", "dialPort": 4000, "code": "ERR_UU_LOGIN_EXPIRED", "retryAt": "1970-01-01T00:00:01.000Z",
        "session": "reconnecting", "identity": "expired", "generation": 3, "route": "p2p",
        "problem": "ERR_UU_LOGIN_EXPIRED", "connections": 6, "version": "test", "outside": ["192.0.2.1"],
    }]);
    assert_eq!(serde_json::to_value(states).unwrap(), expected);
    run.pool.stop().await.unwrap();
}

/// 诊断只转交认识的分类、标志和计数，其余内容不能随控制快照流出。没有报告的一项没有证据，不能当作零。
#[tokio::test]
async fn session_diagnostics_keep_only_what_is_known() {
    let stage = Stage::new();
    let uu = stage.fake("uu-client", "");
    let mut run = Run::new(vec![uu_route("uu", &uu.path, &stage.path("UU")), tcp_route("tcp", 9)], guard());
    assert_eq!(run.pool.session("uu"), None);
    let mut client = uu.started().await;
    let private = "synthetic-private-field";
    let streams = |extra: Value| {
        let mut streams = report(json!({"active": 2, "connecting": 1, "draining": 0, "extra": private}));
        streams.extend(report(extra));
        streams
    };
    let failed = streams(json!({"mapping": {"last_target_failure": "ack_timeout"}}));
    // 当前活动数取自流的计数，但只随映射诊断一起给出。
    let counted = json!({"active": 2});
    let huge = 1_u64 << 53;
    for (generation, (changes, expected, problem)) in (1..).zip([
        // 还没有发出过映射请求，只有流的计数。
        (json!({}), json!({"targetState": "accepted"}), None),
        (
            json!({
                "target_state": "timeout",
                "channels": {
                    "stage": "opening_channels", "control_ack": true, "file_ack": false, "control_received": true,
                    "tool_status": false, "syn_written": 2, "ack_received": 1, "ignored": 0, "invalid": 4.0,
                    "last_ack_keys": [private],
                },
                "streams": streams(json!({
                    "opened": 5, "failed": 6, "bytes_sent": huge - 1, "bytes_received": 8,
                    "mapping": {
                        "syn_queued": 11, "ack_matched": 12, "ack_rejected": 13, "remote_timeouts": 14,
                        "ack_unmatched": 15, "malformed": 16, "waiting_timeouts": 17, "ack_timeouts": 18,
                        "cancelled": 19, "first_failure": "malformed", "last_failure": "local_busy",
                        "last_target_failure": "remote_timeout", "key": private,
                    },
                })),
            }),
            json!({
                "targetState": "timeout", "targetFailure": "remote_timeout",
                "channels": {
                    "stage": "opening_channels", "controlAck": true, "fileAck": false, "controlReceived": true,
                    "toolStatus": false, "synWritten": 2, "ackReceived": 1, "ignored": 0, "invalid": 4,
                },
                "mapping": {
                    "synQueued": 11, "ackMatched": 12, "ackRejected": 13, "remoteTimeouts": 14, "ackUnmatched": 15,
                    "malformed": 16, "waitingTimeouts": 17, "ackTimeouts": 18, "cancelled": 19,
                    "firstFailure": "malformed", "lastFailure": "local_busy", "active": 2, "opened": 5, "failed": 6,
                    "bytesSent": huge - 1, "bytesReceived": 8,
                },
            }),
            Some("ERR_UU_TARGET_TIMEOUT"),
        ),
        // 认不出的内容逐项省略，不影响其他各项。
        (
            json!({
                "target_state": "refused",
                "channels": {
                    "stage": private, "control_ack": private, "file_ack": 1, "control_received": null,
                    "syn_written": -1, "ack_received": 1.5, "ignored": huge, "invalid": "3", "tool_status": true,
                },
                "streams": streams(json!({
                    "active": 0.5, "opened": true, "failed": null, "bytes_sent": [], "bytes_received": {},
                    "mapping": {
                        "syn_queued": "1", "first_failure": private, "last_failure": 7, "last_target_failure": private,
                        "cancelled": 0,
                    },
                })),
            }),
            json!({"targetState": "refused", "channels": {"toolStatus": true}, "mapping": {"cancelled": 0}}),
            Some("ERR_UU_TARGET_REFUSED"),
        ),
        (
            json!({"channels": private, "streams": streams(json!({"mapping": private}))}),
            json!({"targetState": "accepted"}),
            None,
        ),
        (
            json!({"target_state": "busy", "channels": {}, "streams": failed}),
            json!({"targetState": "busy", "targetFailure": "ack_timeout", "channels": {}, "mapping": counted}),
            Some("ERR_UU_TARGET_BUSY"),
        ),
        // 新的请求已经成功或还没有结果，累计的失败不能用来解释它。
        (
            json!({"target_state": "accepted", "streams": failed}),
            json!({"targetState": "accepted", "mapping": counted}),
            None,
        ),
        (
            json!({"target_state": "unknown", "streams": failed}),
            json!({"targetState": "unknown", "mapping": counted}),
            None,
        ),
        // 会话已经中断，目标的结论随之作废。
        (
            json!({"session": "reconnecting", "target_state": "timeout", "streams": failed, "channels": {"stage": "ice"}}),
            json!({"channels": {"stage": "ice"}, "mapping": counted}),
            Some("ERR_UU_CONNECTING"),
        ),
        // 组件升级后可能出现新的结论，仍要让人看出目标没有接通。
        (json!({"target_state": private, "streams": failed}), json!({"mapping": counted}), Some("ERR_UU_TARGET_FAILED")),
        (json!({"target_state": "failed"}), json!({"targetState": "failed"}), Some("ERR_UU_TARGET_FAILED")),
    ]) {
        let mut changes = report(changes);
        changes.insert("generation".into(), generation.into());
        client.print(state(4000, 0, changes.into())).await;
        run.until(|states| states[0].uu.as_ref().is_some_and(|uu| uu.generation == generation)).await;
        let session = run.pool.session("uu").unwrap();
        let shown = |names: &[&str]| -> Report {
            names.iter().filter_map(|name| Some(((*name).to_owned(), session.get(*name)?.clone()))).collect()
        };
        assert_eq!(Value::Object(shown(&["targetState", "targetFailure", "channels", "mapping"])), expected);
        assert_eq!(session.get("problem").and_then(Value::as_str), problem, "{expected}");
        assert_eq!((&session["id"], session.get("outside")), (&json!("uu"), None));
        assert!(!json!([session, run.history()]).to_string().contains(private), "{expected}");
    }
    assert_eq!(run.pool.session("tcp"), None);
    run.pool.stop().await.unwrap();
    assert_eq!(run.pool.session("uu"), None);
}

#[tokio::test]
async fn failures_of_the_uu_session_are_explained_and_others_are_kept() {
    let stage = Stage::new();
    // 木偶不理会标准输入关闭，时钟又不走动，最后的停止只能靠 SIGTERM 完成。
    let _clock = Frozen::new();
    let uu = stage.fake("uu-client", "");
    let mut run = Run::new(vec![uu_route("uu", &uu.path, &stage.path("UU")), tcp_route("tcp", 9)], guard());
    let mut client = uu.started().await;
    let reset = report(json!({"stage": "TCP/TLS", "code": "ECONNRESET", "retryable": false, "routeID": "uu"}));
    let waiting = report(json!({"stage": "TCP/TLS", "caseID": "http"}));
    // 组件还没有给出状态，正在等待的就是它。
    assert_eq!(run.pool.explain(Some("uu"), waiting.clone()).await, changed(&waiting, json!({"stage": "UU"})));

    for (changes, code, retryable) in [
        (json!({"session": "connecting", "route": "unknown"}), "ERR_UU_CONNECTING", true),
        (json!({"session": "reconnecting", "error": {"code": "device_offline"}}), "ERR_UU_DEVICE_OFFLINE", true),
        (
            json!({"session": "waiting_login", "identity": "expired", "error": {"code": "login_required"}}),
            "ERR_UU_LOGIN_EXPIRED",
            false,
        ),
        (json!({"session": "waiting_login", "error": {"code": "device_missing"}}), "ERR_UU_DEVICE_MISSING", false),
        (json!({"target_state": "refused"}), "ERR_UU_TARGET_REFUSED", true),
    ] {
        client.print(state(4000, 0, changes)).await;
        run.until(|states| code_is(&states[0], code)).await;
        let explained = changed(&reset, json!({"stage": "UU", "code": code, "retryable": retryable}));
        for failure in ["ECONNRESET", "ECONNREFUSED", "EPIPE", "ETIMEDOUT", "ERR_TUNNEL_CLOSED"] {
            let report = changed(&reset, json!({"code": failure}));
            assert_eq!(run.pool.explain(Some("uu"), report).await, explained);
        }
        assert_eq!(run.pool.explain(Some("uu"), waiting.clone()).await, changed(&waiting, json!({"stage": "UU"})));
        // 没有重试结论的报告不添加这一项。目标状态只能解释尚未建立的内层连接。
        let cut = report(json!({"stage": "RESPONSE", "code": "ERR_INCOMPLETE_RESPONSE", "httpStatus": 200}));
        let explained = if code.starts_with("ERR_UU_TARGET_") {
            cut.clone()
        } else {
            changed(&cut, json!({"stage": "UU", "code": code}))
        };
        assert_eq!(run.pool.explain(Some("uu"), cut).await, explained);

        for other in [
            changed(&reset, json!({"action": "direct"})),
            changed(&reset, json!({"stage": "LOCAL"})),
            changed(&reset, json!({"routeID": "tcp"})),
            changed(&reset, json!({"componentGeneration": 0})),
            changed(&reset, json!({"code": "ERR_TLS_CERT_ALTNAME_INVALID"})),
            changed(&reset, json!({"stage": "AUTH", "code": "ERR_TUNNEL_AUTH"})),
            changed(&reset, json!({"stage": "OPEN/RESULT", "code": "ERR_TARGET", "resultByte": 5})),
            changed(&reset, json!({"stage": "RESPONSE", "code": "ERR_HTTP_STATUS", "httpStatus": 500})),
            report(json!({"stage": "TCP/TLS", "outcome": "succeeded"})),
        ] {
            assert_eq!(run.pool.explain(Some("uu"), other.clone()).await, other);
        }
        for (route, other) in [(Some("tcp"), changed(&reset, json!({"routeID": "tcp"}))), (None, reset.clone())] {
            assert_eq!(run.pool.explain(route, other.clone()).await, other);
        }
    }
    run.pool.stop().await.unwrap();
    assert_eq!(run.pool.explain(Some("uu"), reset.clone()).await, reset, "停止后不再归因");
}

#[tokio::test]
async fn an_apparently_healthy_session_is_asked_again_before_it_is_ruled_out() {
    let stage = Stage::new();
    let _clock = Frozen::new();
    let uu = stage.fake("uu-client", "");
    let mut run = Run::new(vec![uu_route("uu", &uu.path, &stage.path("UU"))], guard());
    let mut client = uu.started().await;
    client.print(state(4000, 0, json!({}))).await;
    run.until(|states| is_ready(&states[0])).await;
    let reset = report(json!({"stage": "OPEN/RESULT", "code": "ECONNRESET", "componentGeneration": 1}));

    // 会话正常时失败不归外层。应答之前的状态不能当作答复。
    let script = async {
        assert_eq!(client.heard().await.as_deref(), Some(""));
        client.print(state(4000, 0, json!({"generation": 2}))).await;
        client.assert_running().await;
        client.print(state(4000, 1, json!({"generation": 2}))).await;
    };
    let (kept, ()) = tokio::join!(run.pool.explain(Some("uu"), reset.clone()), script);
    assert_eq!(kept, reset);

    // 组件复位连接时已经更新了状态，只是那一行还在路上。
    let script = async {
        assert_eq!(client.heard().await.as_deref(), Some(""));
        let lost = json!({"session": "reconnecting", "error": {"code": "session_lost"}});
        client.print(state(4000, 2, lost)).await;
    };
    let (explained, ()) = tokio::join!(run.pool.explain(Some("uu"), reset.clone()), script);
    assert_eq!(explained, changed(&reset, json!({"stage": "UU", "code": "ERR_UU_SESSION_LOST"})));

    // 等待应答时组件退出，失败就是由它造成的。时钟没有走动，可见不必等到期限。
    client.print(state(4000, 2, json!({}))).await;
    run.until(|states| states[0].code.is_none()).await;
    let script = async {
        assert_eq!(client.heard().await.as_deref(), Some(""));
        client.exit(1).await;
    };
    let (explained, ()) = tokio::join!(run.pool.explain(Some("uu"), reset.clone()), script);
    assert_eq!(explained, changed(&reset, json!({"stage": "UU", "code": "ERR_UU_HELPER"})));
    run.pool.stop().await.unwrap();
}

#[tokio::test]
async fn access_hints_explain_only_the_link_they_belong_to() {
    let stage = Stage::new();
    let _clock = Frozen::new();
    let cloudflared = stage.cloudflared("cloudflared", "");
    let mut run = Run::new(vec![cloudflare_route("cf", &cloudflared.path, &stage.path("Access"))], guard());
    let mut tunnel = cloudflared.started().await;
    let port = tunnel.listen().await;
    let ready = run.until(|states| is_ready(&states[0])).await.remove(0);
    assert_eq!((ready.dial_port, ready.access.as_deref(), &ready.code), (Some(port), Some("unknown"), &None));
    let reset = report(json!({"stage": "TCP/TLS", "code": "ECONNRESET", "retryable": true}));
    assert_eq!(run.pool.explain(Some("cf"), reset.clone()).await, reset, "没有提示时不归因");

    let link = "https://access.example.test/private-onetime-link";
    let hints = [
        ("A browser window should have opened at the following URL:", "LOGIN_REQUIRED", Some("loginRequired"), false),
        (
            "Please open the following URL and log in with your Cloudflare account:",
            "BROWSER",
            Some("loginRequired"),
            false,
        ),
        ("2026-12-25T00:00:00Z ERR Access Denied", "DENIED", Some("denied"), false),
        // 连接失败不推翻上一次的 Access 结论。
        ("ERR failed to connect to origin", "CONNECT", Some("denied"), true),
    ];
    // 提示写入标准错误之后连接才断开；归因总要用上刚写下的这一条，而不是上一次的。守卫醒来时，提示和
    // 归因的确认请求同时在等它。
    for (hint, code, access, retryable) in hints.repeat(8) {
        tunnel.refuse(Some(&format!("{hint}\n{link}"))).await;
        let asleep = freeze(tunnel.parent());
        assert_eq!(exchange(&ready, "trigger").await.unwrap(), "");
        let wake = async {
            settle().await;
            drop(asleep);
        };
        let code = format!("ERR_CLOUDFLARE_{code}");
        let (explained, ()) = tokio::join!(run.pool.explain(Some("cf"), reset.clone()), wake);
        assert_eq!(explained, changed(&reset, json!({"code": code, "retryable": retryable})));
        let states = run.pool.snapshot();
        assert!(code_is(&states[0], &code));
        assert_eq!(states[0].access.as_deref(), access);
    }
    let notified = run.history().len();
    assert_eq!(exchange(&ready, "trigger").await.unwrap(), "");
    for failure in [
        "ECONNREFUSED",
        "ECONNRESET",
        "ECONNABORTED",
        "EPIPE",
        "ETIMEDOUT",
        "ERR_TLS_HANDSHAKE_TIMEOUT",
        "ERR_TUNNEL_CLOSED",
    ] {
        let explained = run.pool.explain(Some("cf"), changed(&reset, json!({"code": failure}))).await;
        assert_eq!(explained, changed(&reset, json!({"code": "ERR_CLOUDFLARE_CONNECT", "retryable": true})));
    }
    assert_eq!(run.history().len(), notified, "重复的提示不再通知");
    for other in [
        changed(&reset, json!({"action": "direct"})),
        changed(&reset, json!({"stage": "LOCAL"})),
        changed(&reset, json!({"routeID": "other"})),
        changed(&reset, json!({"code": "ERR_TLS_CERT_ALTNAME_INVALID"})),
        changed(&reset, json!({"stage": "AUTH", "code": "ERR_TUNNEL_AUTH"})),
        changed(&reset, json!({"stage": "OPEN/RESULT", "code": "ERR_TARGET", "resultByte": 5})),
        changed(&reset, json!({"stage": "RESPONSE", "code": "ERR_HTTP_STATUS", "httpStatus": 403})),
        changed(&reset, json!({"stage": "RESPONSE"})),
        changed(&reset, json!({"componentGeneration": 0})),
    ] {
        assert_eq!(run.pool.explain(Some("cf"), other.clone()).await, other);
    }

    // 旧端点或别的线路建链成功，不能清除这个端点的提示。
    run.pool.connected("cf", Some(port ^ 1));
    run.pool.connected("other", Some(port));
    assert!(code_is(&run.pool.snapshot()[0], "ERR_CLOUDFLARE_CONNECT"));
    tunnel.refuse(None).await;
    assert_eq!(exchange(&ready, "fresh").await.unwrap(), "fresh");
    run.pool.connected("cf", Some(port));
    assert_eq!(run.pool.snapshot()[0], ready);
    let notified = run.history().len();
    run.pool.connected("cf", None);
    assert_eq!(run.history().len(), notified, "没有提示可清除时不通知");
    run.pool.stop().await.unwrap();
    let exposed = serde_json::to_string(&run.history()).unwrap();
    assert!(!exposed.contains("onetime") && !exposed.contains("access.example.test"));
}

#[tokio::test]
async fn a_crash_replaces_only_that_component_and_a_new_network_retries_at_once() {
    let stage = Stage::new();
    let (cloudflared, uu) = (stage.cloudflared("cloudflared", ""), stage.fake("uu-client", ""));
    let routes = vec![
        cloudflare_route("cf", &cloudflared.path, &stage.path("Access")),
        uu_route("uu", &uu.path, &stage.path("UU")),
    ];
    // 退避远长于用例，重启只能来自切网。
    let hour = Duration::from_secs(3_600);
    let mut run = Run::with(routes, guard(), |pool| pool.with_delays(hour, hour));
    let mut tunnel = cloudflared.started().await;
    let mut client = uu.started().await;
    tunnel.listen().await;
    client.print(state(4000, 0, json!({}))).await;
    run.until(|states| states.iter().all(is_ready)).await;

    kill(tunnel.pid());
    let states = run.until(|states| states[0].state == RouteState::Backoff).await;
    let (due, minute) = (SystemTime::now() + hour, Duration::from_secs(60));
    let expected = iso(due - minute)..iso(due + minute);
    assert!(states[0].dial_port.is_none() && expected.contains(states[0].retry_at.as_ref().unwrap()));
    assert!(code_is(&states[0], "ERR_CLOUDFLARE_HELPER") && is_ready(&states[1]));
    // 组件不在时，连接失败由它造成。退出之前的建链结果此时才送到，也不能抹去这个原因。
    run.pool.connected("cf", None);
    let refused = report(json!({"stage": "TCP/TLS", "code": "ECONNREFUSED", "componentGeneration": 1}));
    let explained = changed(&refused, json!({"code": "ERR_CLOUDFLARE_HELPER", "retryable": true}));
    assert_eq!(run.pool.explain(Some("cf"), refused).await, explained);

    let change = async {
        run.pool.network_changed().await;
        assert_eq!(run.history().last().unwrap()[0].state, RouteState::Starting);
        let mut tunnel = cloudflared.started().await;
        (tunnel.listen().await, tunnel)
    };
    // 仍在运行的 UU 组件只更新状态。
    let (heard, (port, tunnel)) = tokio::join!(client.heard(), change);
    assert_eq!(heard.as_deref(), Some(""));
    let states = run.until(|states| is_ready(&states[0])).await;
    assert_eq!((states[0].component_generation, states[0].dial_port), (2, Some(port)));
    assert_eq!(exchange(&states[0], "restarted").await.unwrap(), "restarted");
    assert_eq!(states[1].component_generation, 1);

    kill(client.pid());
    let states = run.until(|states| states[1].state == RouteState::Backoff).await;
    assert!(code_is(&states[1], "ERR_UU_HELPER") && states[1].uu.is_none());
    kill(tunnel.pid());
    run.until(|states| states[0].state == RouteState::Backoff).await;
    // 退避期间停止不必等待，之后切网也不再重启。
    let (a, b) = tokio::join!(run.pool.stop(), run.pool.stop());
    a.unwrap();
    b.unwrap();
    let notified = run.history().len();
    run.pool.network_changed().await;
    run.pool.start();
    assert_eq!(run.history().len(), notified);
    let last = run.history().pop().unwrap();
    assert!(last.iter().all(|status| status.state == RouteState::Stopped && status.dial_port.is_none()));
    assert!(cloudflared.is_idle() && uu.is_idle());
}

#[tokio::test]
async fn backoff_ends_by_itself_and_keeps_the_reason_the_component_gave() {
    let stage = Stage::new();
    let uu = stage.fake("uu-client", "");
    let mut run = Run::eager(vec![uu_route("uu", &uu.path, &stage.path("UU"))], guard());
    // 组件说明原因后立即退出。退出要等输出读完才处理，原因不能丢。
    for generation in 1..=20 {
        let mut client = uu.started().await;
        client.print(json!({"event": "error", "code": "already_running", "message": "synthetic"})).await;
        client.exit(1).await;
        let failed =
            |status: &RouteStatus| status.state == RouteState::Backoff || status.component_generation > generation;
        run.until(|states| failed(&states[0])).await;
    }
    run.pool.stop().await.unwrap();
    let codes: Vec<_> = run.history().into_iter().filter(|states| states[0].state == RouteState::Backoff).collect();
    assert!(codes.len() == 20 && codes.iter().all(|states| code_is(&states[0], "ERR_UU_ALREADY_RUNNING")));
}

#[tokio::test]
async fn a_missing_program_is_retried_until_it_is_stopped() {
    let stage = Stage::new();
    let access = stage.path("Access");
    let routes = vec![
        uu_route("uu", &stage.path("moved"), &stage.path("UU")),
        cloudflare_route("cf", &stage.path("moved"), &access),
    ];
    let mut run = Run::new(routes, guard());
    let states = run.until(|states| states.iter().all(|status| status.state == RouteState::Backoff)).await;
    assert!(code_is(&states[0], "ERR_UU_HELPER") && code_is(&states[1], "ERR_CLOUDFLARE_HELPER"));
    run.pool.stop().await.unwrap();

    // 守卫本身不能启动时同样重试；状态目录无法建立则重试也没有用。
    let blocked = stage.script("file", "") + "/Access";
    let mut absent = guard();
    absent.path = stage.path("absent").into();
    let routes =
        vec![cloudflare_route("cf", "/bin/false", &access), cloudflare_route("blocked", "/bin/false", &blocked)];
    let mut run = Run::new(routes, absent);
    let states = run.until(|states| states.iter().all(|status| status.state != RouteState::Starting)).await;
    let expected = [RouteState::Backoff, RouteState::Failed];
    assert!(states.iter().map(|status| status.state).eq(expected));
    assert!(states.iter().all(|status| code_is(status, "ERR_CLOUDFLARE_HELPER")));
    run.pool.stop().await.unwrap();
}

#[tokio::test]
async fn the_log_says_why_a_component_cannot_be_started() {
    let stage = Stage::new();
    let helper = stage.path("moved");
    let (_owner, mut output) = own(&[uu_route("uu", &helper, &stage.path("UU"))]);
    let expected = format!(" UU 传输退出（spawn {helper} ENOENT）");
    while !soon(output.next_line()).await.unwrap().expect("监管者提前退出").ends_with(&expected) {}
}

#[tokio::test]
async fn a_component_is_asked_to_finish_before_it_is_killed() {
    let stage = Stage::new();
    // 外层的 sh 收到 SIGTERM 后稍等片刻，留下记号再退出。木偶报到时它已经准备好。
    let setup = "if [ -z \"$INNER\" ]; then
        trap 'sleep 0.1; : > \"$0.finished\"; exit' TERM
        INNER=1 \"$0\" \"$@\" &
        wait
        fi";
    let cloudflared = stage.cloudflared("cloudflared", setup);
    let run = Run::new(vec![cloudflare_route("cf", &cloudflared.path, &stage.path("Access"))], guard());
    let _tunnel = cloudflared.started().await;
    run.pool.stop().await.unwrap();
    assert!(std::path::Path::new(&format!("{}.finished", cloudflared.path)).exists());
}

#[tokio::test]
async fn stopping_waits_for_a_component_that_ignores_the_request() {
    let stage = Stage::new();
    // 时钟不走动，强制结束只能由守卫完成。
    let _clock = Frozen::new();
    let cloudflared = stage.cloudflared("cloudflared", "trap '' TERM");
    let mut run = Run::new(vec![cloudflare_route("cf", &cloudflared.path, &stage.path("Access"))], guard());
    // 还没有监听。
    let tunnel = cloudflared.started().await;
    let processes = [tunnel.pid(), tunnel.parent()];
    assert_eq!(run.until(|_| true).await[0].state, RouteState::Starting);
    run.pool.stop().await.unwrap();
    assert!(!processes.into_iter().any(is_alive));
}

#[tokio::test]
async fn each_access_route_has_its_own_listener_and_an_early_stop_publishes_none() {
    let stage = Stage::new();
    let fakes = [stage.cloudflared("first", ""), stage.cloudflared("second", "")];
    let access = stage.path("Access");
    let routes = ["first", "second"].map(|id| cloudflare_route(id, &stage.path(id), &access)).to_vec();
    let mut run = Run::new(routes.clone(), guard());
    let start = async |fake: &Fake| {
        let mut tunnel = fake.started().await;
        (tunnel.listen().await, tunnel)
    };
    let (first, second) = tokio::join!(start(&fakes[0]), start(&fakes[1]));
    let states = run.until(|states| states.iter().all(is_ready)).await;
    assert_ne!(first.0, second.0);
    assert!(states.iter().map(|status| status.dial_port).eq([Some(first.0), Some(second.0)]));
    run.pool.stop().await.unwrap();

    // 一个还没有监听，另一个刚完成监听，守卫可能正在上报；UU 组件还没有给出状态。
    let uu = stage.fake("uu-client", "");
    let run = Run::new([routes, vec![uu_route("uu", &uu.path, &stage.path("UU"))]].concat(), guard());
    let (idle, mut late, client) = tokio::join!(fakes[0].started(), fakes[1].started(), uu.started());
    let processes = [idle.pid(), idle.parent(), late.pid(), late.parent(), client.pid()];
    late.listen().await;
    run.pool.stop().await.unwrap();
    let states = run.pool.snapshot();
    assert!(states.iter().all(|status| status.state == RouteState::Stopped && status.dial_port.is_none()));
    assert!(!processes.into_iter().any(is_alive));
    // 启动后立即停止，组件不再启动。
    let run = Run::new(vec![cloudflare_route("first", &stage.path("first"), &access)], guard());
    run.pool.stop().await.unwrap();
    assert!(fakes[0].is_idle());
}

#[tokio::test]
async fn endless_output_delays_neither_hints_nor_the_stop() {
    let stage = Stage::new();
    // 时钟不走动，停止就只能由守卫完成，不会靠强制结束蒙混过去。
    let _clock = Frozen::new();
    let cloudflared = stage.cloudflared("cloudflared", "");
    let mut run = Run::new(vec![cloudflare_route("cf", &cloudflared.path, &stage.path("Access"))], guard());
    let mut tunnel = cloudflared.started().await;
    tunnel.babble().await;
    tunnel.listen().await;
    let ready = run.until(|states| is_ready(&states[0])).await.remove(0);
    let reset = report(json!({"stage": "TCP/TLS", "code": "ECONNRESET"}));
    for (hint, code) in [("ERR Access denied", "DENIED"), ("ERR failed to connect to origin", "CONNECT")].repeat(5) {
        tunnel.refuse(Some(hint)).await;
        assert_eq!(exchange(&ready, "trigger").await.unwrap(), "");
        let explained = run.pool.explain(Some("cf"), reset.clone()).await;
        assert_eq!(explained["code"], format!("ERR_CLOUDFLARE_{code}"));
    }
    let processes = [tunnel.pid(), tunnel.parent()];
    run.pool.stop().await.unwrap();
    assert!(!processes.into_iter().any(is_alive));
}

#[tokio::test]
async fn a_guard_asked_to_terminate_takes_its_component_along() {
    let stage = Stage::new();
    let cloudflared = stage.cloudflared("cloudflared", "");
    let hour = Duration::from_secs(3_600);
    let routes = vec![cloudflare_route("cf", &cloudflared.path, &stage.path("Access"))];
    let mut run = Run::with(routes, guard(), |pool| pool.with_delays(hour, hour));
    let tunnel = cloudflared.started().await;
    let processes = [tunnel.pid(), tunnel.parent()];
    signal(processes[1], Signal::TERM);
    let states = run.until(|states| states[0].state == RouteState::Backoff).await;
    assert!(code_is(&states[0], "ERR_CLOUDFLARE_HELPER"));
    assert!(!processes.into_iter().any(is_alive));
}

/// 调用方会把这些操作派生成任务。
#[test]
fn every_operation_can_be_spawned() {
    fn sendable<T: Send>(_: fn(&'static Pool) -> T) {}
    sendable(Pool::stop);
    sendable(Pool::network_changed);
    sendable(Pool::refresh_outside);
    sendable(|pool| pool.explain(None, Report::new()));
}

#[tokio::test]
async fn a_pool_that_never_started_can_be_stopped() {
    let stage = Stage::new();
    let uu = stage.fake("uu-client", "");
    let (record, notified) = std::sync::mpsc::channel();
    let record = std::sync::Mutex::new(record);
    let routes = vec![uu_route("uu", &uu.path, &stage.path("UU"))];
    let pool = Pool::new(routes, guard(), move |states| record.lock().unwrap().send(states).unwrap());
    assert_eq!(pool.snapshot()[0].state, RouteState::Stopped);
    pool.stop().await.unwrap();
    pool.start();
    assert_eq!(notified.try_iter().count(), 1);
    assert!(uu.is_idle());
}

#[tokio::test]
async fn every_component_is_reclaimed_when_the_supervisor_is_killed() {
    let stage = Stage::new();
    let (cloudflared, uu) = (stage.cloudflared("cloudflared", ""), stage.fake("uu-client", ""));
    let access = stage.path("Access");
    let routes = [cloudflare_route("cf", &cloudflared.path, &access), uu_route("uu", &uu.path, &stage.path("UU"))];
    let (mut owner, mut output) = own(&routes);
    let (mut tunnel, mut client) = tokio::join!(cloudflared.started(), uu.started());
    let port = tunnel.listen().await;
    loop {
        let line = soon(output.next_line()).await.unwrap().expect("监管者提前退出");
        let Ok(states) = serde_json::from_str::<Vec<RouteStatus>>(&line) else { continue };
        if is_ready(&states[0]) {
            assert_eq!(states[0].dial_port, Some(port));
            break;
        }
    }
    owner.start_kill().unwrap();
    owner.wait().await.unwrap();
    // UU 组件看到标准输入关闭；cloudflared 不看标准输入，由守卫回收。
    assert_eq!(client.heard().await, None);
    let guard = tunnel.parent();
    tunnel.ended().await;
    client.exit(0).await;
    soon(async {
        while is_alive(guard) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

#[tokio::test]
async fn the_death_of_a_guard_is_reported_only_after_its_group_is_gone() {
    let stage = Stage::new();
    let fakes = [stage.cloudflared("first", "trap '' TERM"), stage.cloudflared("second", "")];
    let access = stage.path("Access");
    let routes = ["first", "second"].map(|id| cloudflare_route(id, &stage.path(id), &access)).to_vec();
    let hour = Duration::from_secs(3_600);
    let mut run = Run::with(routes, guard(), |pool| pool.with_delays(hour, hour));
    let (mut tunnel, mut other) = tokio::join!(fakes[0].started(), fakes[1].started());
    tokio::join!(tunnel.listen(), other.listen());
    let before = run.until(|states| states.iter().all(is_ready)).await;
    let (component, guard) = (tunnel.pid(), tunnel.parent());
    assert!(guard > 1 && guard != std::process::id() as i32);
    let group = Pid::from_raw(guard).unwrap();
    assert_eq!(getsid(Pid::from_raw(component)).unwrap(), group, "守卫和组件自成会话");

    kill(guard);
    let states = run.until(|states| !is_ready(&states[0])).await;
    assert_eq!(states[0].state, RouteState::Backoff);
    assert!(code_is(&states[0], "ERR_CLOUDFLARE_HELPER"));
    assert!(!is_alive(component), "守卫退出后仍有旧监听进程");
    assert_eq!(test_kill_process_group(group), Err(Errno::SRCH), "自有进程组还没有回收");
    assert_eq!(exchange(&before[0], "old").await.unwrap_err().kind(), std::io::ErrorKind::ConnectionRefused);
    assert_eq!(exchange(&before[1], "unaffected").await.unwrap(), "unaffected");

    let change = async {
        run.pool.network_changed().await;
        let mut tunnel = fakes[0].started().await;
        tunnel.listen().await;
        tunnel
    };
    let tunnel = change.await;
    let states = run.until(|states| is_ready(&states[0])).await;
    assert_eq!(states[0].component_generation, before[0].component_generation + 1);
    assert_eq!(states[1], before[1]);
    assert_eq!(exchange(&states[0], "new").await.unwrap(), "new");
    let processes = [tunnel.pid(), tunnel.parent(), other.pid(), other.parent()];
    run.pool.stop().await.unwrap();
    assert!(!processes.into_iter().any(is_alive));
}
