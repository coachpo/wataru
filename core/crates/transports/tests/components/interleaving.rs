//! 守卫的应答与换代、切网和停止交错的情形，主要是外层地址的采集批次。守卫由木偶扮演，应答的次序完全由
//! 用例决定。

use crate::stage::{Fake, Frozen, Puppet, Run, Stage, cloudflare_route, guard, settle, state, uu_route};
use serde_json::json;
use std::time::Duration;
use tokio::time::advance;
use wataru_base::profile::{RouteState, RouteStatus};
use wataru_transports::Report;

fn outside(states: &[RouteStatus]) -> Vec<Vec<&str>> {
    states.iter().map(|status| status.outside.iter().map(String::as_str).collect()).collect()
}

fn are_ready(states: &[RouteStatus]) -> bool {
    states.iter().all(|status| status.state == RouteState::Ready)
}

/// 守卫收到一次采样请求。
async fn sampled(guard: &mut Puppet, round: u64) {
    assert_eq!(guard.heard().await, Some(json!({"outside": round}).to_string()));
}

/// 两条已就绪的 Cloudflare 线路，各有自己的假守卫。
async fn pair(stage: &Stage) -> (Run, Fake, Puppet, Puppet) {
    let guard = stage.fake("guard", "");
    let access = stage.path("Access");
    let routes = ["first", "second"].map(|id| cloudflare_route(id, "/bin/false", &access)).to_vec();
    let mut run = Run::eager(routes, guard.program());
    let (mut first, mut second) = (guard.started().await, guard.started().await);
    if first.args()[1] == "second.example.test" {
        std::mem::swap(&mut first, &mut second);
    }
    first.print(json!({"port": 57_725})).await;
    second.print(json!({"port": 57_726})).await;
    run.until(are_ready).await;
    (run, guard, first, second)
}

#[tokio::test]
async fn a_silent_guard_releases_the_batch_and_cannot_answer_for_the_next_one() {
    let stage = Stage::new();
    let _clock = Frozen::new();
    let (run, _, mut first, mut second) = pair(&stage).await;
    let limit = Duration::from_secs(3);
    let peer = "127.0.0.1:57725".parse().unwrap();
    let waiting = tokio::time::timeout(limit, run.pool.refresh_for(peer));
    let (pending, ()) = tokio::join!(waiting, async {
        sampled(&mut first, 1).await;
        sampled(&mut second, 1).await;
        advance(Duration::from_millis(2_001)).await;
        settle().await;
        advance(limit).await;
    });
    assert!(pending.expect("失联的守卫不能无限阻塞下一批采样").is_none());
    assert_eq!(outside(&run.pool.snapshot()), [["first.example.test"], ["second.example.test"]]);
    let next = async {
        for guard in [&mut first, &mut second] {
            sampled(guard, 2).await;
            guard.print(json!({"outside": [1, ["192.0.2.99"]]})).await;
            guard.print(json!({"outside": [2, ["192.0.2.1"]]})).await;
        }
    };
    let (current, ()) = tokio::join!(run.pool.refresh_for(peer), next);
    assert_eq!(outside(&current.unwrap()), [["first.example.test", "192.0.2.1"], ["second.example.test", "192.0.2.1"]]);
}

#[tokio::test]
async fn only_the_forwarder_carrying_the_ip_session_requires_a_current_peer() {
    let stage = Stage::new();
    let (run, _, mut first, mut second) = pair(&stage).await;
    let peer = "127.0.0.1:57726".parse().unwrap();
    for (round, sample, ready) in [(1, json!(["192.0.2.1"]), true), (2, json!(null), false), (3, json!([]), false)] {
        let (result, ()) = tokio::join!(run.pool.refresh_for(peer), async {
            sampled(&mut first, round).await;
            sampled(&mut second, round).await;
            first.print(json!({"outside": [round, null]})).await;
            second.print(json!({"outside": [round, sample]})).await;
        });
        assert_eq!(result.is_some(), ready, "核对实际承载会话的第二条线路");
        let expected = if round == 3 { vec!["second.example.test"] } else { vec!["second.example.test", "192.0.2.1"] };
        assert_eq!(outside(&run.pool.snapshot())[1], expected, "失败保留旧值，空集清除旧值");
    }
}

#[tokio::test]
async fn outside_waiters_resume_after_the_latest_network_sample() {
    let stage = Stage::new();
    let (run, _, mut first, mut second) = pair(&stage).await;
    let forwarder = run.pool.refresh_for("127.0.0.1:57725".parse().unwrap());
    let tcp = run.pool.refresh_for("192.0.2.1:1".parse().unwrap());
    tokio::pin!(forwarder, tcp);
    // 登记两种请求，等第一批完成后才让它们恢复。
    tokio::select! {
        biased;
        _ = &mut forwarder => panic!("守卫尚未应答"),
        _ = &mut tcp => panic!("守卫尚未应答"),
        () = std::future::ready(()) => {}
    }
    let mut answer = async |round, address: &str| {
        for guard in [&mut first, &mut second] {
            sampled(guard, round).await;
            guard.print(json!({"outside": [round, [address]]})).await;
        }
    };
    let (old, ()) = tokio::join!(run.pool.refresh_outside(), answer(1, "192.0.2.1"));
    assert_eq!(outside(&old)[0], ["first.example.test", "192.0.2.1"]);
    // 两个请求恢复之前，切网已经启动第二批采集。
    let ((), forwarder, tcp, ()) =
        tokio::join!(biased; run.pool.network_changed(), forwarder, tcp, answer(2, "192.0.2.2"));
    let current = run.pool.snapshot();
    assert_eq!(outside(&current)[0], ["first.example.test", "192.0.2.2"]);
    assert_eq!(forwarder.as_ref(), Some(&current), "不能因新批次尚未完成就拒绝接管");
    assert_eq!(tcp.as_ref(), Some(&current), "其他线路也不能带着旧地址接管");
}

#[tokio::test]
async fn a_new_network_replaces_all_addresses_at_once_and_ignores_late_samples() {
    let stage = Stage::new();
    let (run, _, mut first, mut second) = pair(&stage).await;
    let original = async {
        sampled(&mut first, 1).await;
        sampled(&mut second, 1).await;
        first.print(json!({"outside": [1, ["192.0.2.10", "192.0.2.10"]]})).await;
        second.print(json!({"outside": [1, ["2001:db8::1"]]})).await;
    };
    // 同一网络的并发请求共用一次采集。
    let (original, same, ()) = tokio::join!(run.pool.refresh_outside(), run.pool.refresh_outside(), original);
    assert_eq!(outside(&original), [["first.example.test", "192.0.2.10"], ["second.example.test", "2001:db8::1"]]);
    assert_eq!(same, original);
    assert_eq!(run.pool.snapshot(), original);
    assert!(first.is_quiet().await && second.is_quiet().await);

    // 旧网络的采样返回之前就切换了网络。
    let before = run.history().len();
    let pending = run.pool.refresh_outside();
    let change = async {
        sampled(&mut first, 2).await;
        sampled(&mut second, 2).await;
        let answers = async {
            // 新轮次不等待旧应答。先后送到的旧地址都不能混入新批次。
            for (guard, address) in [(&mut first, "192.0.2.99"), (&mut second, "2001:db8::99")] {
                sampled(guard, 3).await;
                guard.print(json!({"outside": [2, [address]]})).await;
            }
            first.print(json!({"outside": [3, ["192.0.2.11"]]})).await;
            first.print(json!({"outside": [2, ["192.0.2.100"]]})).await;
            first.assert_running().await;
            assert_eq!(run.pool.snapshot(), original, "全部返回之前保留在用的地址");
            assert_eq!(run.history().len(), before);
            // 采样失败的组件保留旧值。
            second.print(json!({"outside": [3, null]})).await;
        };
        tokio::join!(run.pool.network_changed(), answers);
    };
    let (pending, ()) = tokio::join!(pending, change);
    let updated = run.pool.snapshot();
    assert_eq!(outside(&updated), [["first.example.test", "192.0.2.11"], ["second.example.test", "2001:db8::1"]]);
    assert_eq!(pending, updated, "旧网络的请求要等到新网络的结果");
    assert_eq!(run.history()[before..], [updated]);

    // 空集是有效的结果。
    let cleared = async {
        for guard in [&mut first, &mut second] {
            sampled(guard, 4).await;
            guard.print(json!({"outside": [4, []]})).await;
        }
    };
    tokio::join!(run.pool.network_changed(), cleared);
    assert_eq!(outside(&run.pool.snapshot()), [["first.example.test"], ["second.example.test"]]);
}

#[tokio::test]
async fn the_sample_of_a_dead_component_never_reaches_its_successor() {
    let stage = Stage::new();
    let (mut run, guard, mut first, mut second) = pair(&stage).await;
    let pool = run.pool.clone();
    let restart = async {
        sampled(&mut first, 1).await;
        sampled(&mut second, 1).await;
        first.print(json!({"outside": [1, ["192.0.2.10"]]})).await;
        // 守卫没有回报就退出，线路随即换代。
        first.exit(1).await;
        let mut successor = guard.started().await;
        successor.print(json!({"port": 57_727})).await;
        let states = run.until(are_ready).await;
        assert_eq!((states[0].component_generation, states[0].dial_port), (2, Some(57_727)));
        second.print(json!({"outside": [1, ["2001:db8::1"]]})).await;
        successor
    };
    let (states, mut successor) = tokio::join!(pool.refresh_outside(), restart);
    assert_eq!(outside(&states), [vec!["first.example.test"], vec!["second.example.test", "2001:db8::1"]]);
    assert_eq!(pool.snapshot(), states);

    let (states, ()) = tokio::join!(pool.refresh_outside(), async {
        sampled(&mut successor, 2).await;
        successor.print(json!({"outside": [2, ["192.0.2.11"]]})).await;
        sampled(&mut second, 2).await;
        second.print(json!({"outside": [2, null]})).await;
    });
    assert_eq!(outside(&states), [["first.example.test", "192.0.2.11"], ["second.example.test", "2001:db8::1"]]);
    // 没有应答就退出的守卫算作采样失败，不会让整批一直等待。
    let (states, ()) = tokio::join!(pool.refresh_outside(), async {
        sampled(&mut successor, 3).await;
        successor.exit(1).await;
        sampled(&mut second, 3).await;
        second.print(json!({"outside": [3, ["2001:db8::2"]]})).await;
    });
    assert_eq!(outside(&states)[1], ["second.example.test", "2001:db8::2"]);
    // 它用过的地址在退出处理完后作废，不带给下一代。
    let states = run.until(|states| states[0].component_generation == 3).await;
    assert_eq!(outside(&states), [vec!["first.example.test"], vec!["second.example.test", "2001:db8::2"]]);
}

#[tokio::test]
async fn only_the_latest_of_several_network_changes_is_announced() {
    let stage = Stage::new();
    let (run, _, mut first, mut second) = pair(&stage).await;
    tokio::join!(run.pool.refresh_outside(), async {
        for guard in [&mut first, &mut second] {
            sampled(guard, 1).await;
            guard.print(json!({"outside": [1, []]})).await;
        }
    });
    let before = run.history().len();
    tokio::join!(run.pool.network_changed(), run.pool.network_changed(), async {
        for guard in [&mut first, &mut second] {
            for (round, address) in [(2, "192.0.2.1"), (3, "192.0.2.2")] {
                sampled(guard, round).await;
                guard.print(json!({"outside": [round, [address]]})).await;
            }
        }
    });
    let announced = &run.history()[before..];
    assert_eq!(announced.len(), 1);
    assert_eq!(outside(&announced[0]), [["first.example.test", "192.0.2.2"], ["second.example.test", "192.0.2.2"]]);
}

#[tokio::test]
async fn hints_are_not_used_when_the_guard_dies_before_confirming_them() {
    let stage = Stage::new();
    // 时钟不走动，可见守卫退出后不必等到期限。
    let _clock = Frozen::new();
    let (mut run, _, mut first, _second) = pair(&stage).await;
    first.print(json!({"code": "ERR_CLOUDFLARE_DENIED"})).await;
    run.until(|states| states[0].code.is_some()).await;
    let reset: Report = serde_json::from_value(json!({"stage": "TCP/TLS", "code": "ECONNRESET"})).unwrap();
    let death = async {
        assert_eq!(first.heard().await.as_deref(), Some("{\"sync\":1}"));
        first.exit(1).await;
    };
    let (kept, ()) = tokio::join!(run.pool.explain(Some("first"), reset.clone()), death);
    assert_eq!(kept, reset);
}

#[tokio::test]
async fn a_uu_answer_from_the_old_network_cannot_fill_in_for_a_timed_out_sample() {
    late_uu_answer(true).await;
}

#[tokio::test]
async fn a_uu_answer_from_the_old_network_cannot_replace_exclusions_after_the_batch() {
    late_uu_answer(false).await;
}

async fn late_uu_answer(during_batch: bool) {
    let stage = Stage::new();
    let _clock = Frozen::new();
    let uu = stage.fake("uu-client", "");
    let mut run = Run::new(vec![uu_route("uu", &uu.path, &stage.path("UU"))], guard());
    let pool = run.pool.clone();
    let mut client = uu.started().await;
    let session =
        |asked, generation, address: &str| state(4000, asked, json!({"outside": [address], "generation": generation}));
    client.print(session(0, 1, "192.0.2.1")).await;
    run.until(are_ready).await;
    let before = run.history().len();
    let delayed = async |client: &mut Puppet, run: &mut Run| {
        client.print(session(1, 2, "192.0.2.2")).await;
        // 会话仍然更新，但不能把旧网络的地址交给路由。
        run.until(|states| states[0].uu.as_ref().unwrap().generation == 2).await;
    };
    let change = async {
        assert_eq!(client.heard().await.as_deref(), Some(""));
        tokio::join!(pool.network_changed(), async {
            assert_eq!(client.heard().await.as_deref(), Some(""));
            if during_batch {
                delayed(&mut client, &mut run).await;
            }
            advance(Duration::from_millis(1_001)).await;
        });
    };
    let (result, ()) = tokio::join!(pool.refresh_outside(), change);
    if !during_batch {
        delayed(&mut client, &mut run).await;
    }
    assert_eq!(outside(&result), [["192.0.2.1"]]);
    assert_eq!(outside(&pool.snapshot()), [["192.0.2.1"]]);
    for states in &run.history()[before..] {
        assert_eq!(outside(states), [["192.0.2.1"]]);
    }

    // 新网络的答复和之后的实时变化共用同一个 asked。
    for (generation, address) in [(3, "192.0.2.3"), (4, "192.0.2.4")] {
        client.print(session(2, generation, address)).await;
        let updated = run.until(|states| states[0].uu.as_ref().unwrap().generation == generation).await;
        assert_eq!(outside(&updated), [[address]]);
        assert_eq!(run.history().last(), Some(&updated));
    }
}

#[tokio::test]
async fn uu_addresses_follow_the_session_but_wait_for_a_running_batch() {
    let stage = Stage::new();
    let (guard, uu) = (stage.fake("guard", ""), stage.fake("uu-client", ""));
    let routes =
        vec![uu_route("uu", &uu.path, &stage.path("UU")), cloudflare_route("cf", "/bin/false", &stage.path("Access"))];
    let _clock = Frozen::new();
    let mut run = Run::eager(routes, guard.program());
    let (mut client, mut tunnel) = tokio::join!(uu.started(), guard.started());
    // 尚未就绪的组件没有地址，也不会应答，采集不等它们。
    assert_eq!(outside(&run.pool.refresh_outside().await), [vec![], vec!["cf.example.test"]]);
    let session = |asked, address: &str| state(4000, asked, json!({"outside": [address], "generation": asked + 1}));
    client.print(session(0, "192.0.2.1")).await;
    tunnel.print(json!({"port": 57_725})).await;
    let states = run.until(are_ready).await;
    assert_eq!(outside(&states), [["192.0.2.1"], ["cf.example.test"]], "没有采集时立即采用");

    let pool = run.pool.clone();
    let batch = async {
        sampled(&mut tunnel, 2).await;
        assert_eq!(client.heard().await.as_deref(), Some(""));
        client.print(session(1, "192.0.2.2")).await;
        let states = run.until(|states| states[0].uu.as_ref().unwrap().generation == 2).await;
        assert_eq!(outside(&states), [["192.0.2.1"], ["cf.example.test"]], "采集期间保留在用的地址");
        tunnel.print(json!({"outside": [2, ["198.51.100.1"]]})).await;
    };
    let (states, ()) = tokio::join!(pool.refresh_outside(), batch);
    assert_eq!(outside(&states), [vec!["192.0.2.2"], vec!["cf.example.test", "198.51.100.1"]]);

    // UU 已应答，等待其他组件期间切网。新网络的采样失败时不能采用上一批暂存的地址。
    let change = async {
        sampled(&mut tunnel, 3).await;
        assert_eq!(client.heard().await.as_deref(), Some(""));
        client.print(session(2, "192.0.2.99")).await;
        run.until(|states| states[0].uu.as_ref().unwrap().generation == 3).await;
        tokio::join!(pool.network_changed(), async {
            sampled(&mut tunnel, 4).await;
            assert_eq!(client.heard().await.as_deref(), Some(""));
            tunnel.print(json!({"outside": [3, []]})).await;
            tunnel.print(json!({"outside": [4, null]})).await;
            advance(Duration::from_millis(1_001)).await;
        });
    };
    let (unchanged, ()) = tokio::join!(pool.refresh_outside(), change);
    assert_eq!(outside(&unchanged), outside(&states));

    // 采集中途换代，新组件从 asked:0 开始，不能继承旧组件的索取次数或地址。
    let restart = async {
        sampled(&mut tunnel, 5).await;
        assert_eq!(client.heard().await.as_deref(), Some(""));
        client.print(session(4, "192.0.2.100")).await;
        client.exit(1).await;
        let mut successor = uu.started().await;
        successor.print(session(0, "192.0.2.3")).await;
        let states = run.until(|states| states[0].component_generation == 2 && are_ready(states)).await;
        assert!(states[0].outside.is_empty());
        tunnel.print(json!({"outside": [5, []]})).await;
        successor
    };
    let (states, _successor) = tokio::join!(pool.refresh_outside(), restart);
    assert_eq!(outside(&states), [["192.0.2.3"], ["cf.example.test"]]);
}

#[tokio::test]
async fn an_endpoint_that_arrives_after_the_stop_is_never_shown() {
    let stage = Stage::new();
    let guard = stage.fake("guard", "");
    let run = Run::new(vec![cloudflare_route("cf", "/bin/false", &stage.path("Access"))], guard.program());
    let mut tunnel = guard.started().await;
    let (result, ()) = tokio::join!(run.pool.stop(), async {
        assert_eq!(tunnel.heard().await.as_deref(), Some("\"stop\""));
        tunnel.print(json!({"port": 57_725})).await;
        tunnel.assert_running().await;
        assert_eq!(run.pool.snapshot()[0].state, RouteState::Starting);
        tunnel.exit(1).await;
    });
    result.unwrap();
    let states: Vec<_> = run.history().iter().map(|states| states[0].state).collect();
    assert_eq!(states, [RouteState::Starting, RouteState::Stopped]);
}

#[tokio::test]
async fn stopping_releases_a_request_that_is_still_waiting() {
    let stage = Stage::new();
    let (run, _, mut first, second) = pair(&stage).await;
    let stop = async {
        sampled(&mut first, 1).await;
        let stop = async {
            assert_eq!(first.heard().await.as_deref(), Some("\"stop\""));
            first.print(json!({"done": "ERR_CLOUDFLARE_HELPER"})).await;
            first.exit(0).await;
            second.exit(0).await;
        };
        let (result, ()) = tokio::join!(run.pool.stop(), stop);
        result.unwrap();
    };
    let (states, ()) = tokio::join!(run.pool.refresh_outside(), stop);
    assert!(states.iter().all(|status| status.outside.is_empty()));
    let stopped = run.pool.snapshot();
    assert!(stopped.iter().all(|status| status.state == RouteState::Stopped));
    assert_eq!(run.pool.refresh_outside().await, stopped);
}
