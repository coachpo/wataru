//! 换配置时的线路：没有改变的共用组件，不再需要的停止后移除，同一登录目录不抢占。

use crate::stage::{
    Fake, Frozen, Puppet, Run, Stage, cloudflare_route, exchange, guard, is_alive, kill, settle, soon, state,
    tcp_route, uu_route,
};
use serde_json::json;
use std::time::Duration;
use wataru_config::{RouteState, RouteStatus};
use wataru_transports::{Carrier, Line, Occupied};

fn uu_device(id: &str, helper: &str, state_dir: &str, device: &str) -> Line {
    let mut line = uu_route(id, helper, state_dir);
    if let Carrier::Uu(config) = &mut line.carrier {
        config.device_id = device.to_owned();
    }
    line
}

fn numbers(states: &[RouteStatus]) -> Vec<u64> {
    states.iter().map(|status| status.line).collect()
}

async fn online(fake: &Fake) -> Puppet {
    let mut client = fake.started().await;
    client.print(state(4000, 0, json!({}))).await;
    client
}

#[tokio::test]
async fn unchanged_lines_keep_their_component_and_dropped_ones_are_reclaimed() {
    let stage = Stage::new();
    let (cloudflared, uu) = (stage.cloudflared("cloudflared", ""), stage.fake("uu-client", ""));
    let access = cloudflare_route("cf", &cloudflared.path, &stage.path("Access"));
    let client = uu_route("uu", &uu.path, &stage.path("UU"));
    let mut run = Run::new(vec![access.clone(), client.clone()], guard());
    let (mut tunnel, session) = tokio::join!(cloudflared.started(), online(&uu));
    let port = tunnel.listen().await;
    let before = run.until(|states| states.iter().all(|status| status.state == RouteState::Ready)).await;
    assert_eq!(numbers(&before), [1, 2]);

    // 新配置先加入，旧配置还在使用。相同的线路得到相同的编号，不会再启动组件。
    let direct = tcp_route("tcp", 9);
    assert_eq!(run.pool.prepare(vec![direct.clone(), client.clone()], true), Ok(vec![3, 2]));
    assert_eq!(run.pool.prepare(vec![client], true), Ok(vec![2]));
    assert_eq!(run.pool.snapshot()[..2], before);
    assert_eq!(exchange(&before[0], "draining").await.unwrap(), "draining", "旧线路上的连接不受影响");

    let processes = [tunnel.pid(), tunnel.parent()];
    run.pool.retain(|line| line != 1);
    let states = run.until(|states| states.len() == 2).await;
    assert_eq!(numbers(&states), [2, 3]);
    assert!(!processes.into_iter().any(is_alive));
    assert_eq!((states[0].component_generation, states[0].state), (1, RouteState::Ready));
    assert!(is_alive(session.pid()) && cloudflared.is_idle() && uu.is_idle());

    // 又选回来时重新启动，代次继续递增，旧组件的报告不会算到它头上。
    assert_eq!(run.pool.prepare(vec![access], true), Ok(vec![4]));
    let mut tunnel = cloudflared.started().await;
    let fresh = tunnel.listen().await;
    let states = run.until(|states| states[2].state == RouteState::Ready).await;
    assert_eq!((states[2].component_generation, states[2].dial_port), (2, Some(fresh)));
    assert_ne!(fresh, port);
    run.pool.stop().await.unwrap();
}

/// 同名线路换了参数，新旧两个组件在旧连接结束之前并存。
#[tokio::test]
async fn two_versions_of_a_line_are_told_apart() {
    let stage = Stage::new();
    let fakes = [stage.cloudflared("first", ""), stage.cloudflared("second", "")];
    let access = stage.path("Access");
    let [old, new] = fakes.each_ref().map(|fake| cloudflare_route("cf", &fake.path, &access));
    let mut run = Run::new(vec![old], guard());
    let mut first = fakes[0].started().await;
    let old_port = first.listen().await;
    assert_eq!(run.pool.prepare(vec![new], true), Ok(vec![2]));
    let mut second = fakes[1].started().await;
    let new_port = second.listen().await;
    let states = run.until(|states| states.iter().all(|status| status.state == RouteState::Ready)).await;
    let seen: Vec<_> =
        states.iter().map(|status| (status.line, status.component_generation, status.dial_port)).collect();
    assert_eq!(seen, [(1, 1, Some(old_port)), (2, 2, Some(new_port))]);

    let hint = Some("ERR Access denied");
    second.refuse(hint).await;
    assert_eq!(exchange(&states[1], "x").await.unwrap(), "");
    let failure = |generation: u64| {
        let report =
            json!({"stage": "TCP/TLS", "code": "ECONNRESET", "routeID": "cf", "componentGeneration": generation});
        report.as_object().unwrap().clone()
    };
    assert_eq!(run.pool.explain(Some("cf"), failure(2)).await["code"], "ERR_CLOUDFLARE_DENIED");
    assert_eq!(run.pool.explain(Some("cf"), failure(1)).await["code"], "ECONNRESET", "旧线路没有问题");
    // 旧线路的端点建链成功，不能清除新线路的提示。
    run.pool.connected("cf", Some(old_port));
    assert_eq!(run.pool.snapshot()[1].code.as_deref(), Some("ERR_CLOUDFLARE_DENIED"));
    run.pool.connected("cf", Some(new_port));
    assert_eq!(run.pool.snapshot()[1].code, None);
    run.pool.stop().await.unwrap();
}

#[tokio::test]
async fn a_uu_login_in_use_is_never_taken_over() {
    let stage = Stage::new();
    let _clock = Frozen::new();
    let uu = stage.fake("uu-client", "");
    let account = stage.path("UU");
    let device = |id: &str, device: &str| uu_device(id, &uu.path, &format!("{account}/"), device);
    let mut run = Run::new(vec![uu_device("near", &uu.path, &account, "near"), device("spare", "spare")], guard());
    let first = online(&uu).await;
    let before = run.until(|states| states[0].state == RouteState::Ready).await;
    assert_eq!(before[1].code.as_deref(), Some("ERR_UU_ALREADY_RUNNING"));

    let refused = |route: &str| Err(Occupied { route_id: route.into(), holder: "near".into() });
    let lines = vec![tcp_route("tcp", 9), device("far", "far")];
    assert_eq!(run.pool.prepare(lines.clone(), true), refused("far"));
    // 同一份配置里只是换了优先的一条，同样要先让出。
    assert_eq!(run.pool.prepare(vec![device("spare", "spare")], true), refused("spare"));
    assert_eq!(run.pool.snapshot(), before, "不能满足时什么都不改变");
    assert!(uu.is_idle() && is_alive(first.pid()));

    // 用户确认之后旧线路退出，新组件等到登录锁释放才启动。
    run.pool.retain(|_| false);
    assert_eq!(run.pool.prepare(lines, true), Ok(vec![3, 4]));
    settle().await;
    assert!(uu.is_idle(), "旧组件还没有退出");
    let old = first.pid();
    drop(first);
    let second = online(&uu).await;
    assert!(!is_alive(old));
    assert!(second.args().contains(&"far"));
    let states = run.until(|states| states.len() == 2 && states[1].state == RouteState::Ready).await;
    assert_eq!(numbers(&states), [3, 4]);
    run.pool.stop().await.unwrap();
}

#[tokio::test]
async fn a_line_dropped_while_waiting_never_starts_again() {
    let stage = Stage::new();
    let uu = stage.fake("uu-client", "");
    let hour = Duration::from_secs(3_600);
    let lines = vec![uu_route("uu", &uu.path, &stage.path("UU")), tcp_route("tcp", 9)];
    let mut run = Run::with(lines, guard(), |pool| pool.with_delays(hour, hour));
    kill(uu.started().await.pid());
    run.until(|states| states[0].state == RouteState::Backoff).await;
    run.pool.retain(|line| line == 2);
    assert_eq!(numbers(&run.until(|states| states.len() == 1).await), [2]);
    run.pool.network_changed().await;
    assert!(uu.is_idle());

    // 没有组件的线路立即移除；停止之后不再接受新的线路。
    run.pool.retain(|_| false);
    assert!(run.pool.snapshot().is_empty());
    run.pool.stop().await.unwrap();
    assert!(run.pool.prepare(vec![uu_route("uu", &uu.path, &stage.path("UU"))], true).is_ok());
    assert_eq!(run.pool.snapshot()[0].state, RouteState::Stopped);
    assert!(uu.is_idle());
}

/// 纯直连的配置只登记线路，检查时才启动。
#[tokio::test]
async fn registered_lines_wait_for_an_explicit_start() {
    let stage = Stage::new();
    let uu = stage.fake("uu-client", "");
    let pool = wataru_transports::Pool::new(guard(), |_| {});
    let lines = vec![uu_route("uu", &uu.path, &stage.path("UU")), tcp_route("tcp", 9)];
    assert_eq!(pool.prepare(lines.clone(), false), Ok(vec![1, 2]));
    settle().await;
    let states = pool.snapshot();
    assert!(states.iter().all(|status| status.state == RouteState::Stopped && status.outside.is_empty()));
    assert!(uu.is_idle());
    pool.start();
    let _client = online(&uu).await;
    assert_eq!(pool.prepare(lines, true), Ok(vec![1, 2]));
    soon(async {
        while pool.snapshot()[0].state != RouteState::Ready {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert_eq!(pool.snapshot()[1].outside, ["127.0.0.1"]);
    pool.stop().await.unwrap();
}
