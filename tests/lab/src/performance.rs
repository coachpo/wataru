//! 建链延迟、小消息往返和四条流并发的吞吐，同时记录两个产品进程的资源。

use serde_json::json;
use std::time::{Duration, Instant};
use wataru_lab::{
    app::{App, Proxy},
    pattern,
    role::{Core, Role},
    route::{Limits, Model, Route},
    soon,
    stats::{Resources, established_to, latency, sockets_drained},
    target::Tcp,
    until,
};

const BLOCK: usize = 128 * 1024;
const ROUNDS: usize = 256;

pub async fn run(policy: bool) {
    let rules = "tests/network/performance-policy.json";
    let args = if policy { vec!["--policy-file".to_owned(), rules.to_owned()] } else { Vec::new() };
    for model in Model::ALL {
        crate::experiment("performance", 120, measure(model, &args, policy)).await;
    }
}

async fn measure(model: Model, args: &[String], policy: bool) {
    let limits = Limits {
        connect: Duration::from_secs(15),
        heartbeat: Duration::from_secs(90),
        stall: Duration::from_secs(300),
        connections: 64,
    };
    let route = Route::start(Core::from_env(), model, limits, args).await;
    let echo = Tcp::echo().await;
    let entry = route.proxy();
    let small = pattern(64, 1);
    for _ in 0..10 {
        wataru_lab::app::round_trip(entry, Proxy::Socks5, echo.site(), &small).await;
    }
    let before = idle(&route, &echo).await;

    let mut connecting = Vec::new();
    for _ in 0..50 {
        let start = Instant::now();
        let mut app = App::open(entry, Proxy::Socks5, echo.site()).await.expect("建立隧道");
        connecting.push(start.elapsed());
        app.exchange(&small).await.expect("往返");
        app.finish().await;
    }

    // 排除上一批短连接尚未完全释放造成的误计。入口和出口同在一个网络空间，直连也能收到回声。
    idle(&route, &echo).await;
    let mut apps = Vec::new();
    for proxy in [Proxy::Socks5, Proxy::Connect, Proxy::Socks5, Proxy::Connect] {
        apps.push(App::open(entry, proxy, echo.site()).await.expect("建立隧道"));
    }
    until("目标接入全部并发流", Duration::from_secs(5), || echo.open() == apps.len()).await;
    verify_path(&route, &echo, apps.len());
    let mut echoes = Vec::new();
    for _ in 0..200 {
        let start = Instant::now();
        apps[0].exchange(&small).await.expect("往返");
        echoes.push(start.elapsed());
    }

    // 每条流内容不同，每轮改写序号，逐字节核对后才计入。只计单向的应用字节。
    let bytes = apps.len() * ROUNDS * BLOCK;
    let mut samples = Vec::new();
    for run in 0..3u32 {
        let roles = resources(&route);
        let start = Instant::now();
        let mut streams = Vec::new();
        for (index, mut app) in apps.drain(..).enumerate() {
            streams.push(tokio::spawn(async move {
                let mut block = pattern(BLOCK, index as u64 + 1);
                for round in 0..ROUNDS as u32 {
                    block[..4].copy_from_slice(&(run * ROUNDS as u32 + round).to_be_bytes());
                    app.exchange(&block).await.expect("往返");
                }
                app
            }));
        }
        for stream in streams {
            apps.push(stream.await.expect("并发流"));
        }
        let elapsed = start.elapsed();
        let used = resources(&route);
        verify_path(&route, &echo, apps.len());
        samples.push(json!({
            "bytes": bytes, "elapsedMs": elapsed.as_millis() as u64,
            "mbit": (bytes as f64 * 8.0 / elapsed.as_secs_f64() / 1e6).round(),
            "client": used[0].since(&roles[0]).json(), "exit": used[1].since(&roles[1]).json(),
        }));
    }
    for app in apps {
        app.finish().await;
    }
    let after = idle(&route, &echo).await;
    for (role, (before, after)) in ["入口", "出口"].iter().zip(before.iter().zip(&after)) {
        assert_eq!(before.descriptors, after.descriptors, "{role}的描述符没有回到基线");
    }
    let report = |roles: &[Resources; 2]| json!({"client": roles[0].json(), "exit": roles[1].json()});
    println!(
        "{}",
        json!({
            "model": model.name(), "policy": policy, "connectUs": latency(&mut connecting),
            "echoUs": latency(&mut echoes), "before": report(&before), "samples": samples, "after": report(&after),
        })
    );
    soon(route.stop()).await;
}

fn verify_path(route: &Route, echo: &Tcp, flows: usize) {
    for (index, hop) in route.hops.iter().enumerate() {
        assert_eq!(hop.connections(), flows, "并发流未全部经过转发段 {index}");
    }
    assert_eq!(echo.open(), flows, "目标上的并发连接数不符");
    assert_eq!(established_to(route.exit.pid(), echo.port), flows, "并发流未全部由出口拨号");
}

fn resources(route: &Route) -> [Resources; 2] {
    [&route.client, &route.exit].map(Role::resources)
}

/// 目标、转发段和两个进程分别释放连接，全部回到空闲后再取样。
async fn idle(route: &Route, echo: &Tcp) -> [Resources; 2] {
    route.drained().await;
    until("连接全部释放", Duration::from_secs(5), || {
        echo.open() == 0
            && route.connections() == 0
            && [&route.client, &route.exit].iter().all(|role| sockets_drained(role.pid()))
    })
    .await;
    resources(route)
}
