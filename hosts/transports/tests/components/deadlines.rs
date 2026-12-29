//! 各种期限。时钟暂停，由用例推动。

use crate::stage::{Frozen, Run, Stage, cloudflare_route, freeze, guard, is_alive, settle, soon, state, uu_route};
use serde_json::{Value, json};
use std::{pin::pin, time::Duration};
use tokio::time::{Instant, advance};
use wataru_base::{Abort, Fault};
use wataru_config::{RouteState, RouteStatus};
use wataru_transports::{
    Carrier, Line, Report, cloudflare,
    uu::{self, Command},
};

const fn ms(count: u64) -> Duration {
    Duration::from_millis(count)
}

fn access(line: Line) -> cloudflare::Access {
    let Carrier::Cloudflare(access) = line.carrier else { panic!("不是 Cloudflare 线路") };
    access
}

fn code(status: &RouteStatus) -> &str {
    status.code.as_deref().unwrap_or_default()
}

/// 停在期限之前，期限从此刻已经发生的事算起。
async fn approach(limit: u64) {
    settle().await;
    advance(ms(limit - 1)).await;
    settle().await;
}

/// 越过期限。定时器按毫秒向上取整，多推进一毫秒才必定触发。
async fn pass() {
    advance(ms(2)).await;
}

#[tokio::test(start_paused = true)]
async fn an_overdue_command_blames_the_service_unless_it_stays_on_this_machine() {
    let stage = Stage::new();
    let silent = stage.script("silent", "exec sleep 60");
    for (command, limit, code, message) in [
        (Command::Login, 305, "ERR_UU_LOGIN_TIMEOUT", "内置 UU 组件没有按时应答"),
        (Command::Devices, 18, "ERR_UU_SERVICE_UNREACHABLE", "内置 UU 组件没有按时应答"),
        (Command::Logout, 5, "ERR_UU_HELPER", "内置 UU 组件没有应答"),
        (Command::Status, 5, "ERR_UU_HELPER", "内置 UU 组件没有应答"),
    ] {
        let started = Instant::now();
        let fault = uu::run(&silent, "/state", command, &Abort::new(), |_| {}).await.unwrap_err();
        assert_eq!((fault.code(), fault.to_string().as_str()), (code, message));
        assert_eq!(started.elapsed(), Duration::from_secs(limit));
    }
    let started = Instant::now();
    assert_eq!(uu::check(&silent, "/state").await.unwrap_err().code(), "ERR_UU_HELPER");
    assert_eq!(started.elapsed(), Duration::from_secs(5));
}

#[tokio::test]
async fn a_version_query_that_hangs_is_ended() {
    let stage = Stage::new();
    let component = stage.fake("cloudflared", "");
    let route = access(cloudflare_route("cf", &component.path, "/state"));
    let _clock = Frozen::new();
    let script = async {
        let mut puppet = component.started().await;
        assert_eq!(puppet.args(), ["--version"]);
        let env = [("HOME", "/state"), ("LANG", "en_US.UTF-8"), ("PATH", "/usr/bin:/bin")];
        assert!(puppet.env().iter().map(|(name, value)| (name.as_str(), value.as_str())).eq(env));
        approach(5_000).await;
        puppet.assert_running().await;
        pass().await;
        puppet.ended().await;
    };
    let (result, ()) = tokio::join!(cloudflare::check(&route), script);
    assert_eq!(result.unwrap_err().code(), "ERR_CLOUDFLARE_HELPER");
}

#[tokio::test]
async fn dropping_a_cancelled_version_check_releases_a_hung_uu_component() {
    let stage = Stage::new();
    let (component, dir) = (stage.fake("uu-client", ""), stage.path("UU"));
    let signal = Abort::new();
    let cancel = async {
        let puppet = component.started().await;
        assert_eq!(puppet.args(), ["--json", "--state-dir", &dir, "version"]);
        signal.abort(Fault::aborted("取消预检"));
        puppet
    };
    let (result, puppet) = tokio::join!(signal.attempt(uu::check(&component.path, &dir)), cancel);
    assert_eq!(result.unwrap_err().code(), "ABORT_ERR");
    let pid = puppet.pid();
    puppet.ended().await;
    soon(async {
        while is_alive(pid) {
            tokio::time::sleep(ms(5)).await;
        }
    })
    .await;
}

#[tokio::test]
async fn a_component_that_ignores_cancellation_is_killed_after_two_seconds() {
    let stage = Stage::new();
    let (component, dir) = (stage.fake("uu-client", ""), stage.path("state"));
    let signal = Abort::new();
    let _clock = Frozen::new();
    let script = async {
        let mut puppet = component.started().await;
        signal.abort(Fault::aborted("用户离开"));
        assert_eq!(puppet.heard().await, None);
        approach(2_000).await;
        puppet.assert_running().await;
        pass().await;
        let pid = puppet.pid();
        puppet.ended().await;
        pid
    };
    let (result, pid) = tokio::join!(uu::run(&component.path, &dir, Command::Login, &signal, |_| {}), script);
    assert_eq!(result.unwrap_err().code(), "ABORT_ERR");
    assert!(!is_alive(pid));
}

#[tokio::test]
async fn an_access_login_nobody_completes_is_ended() {
    let stage = Stage::new();
    let component = stage.cloudflared("cloudflared", "");
    let route = access(cloudflare_route("cf", &component.path, &stage.path("Access")));
    let (guard, signal) = (guard(), Abort::new());
    let _clock = Frozen::new();
    let script = async {
        let mut puppet = component.started().await;
        approach(305_000).await;
        puppet.assert_running().await;
        pass().await;
        puppet.ended().await;
    };
    let (result, ()) = tokio::join!(cloudflare::login(&guard, &route, &signal), script);
    let fault = result.unwrap_err();
    assert_eq!(fault.code(), "ERR_CLOUDFLARE_LOGIN_TIMEOUT");
    assert_eq!(fault.to_string(), "Cloudflare Access 登录超时，请重试。");
}

#[tokio::test]
async fn unconfirmed_access_cleanup_is_never_a_cancellation_or_a_login_timeout() {
    let stage = Stage::new();
    let guard = stage.fake("guard", "");
    let route = access(cloudflare_route("cf", "/bin/false", &stage.path("Access")));
    let _clock = Frozen::new();
    for (reason, cleanup) in
        [("cancel", true), ("timeout", true), ("exit", true), ("cancel", false), ("timeout", false)]
    {
        let (program, signal) = (guard.program(), Abort::new());
        let script = async {
            let mut puppet = guard.started().await;
            match reason {
                "cancel" => signal.abort(Fault::aborted("用户离开")),
                "timeout" => advance(ms(305_001)).await,
                _ => {}
            }
            if reason != "exit" {
                assert_eq!(puppet.heard().await.as_deref(), Some("\"stop\""));
            }
            if cleanup {
                puppet.print(json!({"done": "ERR_CLOUDFLARE_CLEANUP"})).await;
            }
            puppet.exit(1).await;
        };
        let (result, ()) = tokio::join!(cloudflare::login(&program, &route, &signal), script);
        let fault = result.unwrap_err();
        let expected = if cleanup { "ERR_CLOUDFLARE_CLEANUP" } else { "ERR_CLOUDFLARE_HELPER" };
        assert_eq!((fault.code(), fault.unknown), (expected, true), "{reason}");
    }
}

#[tokio::test]
async fn the_final_access_reply_beats_the_deadline_even_while_the_guard_is_exiting() {
    let stage = Stage::new();
    let guard = stage.fake("guard", "");
    let route = access(cloudflare_route("cf", "/bin/false", &stage.path("Access")));
    let (program, signal) = (guard.program(), Abort::new());
    let _clock = Frozen::new();
    let mut login = pin!(cloudflare::login(&program, &route, &signal));
    let mut puppet = tokio::select! {
        result = &mut login => panic!("守卫尚未启动: {result:?}"),
        puppet = guard.started() => puppet,
    };
    // 暂停轮询登录，直到终态与期限同时就绪。守卫尚未退出，仍须等它回收。
    puppet.print(json!({"done": null})).await;
    settle().await;
    advance(ms(305_001)).await;
    tokio::select! {
        biased;
        result = &mut login => panic!("守卫尚未退出: {result:?}"),
        () = std::future::ready(()) => {}
    }
    let pid = puppet.pid();
    puppet.exit(0).await;
    login.await.unwrap();
    assert!(!is_alive(pid));
}

#[tokio::test]
async fn a_component_without_an_endpoint_is_replaced_after_fifteen_seconds() {
    let stage = Stage::new();
    // 收到 SIGTERM 时先报告标准输入已关闭，再由用例决定退出。
    let (cloudflared, uu) = (stage.cloudflared("cloudflared", ""), stage.fake("uu-client", "trap '' TERM"));
    let routes = vec![
        cloudflare_route("cf", &cloudflared.path, &stage.path("Access")),
        uu_route("uu", &uu.path, &stage.path("UU")),
    ];
    let _clock = Frozen::new();
    let mut run = Run::new(routes, guard());
    let (mut tunnel, mut client) = tokio::join!(cloudflared.started(), uu.started());
    // 有提示不等于有端点。
    tunnel.warn("ERR failed to connect to origin").await;
    run.until(|states| code(&states[0]) == "ERR_CLOUDFLARE_CONNECT").await;
    approach(15_000).await;
    tunnel.assert_running().await;
    client.assert_running().await;
    assert!(run.pool.snapshot().iter().all(|status| status.state == RouteState::Starting));
    pass().await;
    tunnel.ended().await;
    assert_eq!(client.heard().await, None);
    // 已要求退出的组件迟到的端点不再采用。
    client.print(state(4000, 0, json!({}))).await;
    client.exit(0).await;
    let states = run.until(|states| states.iter().all(|status| status.state == RouteState::Backoff)).await;
    assert_eq!(states.iter().map(code).collect::<Vec<_>>(), ["ERR_CLOUDFLARE_LISTENER", "ERR_UU_HELPER"]);

    advance(ms(1_001)).await;
    let (mut tunnel, mut client) = tokio::join!(cloudflared.started(), uu.started());
    tunnel.listen().await;
    client.print(state(4000, 0, json!({}))).await;
    run.until(|states| states.iter().all(|status| status.state == RouteState::Ready)).await;
    // 给出端点之后不再受启动期限约束。停止请求会先于采样请求送达，两者都应答就说明没有要求它们停止。
    approach(60_000).await;
    let (states, ()) = tokio::join!(run.pool.refresh_outside(), async {
        assert_eq!(client.heard().await.as_deref(), Some(""));
        client.print(state(4000, 1, json!({"outside": ["192.0.2.1"]}))).await;
    });
    assert!(states.iter().all(|status| status.state == RouteState::Ready && status.component_generation == 2));
    assert_eq!((&states[0].outside, &states[1].outside), (&vec!["cf.example.test".into()], &vec!["192.0.2.1".into()]));
    tunnel.assert_running().await;
}

#[tokio::test]
async fn a_uu_component_that_does_not_stop_is_killed() {
    let stage = Stage::new();
    let uu = stage.fake("uu-client", "trap '' TERM");
    let _clock = Frozen::new();
    let mut run = Run::new(vec![uu_route("uu", &uu.path, &stage.path("UU"))], guard());
    let mut client = uu.started().await;
    client.print(state(4000, 0, json!({}))).await;
    run.until(|states| states[0].state == RouteState::Ready).await;
    let pool = run.pool.clone();
    let stop = tokio::spawn(async move { pool.stop().await });
    assert_eq!(client.heard().await, None);
    approach(4_500).await;
    client.assert_running().await;
    assert!(!stop.is_finished());
    let pid = client.pid();
    pass().await;
    client.ended().await;
    stop.await.unwrap().unwrap();
    assert!(!is_alive(pid));
}

#[tokio::test]
async fn a_frozen_guard_cannot_hold_up_the_stop() {
    let stage = Stage::new();
    let cloudflared = stage.cloudflared("cloudflared", "");
    let clock = Frozen::new();
    let mut run = Run::new(vec![cloudflare_route("cf", &cloudflared.path, &stage.path("Access"))], guard());
    let mut tunnel = cloudflared.started().await;
    tunnel.listen().await;
    run.until(|states| states[0].state == RouteState::Ready).await;
    let processes = [tunnel.pid(), tunnel.parent()];
    let _stopped = freeze(processes[1]);
    let pool = run.pool.clone();
    let stop = tokio::spawn(async move { pool.stop().await });
    approach(4_500).await;
    tunnel.assert_running().await;
    assert!(!stop.is_finished());
    pass().await;
    tunnel.ended().await;
    // 等系统回收整组需要真实的时间。
    clock.thaw();
    stop.await.unwrap().unwrap();
    assert!(!processes.into_iter().any(is_alive));
}

#[tokio::test]
async fn a_frozen_guard_cannot_hold_up_a_cancelled_login() {
    let stage = Stage::new();
    let component = stage.cloudflared("cloudflared", "");
    let route = access(cloudflare_route("cf", &component.path, &stage.path("Access")));
    let (guard, signal) = (guard(), Abort::new());
    let clock = Frozen::new();
    let script = async {
        let mut puppet = component.started().await;
        let processes = [puppet.pid(), puppet.parent()];
        let _stopped = freeze(processes[1]);
        signal.abort(Fault::aborted("用户离开"));
        approach(4_500).await;
        puppet.assert_running().await;
        pass().await;
        puppet.ended().await;
        clock.thaw();
        processes
    };
    let (result, processes) = tokio::join!(cloudflare::login(&guard, &route, &signal), script);
    assert_eq!(result.unwrap_err().code(), "ABORT_ERR");
    assert!(!processes.into_iter().any(is_alive));
}

#[tokio::test]
async fn quick_exits_double_the_delay_until_a_component_survives() {
    let stage = Stage::new();
    let uu = stage.fake("uu-client", "");
    let _clock = Frozen::new();
    let mut run = Run::new(vec![uu_route("uu", &uu.path, &stage.path("UU"))], guard());
    for (lived, delay) in [(0, 1_000), (0, 2_000), (9_990, 4_000), (10_000, 1_000), (0, 2_000)] {
        let client = uu.started().await;
        advance(ms(lived)).await;
        client.exit(1).await;
        run.until(|states| states[0].state == RouteState::Backoff).await;
        approach(delay).await;
        assert_eq!(run.pool.snapshot()[0].state, RouteState::Backoff, "提前重启");
        pass().await;
        run.until(|states| states[0].state == RouteState::Starting).await;
    }
    uu.started().await;
}

#[tokio::test]
async fn an_unanswered_question_does_not_hold_back_the_report() {
    let stage = Stage::new();
    let (guard, uu) = (stage.fake("guard", ""), stage.fake("uu-client", ""));
    let routes =
        vec![uu_route("uu", &uu.path, &stage.path("UU")), cloudflare_route("cf", "/bin/false", &stage.path("Access"))];
    let _clock = Frozen::new();
    let mut run = Run::new(routes, guard.program());
    let (mut client, mut tunnel) = tokio::join!(uu.started(), guard.started());
    client.print(state(4000, 0, json!({}))).await;
    tunnel.print(json!({"port": 57_725})).await;
    tunnel.print(json!({"code": "ERR_CLOUDFLARE_DENIED"})).await;
    run.until(|states| states[0].state == RouteState::Ready && states[1].code.is_some()).await;
    let reset: Report = serde_json::from_value(json!({"stage": "TCP/TLS", "code": "ECONNRESET"})).unwrap();

    // UU 组件没有应答时沿用已有的状态，守卫没有应答时不能用可能过时的提示。
    let pool = &run.pool;
    let (kept, ()) = tokio::join!(pool.explain(Some("uu"), reset.clone()), async {
        assert_eq!(client.heard().await.as_deref(), Some(""));
        advance(ms(1_001)).await;
    });
    assert_eq!(kept, reset);
    let (kept, ()) = tokio::join!(pool.explain(Some("cf"), reset.clone()), async {
        assert_eq!(tunnel.heard().await.as_deref(), Some("{\"sync\":1}"));
        advance(ms(1_001)).await;
    });
    assert_eq!(kept, reset);

    // 迟到的应答不算作下一次的应答。
    let (explained, ()) = tokio::join!(pool.explain(Some("cf"), reset.clone()), async {
        assert_eq!(tunnel.heard().await.as_deref(), Some("{\"sync\":2}"));
        tunnel.print(json!({"sync": 1})).await;
        tunnel.print(json!({"code": "ERR_CLOUDFLARE_CONNECT"})).await;
        tunnel.print(json!({"sync": 2})).await;
    });
    assert_eq!(explained["code"], Value::from("ERR_CLOUDFLARE_CONNECT"));
}
