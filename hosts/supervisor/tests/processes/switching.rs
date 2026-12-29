//! 运行中更换配置：入口不重启，只有收到生效的回执才更换标识，失败和取消都留在原来的配置上。

use crate::{
    kernel,
    routes::{Helper, events},
    support::{Fixture, alive, eventually, kill, route},
};
use serde_json::{Value, json};
use wataru_base::{Abort, Fault, Result};
use wataru_config::{Configuration, Plan};
use wataru_supervisor::{Command as Control, Setup, command, launch};

/// 一次切换请求。`id` 同时用作配置版本，便于核对回执。
fn switch(fixture: &Fixture, expected: &Value, id: &str, setup: &Setup) -> Control {
    let plan = Plan::new(setup.configuration.clone()).unwrap();
    let apply = json!({
        "requestID": id, "routeID": plan.route_id(), "configRevision": id,
        "configuration": setup.configuration, "components": setup.components,
    });
    fixture.act_on(expected, "apply", "apply", apply)
}

fn with(control: Control, field: &str, value: Value) -> Control {
    let mut control = control;
    control.details["apply"][field] = value;
    control
}

/// 默认出口改为本机直连，保留远端选择。
fn local(mut setup: Setup) -> Setup {
    setup.configuration.selection.direct = true;
    setup
}

/// 只有一条线路、不启动它的配置，行为交给入口替身。
fn to(fixture: &Fixture, id: &str, behave: Value) -> Setup {
    fixture.setup_with(0, behave, json!([route(id)]), "direct")
}

/// 切换前后都不能变的部分。
fn identity(snapshot: &Value) -> Value {
    json!([
        snapshot["supervisorID"],
        snapshot["runID"],
        snapshot["childPID"],
        snapshot["boundPort"],
        snapshot["listeningSince"]
    ])
}

/// 线路池里只剩原来的线路，为别的配置启动过的组件都已退出。组件可能还没有来得及留下记录就被停止。
async fn settled(fixture: &Fixture, helper: &Helper) {
    fixture.until("线路移除", |now| now["outside"] == json!([])).await;
    eventually("组件退出", async || (!helper.runs().into_iter().any(alive)).then_some(())).await;
}

fn owner(snapshot: &Value) -> [&str; 3] {
    ["requestID", "routeID", "configRevision"].map(|field| snapshot[field].as_str().unwrap())
}

pub async fn a_switch_keeps_the_worker_and_is_kept_by_the_next_one() {
    let fixture = Fixture::new();
    let live = fixture.launch().await;
    assert_eq!((&live["generation"], &live["selection"]["routeID"]), (&json!(1), &json!("route-1")));
    let next = to(&fixture, "route-2", json!({}));
    let switched = fixture.send(switch(&fixture, &live, "next", &next)).await.unwrap();
    assert_eq!(identity(&switched), identity(&live), "监听和入口进程都没有换");
    assert_eq!(owner(&switched), ["next", "route-2", "next"]);
    assert_eq!((&switched["generation"], &switched["selection"]["routeID"]), (&json!(2), &json!("route-2")));
    assert_eq!((&live["routeIDs"], &switched["routeIDs"]), (&json!(["route-1"]), &json!(["route-2"])));
    let [prepare] = &fixture.received("prepare")[..] else { panic!("只准备一次") };
    assert_eq!(prepare["configuration"], json!(next.configuration));
    assert_eq!(fixture.received("commit").len(), 1);

    // 换到本机直连：标识为空串，远端选择仍然保留。
    let direct = local(to(&fixture, "route-2", json!({})));
    let switched = fixture.send(switch(&fixture, &switched, "local", &direct)).await.unwrap();
    assert_eq!(owner(&switched), ["local", "", "local"]);
    let selection = &switched["selection"];
    assert_eq!((&selection["direct"], &selection["routeID"]), (&json!(true), &json!("route-2")));
    assert_eq!(switched["routeIDs"], json!([]), "本机直连不使用保留的线路");

    // 入口异常退出后，以最后确认的配置恢复，不回到启动时的配置。
    kill(live["childPID"].as_u64().unwrap());
    let back = fixture.until("恢复", |now| now["state"] == "listening" && now["runID"] != live["runID"]).await;
    assert_eq!(owner(&back), ["local", "", "local"]);
    assert_eq!(back["generation"], 1, "新的入口重新计数");
    assert_eq!(fixture.received("configure")[1]["configuration"], json!(direct.configuration));
    fixture.stop(&back).await.unwrap();
    fixture.finish().await;
}

/// 没有任何出口也能启动。选了出口才启动它的组件，换回本机后组件随之停止。
pub async fn a_local_start_runs_no_component_until_an_exit_is_chosen() {
    let fixture = Fixture::new();
    let helper = Helper::new(&fixture, json!({}));
    let mut empty = local(fixture.setup(0, json!({})));
    let configuration = json!({"version": 2, "inbound": {"listenPort": 0}, "selection": {"direct": true},
        "policy": empty.configuration.policy});
    empty.configuration = Configuration::parse(configuration).unwrap();
    let live = launch(&kernel(), fixture.start_with(empty.clone()), &Abort::new()).await.unwrap();
    assert_eq!((owner(&live)[1], &live["outside"]), ("", &json!([])));
    assert!(events(&live, "route.state").is_empty());

    let exit =
        Setup { components: helper.components(), ..fixture.setup_with(0, json!({}), json!([helper.route()]), "proxy") };
    let through = fixture.send(switch(&fixture, &live, "exit", &exit)).await.unwrap();
    assert_eq!((identity(&through), owner(&through)[1]), (identity(&live), "uu"));
    let through = fixture.until("会话建立", |now| now["transport"]["session"] == "connected").await;
    let states = &fixture.received("prepare")[0]["states"];
    assert_eq!((&states[0]["id"], &states[0]["line"]), (&json!("uu"), &json!(1)));

    let back = fixture.send(switch(&fixture, &through, "back", &empty)).await.unwrap();
    assert_eq!(identity(&back), identity(&live));
    eventually("组件退出", async || (!alive(helper.runs()[0])).then_some(())).await;
    assert_eq!(helper.runs().len(), 1);
    assert!(fixture.snapshot().await.get("transport").is_none());
    fixture.stop(&back).await.unwrap();
    fixture.finish().await;
}

pub async fn former_components_stay_until_their_connections_end() {
    let fixture = Fixture::new();
    let helper = Helper::new(&fixture, json!({}));
    let first =
        Setup { components: helper.components(), ..fixture.setup_with(0, json!({}), json!([helper.route()]), "proxy") };
    let live = launch(&kernel(), fixture.start_with(first), &Abort::new()).await.unwrap();
    fixture.until("会话建立", |now| now["transport"]["session"] == "connected").await;
    let next = Setup {
        components: helper.components(),
        ..fixture.setup_with(0, json!({"draining": true}), json!([route("plain")]), "proxy")
    };
    let switched = fixture.send(switch(&fixture, &live, "next", &next)).await.unwrap();
    // 旧线路上还有连接，组件继续运行，它的外层地址也仍要排除。
    assert!(alive(helper.runs()[0]));
    assert!(switched.get("transport").is_none(), "所选线路已经不是 UU");
    let release = json!({"replies": [{"type": "released", "line": 1}, {"type": "probeResult", "data": {}}]});
    fixture.send(fixture.act_on(&switched, "probe", "probe", release)).await.unwrap();
    eventually("组件退出", async || (!alive(helper.runs()[0])).then_some(())).await;
    let current = fixture.until("线路移除", |now| now["outside"] == json!(["192.0.2.1"])).await;
    assert_eq!(identity(&current), identity(&live));
    fixture.stop(&current).await.unwrap();
    fixture.finish().await;
}

pub async fn a_refused_switch_changes_nothing() {
    let fixture = Fixture::new();
    let helper = Helper::new(&fixture, json!({}));
    let live = fixture.launch().await;
    let refusal = json!({"code": "ERR_TUNNEL_AUTH", "message": "客户端凭据认证失败", "routeID": "uu"});
    let behave = json!({"switch": refusal});
    let broken =
        Setup { components: helper.components(), ..fixture.setup_with(0, behave, json!([helper.route()]), "proxy") };
    let refused = fixture.send(switch(&fixture, &live, "next", &broken)).await.unwrap_err();
    assert_eq!((refused.code(), refused.unknown), ("ERR_TUNNEL_AUTH", false));
    // 只为候选配置启动的组件随之停止，原来的配置照常使用，也能再次切换。
    settled(&fixture, &helper).await;
    let current = fixture.snapshot().await;
    assert_eq!((identity(&current), owner(&current)), (identity(&live), owner(&live)));
    assert_eq!((&current["generation"], current.get("switching")), (&json!(1), None));
    assert!(fixture.received("commit").is_empty());

    // 只能重新监听的变化不会尝试热切换。
    let mut moved = to(&fixture, "route-1", json!({}));
    moved.configuration.inbound.listen_port = 1;
    let restart = fixture.send(switch(&fixture, &live, "port", &moved)).await.unwrap_err();
    assert_eq!(restart.code(), "ERR_RESTART_REQUIRED");
    // 标识与配置不符、内容无法识别时同样什么都不做。
    let next = to(&fixture, "route-2", json!({}));
    let lying = with(switch(&fixture, &live, "lie", &next), "routeID", "route-1".into());
    assert_eq!(fixture.send(lying).await.unwrap_err().code(), "ERR_CONFIG");
    let old = with(switch(&fixture, &live, "old", &next), "configuration", json!({"version": 1}));
    assert_eq!(fixture.send(old).await.unwrap_err().code(), "ERR_CONFIG_VERSION");
    assert_eq!(fixture.received("prepare").len(), 1);

    // 名称的变化不影响运行，只更换标识。
    let mut renamed = to(&fixture, "route-1", json!({}));
    renamed.configuration.endpoints[0].name = "书房".into();
    let adopted = fixture.send(switch(&fixture, &live, "renamed", &renamed)).await.unwrap();
    assert_eq!((owner(&adopted), &adopted["generation"]), (["renamed", "route-1", "renamed"], &json!(1)));
    assert_eq!(fixture.received("prepare").len(), 1);
    fixture.stop(&adopted).await.unwrap();
    fixture.finish().await;
}

pub async fn the_latest_of_several_switches_wins() {
    let fixture = Fixture::new();
    let live = fixture.launch().await;
    let slow = to(&fixture, "route-2", json!({"switch": "hold"}));
    let last = to(&fixture, "route-3", json!({}));
    let first = fixture.send(switch(&fixture, &live, "slow", &slow));
    let second = async {
        let pending = fixture.until("正在切换", |now| now.get("switching").is_some()).await;
        assert_eq!(pending["switching"], json!({"requestID": "slow", "routeID": "route-2"}));
        // 还没有生效，标识仍是原来的，后来的请求针对的也是它。
        assert_eq!(owner(&pending), owner(&live));
        fixture.send(switch(&fixture, &pending, "last", &last)).await
    };
    let (first, second) = tokio::join!(first, second);
    let superseded = first.unwrap_err();
    assert_eq!((superseded.code(), superseded.unknown), ("ERR_SUPERSEDED", false));
    let second = second.unwrap();
    assert_eq!(owner(&second), ["last", "route-3", "last"]);
    assert_eq!((&second["generation"], second.get("switching")), (&json!(2), None));
    let prepared = fixture.received("prepare");
    assert_eq!(fixture.received("cancel")[0]["id"], prepared[0]["id"]);
    assert_eq!(fixture.received("commit")[0]["id"], prepared[1]["id"], "迟到的一次不会生效");
    fixture.stop(&second).await.unwrap();
    fixture.finish().await;
}

pub async fn a_caller_that_leaves_withdraws_its_switch() {
    let fixture = Fixture::new();
    let live = fixture.launch().await;
    let slow = to(&fixture, "route-2", json!({"switch": "hold"}));
    let (kernel, signal) = (kernel(), Abort::new());
    let leave = async {
        eventually("准备开始", async || fixture.received("prepare").pop()).await;
        signal.abort(Fault::aborted("离开"));
        eventually("撤销", async || fixture.received("cancel").pop()).await;
    };
    let (left, ()) = tokio::join!(command(&kernel, switch(&fixture, &live, "slow", &slow), &signal, |_| {}), leave);
    assert_eq!(left.unwrap_err().code(), "ABORT_ERR");
    let current = fixture.until("恢复", |now| now.get("switching").is_none()).await;
    assert_eq!((identity(&current), owner(&current)), (identity(&live), owner(&live)));

    // 超过期限仍没有准备好，可以确定没有生效。期间按时报告仍在进行，调用方不会误以为失去联系。
    let mut pulses = 0;
    let limited = with(switch(&fixture, &live, "late", &slow), "limitMs", 1.into());
    let late = command(&kernel, limited, &Abort::new(), |_| pulses += 1).await.unwrap_err();
    assert_eq!((late.code(), late.unknown), ("ETIMEDOUT", false));
    assert!(pulses > 0);
    assert_eq!(owner(&fixture.snapshot().await), owner(&live));
    fixture.stop(&live).await.unwrap();
    fixture.finish().await;
}

/// 回执没有送到之前入口就退出：结果未知，实际恢复的是原来的配置，调用方重新查询即可得知。
pub async fn a_worker_lost_while_committing_restarts_with_the_old_configuration() {
    let fixture = Fixture::new();
    let live = fixture.launch().await;
    let crash = to(&fixture, "route-2", json!({"switch": "crash"}));
    let lost = fixture.send(switch(&fixture, &live, "crash", &crash)).await.unwrap_err();
    assert_eq!((lost.code(), lost.unknown), ("ERR_WORKER_EXIT", true));
    let back = fixture.until("恢复", |now| now["state"] == "listening").await;
    assert_ne!(back["runID"], live["runID"]);
    assert_eq!((owner(&back), &back["selection"]["routeID"]), (owner(&live), &json!("route-1")));
    let configured = fixture.received("configure");
    assert_eq!(configured[1]["configuration"], configured[0]["configuration"]);
    fixture.stop(&back).await.unwrap();
    fixture.finish().await;
}

pub async fn requests_for_another_generation_are_refused() {
    let fixture = Fixture::new();
    let live = fixture.launch().await;
    let next = to(&fixture, "route-2", json!({}));
    let switched = fixture.send(switch(&fixture, &live, "next", &next)).await.unwrap();
    // 依据旧快照发出的切换、停止和检查都不能作用于新的选择。
    let late = to(&fixture, "route-3", json!({}));
    assert_eq!(fixture.send(switch(&fixture, &live, "late", &late)).await.unwrap_err().code(), "ERR_CONFLICT");
    assert_eq!(fixture.stop(&live).await.unwrap_err().code(), "ERR_CONFLICT");
    let current = fixture.snapshot().await;
    assert_eq!((owner(&current), &current["generation"]), (owner(&switched), &json!(2)));
    fixture.stop(&current).await.unwrap();
    let gone: Result<Value> = fixture.send(switch(&fixture, &current, "gone", &late)).await;
    assert_eq!(gone.unwrap_err().code(), "ERR_CONFLICT");
    fixture.finish().await;
}

/// 同一个 UU 登录不能同时连接两台设备。不抢占，也不悄悄换成别的线路。
pub async fn a_uu_login_in_use_needs_a_restart() {
    let fixture = Fixture::new();
    let helper = Helper::new(&fixture, json!({}));
    let setup =
        |routes: Value| Setup { components: helper.components(), ..fixture.setup_with(0, json!({}), routes, "proxy") };
    let live = launch(&kernel(), fixture.start_with(setup(json!([helper.route()]))), &Abort::new()).await.unwrap();
    fixture.until("会话建立", |now| now["transport"]["session"] == "connected").await;
    let mut other = helper.route();
    (other["id"], other["uu"]["deviceID"]) = ("other".into(), "mac".into());
    let next = setup(json!([route("plain"), other]));
    let compared = fixture.send(with(switch(&fixture, &live, "compare", &next), "compare", true.into())).await;
    assert_eq!(compared.unwrap(), json!({"change": "restart", "reasons": ["uu"]}));
    let refused = fixture.send(switch(&fixture, &live, "next", &next)).await.unwrap_err();
    assert_eq!(refused.code(), "ERR_RESTART_REQUIRED");
    assert!(refused.to_string().contains("UU"), "{refused}");
    let current = fixture.snapshot().await;
    assert_eq!((owner(&current), &current["transport"]["session"]), (owner(&live), &json!("connected")));
    assert_eq!(helper.runs().len(), 1);
    fixture.stop(&live).await.unwrap();
    fixture.finish().await;
}

pub async fn a_line_is_checked_without_being_chosen() {
    let fixture = Fixture::new();
    let helper = Helper::new(&fixture, json!({}));
    let live = fixture.launch().await;
    let configuration =
        fixture.setup_with(0, json!({}), json!([route("route-1"), helper.route()]), "direct").configuration;
    let check = json!({"routeID": "uu", "configuration": configuration, "components": helper.components()});
    let checked = fixture.send(fixture.act_on(&live, "checkRoute", "check", check.clone())).await.unwrap();
    assert_eq!(checked, json!({"id": "uu", "healthy": true}));
    let sent = &fixture.received("check")[0]["configuration"];
    assert_eq!((&sent["selection"]["routeID"], &sent["selection"]["policy"]), (&json!("uu"), &json!("locked")));
    // 只为检查启动的组件用完即停，选择没有改变。
    settled(&fixture, &helper).await;
    let current = fixture.snapshot().await;
    assert_eq!((identity(&current), owner(&current)), (identity(&live), owner(&live)));
    let mut missing = check;
    missing["routeID"] = "gone".into();
    let refused = fixture.send(fixture.act_on(&live, "checkRoute", "check", missing)).await.unwrap_err();
    assert_eq!(refused.code(), "ERR_CONFIG");
    fixture.stop(&live).await.unwrap();
    fixture.finish().await;
}

pub async fn only_the_costs_are_compared() {
    let fixture = Fixture::new();
    let live = fixture.launch().await;
    let compare = async |setup: &Setup, reload: bool| {
        let control = with(switch(&fixture, &live, "compare", setup), "compare", true.into());
        fixture.send(with(control, "reload", reload.into())).await.unwrap()
    };
    let same = to(&fixture, "route-1", json!({}));
    let mut moved = to(&fixture, "route-1", json!({}));
    moved.configuration.inbound.listen_host = "::1".into();
    for (setup, reload, change, reasons) in [
        (&same, false, "none", json!([])),
        // 身份文件的内容变了而路径没变时，由控制台要求重新读取。
        (&same, true, "live", json!([])),
        (&to(&fixture, "route-2", json!({})), false, "live", json!([])),
        (&moved, false, "restart", json!(["listenHost"])),
    ] {
        assert_eq!(compare(setup, reload).await, json!({"change": change, "reasons": reasons}));
    }
    assert!(fixture.received("prepare").is_empty());
    let reloaded = with(switch(&fixture, &live, "reload", &same), "reload", true.into());
    let reloaded = fixture.send(reloaded).await.unwrap();
    assert_eq!((&fixture.received("prepare")[0]["reload"], &reloaded["generation"]), (&json!(true), &json!(2)));
    fixture.stop(&reloaded).await.unwrap();
    fixture.finish().await;
}
