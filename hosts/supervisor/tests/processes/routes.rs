//! 带线路的桌面会话：线路组件与入口并列监管，外层故障归因，本机桥身份。

use crate::{
    desktop::Starter,
    kernel,
    support::{Fixture, alive, eventually, kill, route},
};
use serde_json::{Value, json};
use std::{fs, path::PathBuf, time::Duration};
use wataru_base::{Abort, Fault};
use wataru_supervisor::{Command as Control, Launch, Setup, Work, command, launch};
use wataru_transports::{Components, Location};

/// UU 组件替身，行为由状态目录中的脚本决定，运行中可以改写。
pub struct Helper {
    pub program: PathBuf,
    pub state: PathBuf,
}

impl Helper {
    pub fn new(fixture: &Fixture, script: Value) -> Self {
        let program = fixture.root.join("uu-client");
        let state = fixture.root.join("uu");
        fs::create_dir(&state).unwrap();
        // 组件只得到 PATH 和 LANG，角色由包装脚本传入。
        let exe = kernel().program;
        let body = format!("#!/bin/sh\n{}=1 exec '{}' uu-helper \"$@\"\n", crate::ROLES, exe.display());
        // 由子进程写入：并行的用例正在创建进程时，本进程持有的可写描述符会让紧接着的执行报 `ETXTBSY`。
        let write = ["-c", "printf %s \"$1\" > \"$0\" && chmod 755 \"$0\""];
        let written = std::process::Command::new("/bin/sh").args(write).arg(&program).arg(body).status();
        assert!(written.unwrap().success());
        let helper = Self { program, state };
        helper.set(script);
        helper
    }

    pub fn set(&self, script: Value) {
        fs::write(self.state.join("next.json"), script.to_string()).unwrap();
        fs::rename(self.state.join("next.json"), self.state.join("script.json")).unwrap();
    }

    pub fn route(&self) -> Value {
        let uu = json!({"deviceID": "linux", "exitHost": "127.0.0.1", "exitPort": 57723});
        json!({"id": "uu", "endpointID": "exit", "kind": "uu", "uu": uu})
    }

    pub fn components(&self) -> Components {
        let text = |path: &PathBuf| path.to_str().unwrap().to_owned();
        let uu = Location { helper: text(&self.program), state_dir: text(&self.state) };
        Components { uu: Some(uu), cloudflare: None }
    }

    /// 启动过的每一代组件。
    pub fn runs(&self) -> Vec<u32> {
        let text = fs::read_to_string(self.state.join("runs")).unwrap_or_default();
        text.lines().map(|line| line.parse().unwrap()).collect()
    }
}

fn plain() -> Value {
    route("plain")
}

/// `routes` 里的第一条是所选线路。
struct Case<'a> {
    routes: Value,
    policy: &'a str,
    capture: &'a str,
    helper: Option<&'a Helper>,
}

/// 只有一条直接拨号的线路。
fn direct<'a>(policy: &'a str) -> Case<'a> {
    Case { routes: json!([plain()]), policy, capture: "manual", helper: None }
}

/// 所选线路是 UU。
fn through(helper: &Helper) -> Case<'_> {
    Case { routes: json!([helper.route()]), policy: "proxy", capture: "manual", helper: Some(helper) }
}

impl Fixture {
    fn managed(&self, case: &Case<'_>, behave: Value) -> Launch {
        let mut setup: Setup = self.setup_with(0, behave, case.routes.clone(), case.policy);
        setup.configuration.capture = serde_json::from_value(json!({"mode": case.capture, "mtu": 1280})).unwrap();
        setup.components = case.helper.map(Helper::components).unwrap_or_default();
        self.start_with(setup)
    }

    async fn launch_managed(&self, case: &Case<'_>, behave: Value) -> Value {
        launch(&kernel(), self.managed(case, behave), &Abort::new()).await.unwrap()
    }

    async fn act(&self, action: &str, expected: &Value, network_id: Option<&str>) -> Value {
        let mut control = Control { expected: Some(expected.clone()), ..self.control(action) };
        control.details.extend(network_id.map(|id| ("networkID".to_owned(), json!(id))));
        self.send(control).await.unwrap()
    }
}

pub fn events<'a>(snapshot: &'a Value, kind: &str) -> Vec<&'a Value> {
    snapshot["events"].as_array().unwrap().iter().filter(|event| event["kind"] == kind).collect()
}

fn pid(value: &Value) -> u32 {
    value.as_u64().unwrap() as u32
}

pub async fn a_managed_worker_learns_its_routes_first() {
    let fixture = Fixture::new();
    let network = direct("smart");
    let live = fixture.launch_managed(&network, json!({})).await;
    let [worker] = &fixture.workers()[..] else { panic!("应当只有一个入口") };
    assert_eq!((&worker["desktop"], &worker["args"]), (&json!("1"), &json!([])));
    let [message] = &fixture.received("configure")[..] else { panic!("运行配置只发一次") };
    let Work::Client(setup) = fixture.managed(&network, json!({})).work else { unreachable!() };
    assert_eq!(message["configuration"], json!(setup.configuration));
    assert_eq!(message["networkID"], "wifi/one");
    assert_eq!(message["rulesFile"], json!(fixture.file("rules.json")));
    let state = &message["states"][0];
    assert_eq!((&state["id"], &state["state"]), (&json!("plain"), &json!("ready")));
    assert_eq!((&state["dialHost"], &state["dialPort"]), (&json!("192.0.2.1"), &json!(57723)));
    assert!(message.get("bridgePort").is_none() && message.get("bridgeIdentity").is_none());

    // 线路先于入口启动，此时还没有任何一代入口。
    let first = &live["events"][0];
    assert_eq!((&first["kind"], &first["message"]), (&json!("route.state"), &json!("tcp · ready")));
    assert_eq!(
        (&first["source"], &first["routeID"], &first["level"]),
        (&json!("tcp"), &json!("plain"), &json!("INFO"))
    );
    assert_eq!((first.get("runID"), first.get("code")), (None, None));
    assert_eq!(live["events"][1]["kind"], "service.starting");
    assert!(live.get("transport").is_none() && live.get("bridge").is_none());
    assert_eq!(live["outside"], json!(["192.0.2.1"]));
    fixture.stop(&live).await.unwrap();
    fixture.finish().await;
}

pub async fn a_start_must_name_the_selected_route() {
    let fixture = Fixture::new();
    let network = direct("smart");
    let start = Launch { route_id: "other".into(), ..fixture.managed(&network, json!({})) };
    let refused = launch(&kernel(), start, &Abort::new()).await.unwrap_err();
    assert_eq!((refused.code(), refused.to_string().as_str()), ("ERR_CONFIG", "启动线路与所选线路不一致"));
    assert!(fixture.files().is_empty());
}

pub async fn direct_profiles_start_their_routes_only_for_a_probe() {
    let fixture = Fixture::new();
    let network = direct("direct");
    let live = fixture.launch_managed(&network, json!({})).await;
    assert_eq!(fixture.received("configure")[0]["states"][0]["state"], "stopped");
    assert!(events(&live, "route.state").is_empty());
    assert_eq!(live["outside"], json!([]), "没有启动的线路不会拨号");
    let result = json!({"probeID": "check", "results": []});
    let probe = json!({"probeID": "check", "replies": [{"type": "probeResult", "data": result}]});
    assert_eq!(fixture.send(fixture.act_on(&live, "probe", "probe", probe)).await.unwrap(), result);
    // 入口开始检查时线路必须已经可用。
    let order: Vec<_> = fixture.messages().iter().map(|message| message["type"].clone()).collect();
    let routes = order.iter().position(|kind| kind == "routes").unwrap();
    assert!(routes < order.iter().position(|kind| kind == "probe").unwrap(), "{order:?}");
    assert_eq!(fixture.received("routes")[0]["states"][0]["state"], "ready");
    let checked = fixture.snapshot().await;
    assert_eq!((events(&checked, "route.state").len(), &checked["outside"]), (1, &json!(["192.0.2.1"])));
    fixture.stop(&live).await.unwrap();
    fixture.finish().await;
}

pub async fn the_bridge_identity_lives_as_long_as_its_supervisor() {
    let fixture = Fixture::new();
    let network = Case { capture: "transparent", ..direct("direct") };
    let first = fixture.launch_managed(&network, json!({})).await;
    let mut fields: Vec<_> = first["bridge"].as_object().unwrap().keys().cloned().collect();
    fields.sort();
    assert_eq!(fields, ["bridgePort", "certificate", "token"]);
    kill(first["childPID"].as_u64().unwrap());
    let waiting = fixture.until("退避", |now| now["state"] == "backoff").await;
    assert!(waiting.get("bridge").is_none(), "没有入口时桥不可用");
    assert!(waiting.get("outside").is_none(), "没有入口时不给出外层地址");
    let next = fixture.until("重新监听", |now| now["state"] == "listening").await;
    assert_eq!(next["supervisorID"], first["supervisorID"]);
    assert_eq!(next["bridge"], first["bridge"], "入口换代沿用端口、证书和令牌");
    let messages = fixture.received("configure");
    assert_eq!(messages[0]["bridgeIdentity"], messages[1]["bridgeIdentity"]);
    assert_eq!((messages[0].get("bridgePort"), &messages[1]["bridgePort"]), (None, &first["bridge"]["bridgePort"]));
    fixture.stop(&next).await.unwrap();

    let fresh = fixture.launch_managed(&network, json!({})).await;
    assert_ne!(fresh["supervisorID"], first["supervisorID"]);
    for field in ["certificate", "token"] {
        assert_ne!(fresh["bridge"][field], first["bridge"][field], "{field}");
    }
    for snapshot in [&first, &waiting, &next, &fresh] {
        assert!(!snapshot.to_string().contains("PRIVATE KEY"));
        for token in [&first["bridge"]["token"], &fresh["bridge"]["token"]] {
            assert!(!snapshot["events"].to_string().contains(token.as_str().unwrap()));
        }
    }
    assert!(!fixture.log("client").contains("PRIVATE KEY"));
    fixture.stop(&fresh).await.unwrap();
    fixture.finish().await;
}

pub async fn the_selected_session_is_reported_apart_from_outside_addresses() {
    let fixture = Fixture::new();
    let helper = Helper::new(&fixture, json!({"outside": ["198.51.100.7"]}));
    let network = through(&helper);
    let live = fixture.launch_managed(&network, json!({})).await;
    let connected = fixture.until("会话建立", |now| now["transport"]["session"] == "connected").await;
    let transport = &connected["transport"];
    assert_eq!((&transport["id"], &transport["path"]), (&json!("uu"), &json!("p2p")));
    assert_eq!((&transport["generation"], transport.get("problem")), (&json!(1), None));
    // 外层地址只用于防环：交给入口，并在快照中单独列出，不混入会话状态、事件和日志。
    let replies = json!([{"type": "refreshOutside", "peer": "192.0.2.1:1"}, {"type": "probeResult", "data": {}}]);
    fixture.send(fixture.act_on(&live, "probe", "probe", json!({"replies": replies}))).await.unwrap();
    let outside = eventually("外层地址", async || fixture.received("outside").pop()).await;
    assert_eq!(outside["id"], fixture.received("probe")[0]["id"]);
    assert_eq!(outside["states"][0]["outside"], json!(["198.51.100.7"]));
    assert!(transport.get("outside").is_none());
    let mut shown = fixture.snapshot().await;
    assert_eq!(shown.as_object_mut().unwrap().remove("outside"), Some(json!(["198.51.100.7"])));
    assert!(!fixture.log("client").contains("198.51.100.7"));
    // 设备一侧的映射目标和组件的参数不是本机的外层地址，快照的任何部分都不给出。
    let (program, state) = (helper.program.to_str().unwrap(), helper.state.to_str().unwrap());
    for private in ["198.51.100.7", "127.0.0.1:57723", program, state] {
        assert!(!shown.to_string().contains(private), "{private}");
    }

    helper.set(json!({"session": "reconnecting", "error": {"code": "session_lost"}}));
    let lost = fixture.until("会话中断", |now| now["transport"]["session"] == "reconnecting").await;
    assert_eq!(lost["transport"]["problem"], "ERR_UU_SESSION_LOST");
    assert_eq!((&lost["runID"], &lost["boundPort"]), (&live["runID"], &live["boundPort"]));
    let event = *events(&lost, "route.state").last().unwrap();
    assert_eq!(event["message"], "uu · ready · reconnecting · ERR_UU_SESSION_LOST");
    assert_eq!((&event["level"], &event["code"]), (&json!("WARN"), &json!("ERR_UU_SESSION_LOST")));
    assert_eq!((&event["source"], &event["runID"]), (&json!("uu"), &live["runID"]));

    helper.set(json!({"route": "relay"}));
    let back = fixture.until("会话恢复", |now| now["transport"]["generation"] == 2).await;
    assert_eq!(back["transport"]["path"], "relay");
    assert_eq!(events(&back, "route.state").last().unwrap()["message"], "uu · ready · connected · relay");
    assert_eq!(helper.runs().len(), 1);
    let stopped = fixture.stop(&back).await.unwrap();
    assert!(!alive(helper.runs()[0]));
    let last: Vec<_> = stopped["events"].as_array().unwrap().iter().rev().take(3).map(|e| &e["message"]).collect();
    assert_eq!(last, ["本地监听已停止", "uu · stopped", "正在停止本地监听"]);
    fixture.finish().await;
}

/// 控制快照会被复制进诊断报告，组件给出的其他内容不能随之流出。
pub async fn mapping_diagnostics_reach_the_console_without_private_text() {
    let fixture = Fixture::new();
    let private = "synthetic-private-field";
    let channels = json!({
        "stage": "ready", "control_ack": true, "file_ack": true, "control_received": true, "tool_status": false,
        "syn_written": 2, "ack_received": 1, "ignored": 0, "invalid": 1, "payload": private,
    });
    let mapping = json!({
        "syn_queued": 2, "ack_matched": 0, "ack_rejected": 0, "remote_timeouts": 0, "ack_unmatched": 1, "malformed": 1,
        "waiting_timeouts": 0, "ack_timeouts": 2, "cancelled": 0, "first_failure": "malformed",
        "last_failure": "ack_timeout", "last_target_failure": "ack_timeout", "key": private,
    });
    let script = json!({
        "target_state": "timeout", "channels": channels,
        "streams": {
            "active": 0, "connecting": 0, "draining": 0, "mapping": mapping, "opened": 0, "failed": 2, "bytes_sent": 0,
            "bytes_received": 0, "extra": private,
        },
    });
    let helper = Helper::new(&fixture, script.clone());
    let network = through(&helper);
    fixture.launch_managed(&network, json!({})).await;
    let first = fixture.until("会话建立", |now| now["transport"]["session"] == "connected").await;
    let transport = &first["transport"];
    assert_eq!(transport["problem"], "ERR_UU_TARGET_TIMEOUT");
    assert_eq!((&transport["targetState"], &transport["targetFailure"]), (&json!("timeout"), &json!("ack_timeout")));
    assert_eq!(
        transport["channels"],
        json!({
            "stage": "ready", "controlAck": true, "fileAck": true, "controlReceived": true, "toolStatus": false,
            "synWritten": 2, "ackReceived": 1, "ignored": 0, "invalid": 1,
        })
    );
    assert_eq!(
        transport["mapping"],
        json!({
            "synQueued": 2, "ackMatched": 0, "ackRejected": 0, "remoteTimeouts": 0, "ackUnmatched": 1, "malformed": 1,
            "waitingTimeouts": 0, "ackTimeouts": 2, "cancelled": 0, "firstFailure": "malformed",
            "lastFailure": "ack_timeout", "active": 0, "opened": 0, "failed": 2, "bytesSent": 0, "bytesReceived": 0,
        })
    );
    assert!(!first.to_string().contains(private));

    let mut lost = script.clone();
    (lost["session"], lost["error"]) = (json!("reconnecting"), json!({"code": "session_lost"}));
    helper.set(lost);
    let down = fixture.until("会话重连", |now| now["transport"]["session"] == "reconnecting").await;
    assert_eq!((down["transport"].get("targetState"), down["transport"].get("targetFailure")), (None, None));

    let mut restored = script;
    restored["target_state"] = json!("accepted");
    for (name, value) in [("stage", json!(private)), ("control_ack", json!(private)), ("invalid", json!(-1))] {
        restored["channels"][name] = value;
    }
    for (name, value) in [("first_failure", json!(private)), ("ack_matched", json!(1))] {
        restored["streams"]["mapping"][name] = value;
    }
    helper.set(restored);
    let back = fixture.until("新会话", |now| now["transport"]["generation"] == 2).await;
    let transport = &back["transport"];
    assert_eq!((&transport["targetState"], transport.get("targetFailure")), (&json!("accepted"), None));
    let mapping = &transport["mapping"];
    assert_eq!((&mapping["lastFailure"], &mapping["ackMatched"]), (&json!("ack_timeout"), &json!(1)));
    assert_eq!((transport["channels"].get("invalid"), transport.get("problem")), (None, None));
    assert!(!back.to_string().contains(private));
    assert!(!fixture.log("client").contains(private));
    fixture.stop(&back).await.unwrap();
    fixture.finish().await;
}

pub async fn outer_failures_are_attributed_once_per_item() {
    for restart in [false, true] {
        check_outer_failures(restart).await;
    }
}

async fn check_outer_failures(restart: bool) {
    let fixture = Fixture::new();
    let helper = Helper::new(&fixture, json!({}));
    let network = Case { routes: json!([helper.route(), plain()]), ..through(&helper) };
    let live = fixture.launch_managed(&network, json!({})).await;
    let first = fixture.until("会话建立", |now| now["transport"]["session"] == "connected").await;
    let generation = first["transport"]["componentGeneration"].as_u64().unwrap();
    let item = |case: &str, stage: &str, code: Option<&str>, component: u64| {
        let mut data = json!({
            "probeID": "check", "caseID": case, "protocol": "HTTP", "stage": stage,
            "routeID": "uu", "componentGeneration": component,
        });
        if let Some(code) = code {
            for (name, value) in [("code", json!(code)), ("outcome", json!("failed")), ("retryable", json!(false))] {
                data[name] = value;
            }
        }
        let event = json!({"source": "probe", "kind": "probe.stage", "message": "检查", "probeID": "check", "caseID": case,
            "stage": stage, "code": code, "routeID": "uu", "componentGeneration": component});
        json!({"type": "probeProgress", "data": data, "event": event})
    };
    let business = |route: Option<&str>| {
        let mut event = json!({"source": "client", "kind": "tunnel.interrupted", "message": "隧道中断",
            "stage": "RESPONSE", "code": "ECONNRESET"});
        if let Some(route) = route {
            event["routeID"] = route.into();
        }
        json!({"type": "event", "event": event})
    };
    let current = generation + u64::from(restart);
    let mut untraced = item("unknown", "TCP/TLS", Some("ECONNRESET"), generation);
    for field in ["data", "event"] {
        untraced[field].as_object_mut().unwrap().remove("componentGeneration");
    }
    let probe = json!({
        "probeID": "check",
        // 第一项已经结束，第二项的拨号报告在会话中断或组件重启之后才到达。
        "replies": [item("cut", "RESPONSE", Some("ERR_INCOMPLETE_RESPONSE"), generation)],
        "later": [
            item("late", "TCP/TLS", None, generation), item("late", "TCP/TLS", Some("ECONNRESET"), generation),
            untraced,
            item("lost", "TCP/TLS", None, current), item("lost", "TCP/TLS", Some("ECONNRESET"), current),
            item("certificate", "TCP/TLS", Some("CERT_HAS_EXPIRED"), current),
            business(Some("uu")), business(Some("plain")), business(None),
            {"type": "probeResult", "data": {"probeID": "check", "results": ["入口自己的结论不采用"]}},
        ],
    });
    let mut progress = Vec::new();
    let kernel = kernel();
    let signal = Abort::new();
    let control = fixture.act_on(&live, "probe", "probe", probe);
    let check = command(&kernel, control, &signal, |item| progress.push(item));
    let disturb = async {
        fixture.until("第一项结束", |now| !events(now, "probe.stage").is_empty()).await;
        if restart {
            kill(helper.runs()[0].into());
        }
        helper.set(json!({"session": "reconnecting", "error": {"code": "session_lost"}}));
        let lost = fixture.until("会话中断", |now| now["transport"]["problem"] == "ERR_UU_SESSION_LOST").await;
        assert_eq!(lost["transport"]["componentGeneration"], current);
        fixture.act("clearLearning", &live, None).await;
    };
    let (result, ()) = tokio::join!(check, disturb);
    let summary = |item: &Value| json!([item["caseID"], item["stage"], item["code"], item["retryable"]]);
    let result = result.unwrap();
    assert_eq!(result["results"][1], progress[2]);
    assert_eq!(result["results"][1]["componentGeneration"], generation);
    let results: Vec<_> = result["results"].as_array().unwrap().iter().map(summary).collect();
    let (stage, code) = if restart { ("TCP/TLS", "ECONNRESET") } else { ("UU", "ERR_UU_SESSION_LOST") };
    assert_eq!(
        results,
        [
            json!(["cut", "RESPONSE", "ERR_INCOMPLETE_RESPONSE", false]),
            json!(["late", stage, code, !restart]),
            json!(["unknown", "TCP/TLS", "ECONNRESET", false]),
            json!(["lost", "UU", "ERR_UU_SESSION_LOST", true]),
            json!(["certificate", "TCP/TLS", "CERT_HAS_EXPIRED", false]),
        ]
    );
    // 只有同一代的拨号才应显示为正在等待 UU。
    let steps: Vec<_> = progress.iter().map(|item| json!([item["caseID"], item["stage"], item["code"]])).collect();
    assert_eq!(steps[1], json!(["late", stage, null]));
    assert_eq!(steps[4], json!(["lost", "UU", null]));
    let current = fixture.snapshot().await;
    let logged: Vec<_> =
        events(&current, "probe.stage").iter().map(|e| json!([e["caseID"], e["stage"], e["code"]])).collect();
    assert_eq!(logged, steps, "日志与进度来自同一次归因");
    let traffic: Vec<_> = events(&current, "tunnel.interrupted")
        .iter()
        .map(|event| json!([event["routeID"], event["stage"], event["code"]]))
        .collect();
    assert_eq!(
        traffic,
        [
            json!(["uu", "UU", "ERR_UU_SESSION_LOST"]),
            json!(["plain", "RESPONSE", "ECONNRESET"]),
            // 没有经过线路的业务不能记到所选线路上。
            json!([null, "RESPONSE", "ECONNRESET"]),
        ]
    );
    fixture.stop(&live).await.unwrap();
    fixture.finish().await;
}

/// 归因要等组件答复，入口的样本可能在它退出之后才轮到处理。此时已经知道它不在了，不能报告启动成功。
pub async fn a_sample_handled_after_the_worker_exited_is_not_a_success() {
    let fixture = Fixture::new();
    let helper = Helper::new(&fixture, json!({"silent": true}));
    let network = through(&helper);
    let broken = json!({"type": "event", "event": {"source": "client", "kind": "tunnel.interrupted",
        "message": "隧道中断", "routeID": "uu", "stage": "RESPONSE", "code": "ECONNRESET"}});
    // 组件不答复，每条事件最多等一秒。入口早在轮到样本之前就已退出。
    let mut words = vec![broken; 5];
    words.push(json!({"type": "metrics", "metrics": {"activeCount": 0}}));
    let mut starter = Starter::spawn(&fixture);
    let offer = starter.offer(&fixture.managed(&network, json!({"exitOnSample": 44, "lastWords": words}))).await;
    fixture.until("会话建立", |now| now["transport"]["session"] == "connected").await;
    let began = std::time::Instant::now();
    starter.send(json!({"accept": offer}));
    assert_eq!(starter.receive().await, json!({"error": {"code": "ERR_STARTUP", "unknown": true}}));
    assert!(began.elapsed() < Duration::from_secs(4), "入口退出之后不再为归因等待");
    starter.exit_code().await;
    let view = fixture.snapshot().await;
    assert_eq!(events(&view, "tunnel.interrupted").len(), 5, "退出之前的事件仍要记录");
    assert!(events(&view, "service.listening").is_empty());
    assert!(!helper.runs().into_iter().any(alive));
    fixture.finish().await;
}

pub async fn workers_and_components_are_replaced_independently() {
    let fixture = Fixture::new();
    let helper = Helper::new(&fixture, json!({}));
    let network = through(&helper);
    fixture.launch_managed(&network, json!({})).await;
    let first = fixture.until("会话建立", |now| now["transport"]["session"] == "connected").await;
    kill(first["childPID"].as_u64().unwrap());
    let second = fixture.until("入口恢复", |now| now["state"] == "listening" && now["runID"] != first["runID"]).await;
    assert_eq!(helper.runs().len(), 1);
    let port = &second["transport"]["dialPort"];
    assert_eq!((&second["transport"]["generation"], port), (&json!(1), &first["transport"]["dialPort"]));
    assert_eq!(fixture.received("configure")[1]["states"][0]["dialPort"], *port);

    // 组件文件暂时不在，重新拉起会一直失败。
    let moved = helper.program.with_extension("moved");
    fs::rename(&helper.program, &moved).unwrap();
    kill(helper.runs()[0].into());
    let down = fixture.until("组件退出", |now| now.get("transport").is_none()).await;
    let event = *events(&down, "route.state").last().unwrap();
    assert_eq!((&event["code"], &event["level"]), (&json!("ERR_UU_HELPER"), &json!("WARN")));
    fs::rename(&moved, &helper.program).unwrap();
    let third = fixture.until("组件恢复", |now| now["transport"]["session"] == "connected").await;
    assert_eq!(helper.runs().len(), 2);
    assert!(third["transport"]["componentGeneration"].as_u64() > second["transport"]["componentGeneration"].as_u64());
    // 组件换代不重启本地入口，也不影响其他连接。
    for field in ["runID", "childPID", "boundPort", "restartCount"] {
        assert_eq!(third[field], second[field], "{field}");
    }
    fixture.stop(&third).await.unwrap();
    assert!(!helper.runs().into_iter().any(alive));
    fixture.finish().await;
}

pub async fn a_killed_supervisor_leaves_no_process_behind() {
    let fixture = Fixture::new();
    let helper = Helper::new(&fixture, json!({}));
    let network = through(&helper);
    let live = fixture.launch_managed(&network, json!({})).await;
    kill(live["pid"].as_u64().unwrap());
    eventually("入口与组件退出", async || {
        (!alive(pid(&live["childPID"])) && !helper.runs().into_iter().any(alive)).then_some(())
    })
    .await;
    // 遗留的记录不影响下一次启动。
    let next = fixture.launch_managed(&network, json!({})).await;
    fixture.stop(&next).await.unwrap();
    fixture.finish().await;
}

pub async fn a_stuck_component_delays_the_stop_answer() {
    let fixture = Fixture::new();
    let helper = Helper::new(&fixture, json!({"stubborn": true}));
    let network = through(&helper);
    let live = fixture.launch_managed(&network, json!({})).await;
    eventually("组件启动", async || helper.runs().pop()).await;
    fixture.until("会话建立", |now| now["transport"]["session"] == "connected").await;
    let began = std::time::Instant::now();
    assert_eq!(fixture.stop(&live).await.unwrap()["state"], "absent");
    assert!(began.elapsed() >= Duration::from_millis(4_400));
    assert!(!alive(pid(&live["childPID"])) && !alive(helper.runs()[0]));
    fixture.finish().await;
}

pub async fn a_start_that_fails_takes_its_components_down() {
    let fixture = Fixture::new();
    let helper = Helper::new(&fixture, json!({}));
    let network = through(&helper);
    let start = fixture.managed(&network, json!({"fail": "EADDRINUSE"}));
    let refused = launch(&kernel(), start, &Abort::new()).await.unwrap_err();
    assert_eq!((refused.code(), refused.unknown), ("EADDRINUSE", false));
    assert!(!helper.runs().into_iter().any(alive));

    let signal = Abort::new();
    let kernel = kernel();
    let started = helper.runs().len();
    let cancel = async {
        eventually("组件启动", async || (helper.runs().len() > started).then_some(())).await;
        signal.abort(Fault::aborted("用户取消"));
    };
    let (cancelled, ()) =
        tokio::join!(launch(&kernel, fixture.managed(&network, json!({"mute": true})), &signal), cancel);
    assert_eq!(cancelled.unwrap_err().code(), "ABORT_ERR");
    assert!(!helper.runs().into_iter().any(alive));
    assert_eq!(fixture.snapshot().await["state"], "absent");
    fixture.finish().await;
}

pub async fn network_actions_reach_this_and_the_next_generation() {
    let fixture = Fixture::new();
    let network = direct("smart");
    let live = fixture.launch_managed(&network, json!({})).await;
    assert_eq!(fixture.act("networkChanged", &live, Some("wired/two")).await, json!({}));
    assert_eq!(fixture.act("clearLearning", &live, None).await, json!({}));
    assert_eq!(fixture.act("reloadRules", &live, None).await, json!({}));
    assert_eq!(fixture.received("networkChanged")[0]["networkID"], "wired/two");
    kill(live["childPID"].as_u64().unwrap());
    let next = fixture.until("入口恢复", |now| now["state"] == "listening" && now["runID"] != live["runID"]).await;
    assert_eq!(fixture.received("configure")[1]["networkID"], "wired/two");
    assert_eq!(fixture.act("networkChanged", &next, None).await, json!({}));
    assert!(fixture.received("networkChanged")[1].get("networkID").is_none());
    // 退避期间没有入口，停止只需等线路结束。
    kill(next["childPID"].as_u64().unwrap());
    let waiting = fixture.until("退避", |now| now["state"] == "backoff").await;
    assert_eq!(fixture.stop(&waiting).await.unwrap()["state"], "absent");
    assert_eq!(fixture.workers().len(), 2);
    fixture.finish().await;
}
