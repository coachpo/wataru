//! 长时间传输、连接轮换与故障循环。每分钟核对一次资源，相同工作集必须占用相同的描述符。

use serde_json::json;
use std::time::Duration;
use tokio::time::{Instant, sleep, sleep_until};
use wataru_lab::{
    app::{App, Proxy, post, round_trip},
    pattern,
    role::Core,
    route::{Limits, Model, Route},
    soon,
    target::Tcp,
    until,
};

const MINUTE: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Counts {
    success: u64,
    failures: u64,
    cycles: u64,
    exchanges: u64,
    bytes: u64,
}

struct Soak {
    model: Model,
    route: Route,
    echo: Tcp,
    origin: Tcp,
    counts: Counts,
    started: Instant,
    seed: u64,
}

/// 某个工作集下两个进程的描述符与连接数。
type Footprint = [(usize, usize); 2];

pub async fn run(model: Model, seconds: u64) {
    let limits = Limits {
        connect: Duration::from_secs(15),
        heartbeat: Duration::from_secs(90),
        stall: Duration::from_secs(300),
        connections: 64,
    };
    let mut soak = Soak {
        model,
        route: Route::start(Core::from_env(), model, limits, &[]).await,
        echo: Tcp::echo().await,
        origin: Tcp::http_echo().await,
        counts: Counts::default(),
        started: Instant::now(),
        seed: 0,
    };
    for _ in 0..5 {
        soak.batch().await;
    }
    let empty = soak.sample("warm", 0).await;
    let entry = soak.route.proxy();
    let mut active = App::open(entry, Proxy::Socks5, soak.echo.site()).await.expect("建立隧道");
    let idle = App::open(entry, Proxy::Connect, soak.echo.site()).await.expect("建立隧道");
    let held = soak.sample("open", 2).await;

    let begin = Instant::now();
    let (transfer_end, end) = (begin + Duration::from_millis(seconds * 700), begin + Duration::from_secs(seconds));
    let mut next = begin + MINUTE;
    loop {
        let tick = Instant::now();
        let block = soak.data(128 * 1024);
        let (exchanged, ()) = tokio::join!(active.exchange(&block), soak.batch());
        exchanged.expect("长连接往返");
        soak.counts.exchanges += 1;
        soak.counts.bytes += block.len() as u64;
        if Instant::now() >= next {
            assert_eq!(soak.sample("stream", 2).await, held);
            next += MINUTE;
        }
        sleep_until(tick + Duration::from_millis(800)).await;
        if Instant::now() >= transfer_end {
            break;
        }
    }
    for mut app in [active, idle] {
        let payload = soak.data(512);
        app.exchange(&payload).await.expect("空闲之后仍可用");
        app.finish().await;
        soak.counts.bytes += payload.len() as u64;
        soak.counts.success += 1;
    }
    assert_eq!(soak.sample("idle-reuse", 0).await, empty);

    next = Instant::now() + MINUTE;
    loop {
        let tick = Instant::now();
        soak.interrupt().await;
        if Instant::now() >= next {
            assert_eq!(soak.sample("recovery", 0).await, empty);
            next += MINUTE;
        }
        sleep_until(tick + Duration::from_secs(1)).await;
        if Instant::now() >= end {
            break;
        }
    }
    soak.batch().await;
    assert_eq!(soak.sample("final", 0).await, empty);
    soon(soak.route.stop()).await;
}

impl Soak {
    fn data(&mut self, length: usize) -> Vec<u8> {
        self.seed += 1;
        pattern(length, self.seed)
    }

    /// 三种代理协议各一次完整往返。
    async fn batch(&mut self) {
        let (entry, echo, origin) = (self.route.proxy(), self.echo.site(), self.origin.site());
        let [first, second, third] = [(); 3].map(|()| self.data(16 * 1024));
        let upload = async {
            assert!(post(entry, origin, &third).await.expect("上传") == (200, third.clone()));
        };
        tokio::join!(
            round_trip(entry, Proxy::Socks5, echo, &first),
            round_trip(entry, Proxy::Connect, echo, &second),
            upload
        );
        self.counts.success += 3;
        self.counts.bytes += 3 * 16 * 1024;
    }

    /// 断开一段转发，确认业务失败且不重放，再从原端口恢复。
    async fn interrupt(&mut self) {
        let entry = self.route.proxy();
        let mut broken = App::open(entry, Proxy::Socks5, self.echo.site()).await.expect("建立隧道");
        let hop = usize::try_from(self.counts.cycles).expect("计数") % self.route.hops.len();
        self.route.hops[hop].close().await;
        let error = soon(tokio::io::AsyncReadExt::read_u8(&mut broken.stream)).await.expect_err("中断必须传给应用");
        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset);
        let seen = self.origin.accepted();
        for _ in 0..3 {
            let (status, body) = post(entry, self.origin.site(), b"offline").await.expect("入口应答");
            assert_eq!((status, body.len()), (502, 0));
        }
        assert_eq!(self.origin.accepted(), seen, "断线期间的请求到达了目标");
        self.counts.failures += 4;
        self.route.restore(hop).await;
        self.batch().await;
        self.counts.cycles += 1;
    }

    /// 等到只剩 `kept` 条业务连接，取样并输出一行。
    async fn sample(&self, phase: &str, kept: usize) -> Footprint {
        let hops = self.route.hops.len();
        until("业务连接回到稳定数量", Duration::from_secs(5), || {
            self.echo.open() == kept && self.route.connections() == kept * hops
        })
        .await;
        let roles = [&self.route.client, &self.route.exit];
        until("进程释放连接", Duration::from_secs(5), || {
            roles.iter().all(|role| role.resources().connections == kept * 2)
        })
        .await;
        sleep(Duration::from_millis(50)).await;
        let [client, exit] = roles.map(|role| role.resources());
        let Counts { success, failures, cycles, exchanges, bytes } = self.counts;
        // 每轮故障只在切断前接通过一次，断开期间的三次 POST 均不得到达目标。
        let accepted = (self.echo.accepted() + self.origin.accepted()) as u64;
        assert_eq!(accepted, success + cycles + kept as u64, "目标接入数与会话计数不符");
        println!(
            "{}",
            json!({
                "model": self.model.name(), "phase": phase, "seconds": self.started.elapsed().as_secs(),
                "success": success, "failures": failures, "cycles": cycles, "exchanges": exchanges, "bytes": bytes,
                "client": client.json(), "exit": exit.json(),
            })
        );
        [client, exit].map(|role| (role.descriptors, role.connections))
    }
}
