//! 同一组长连接与上传经过延迟、丢包、限速和短暂中断。损伤只作用于中间一段 TCP。

use serde_json::json;
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    time::timeout,
};
use wataru_lab::{
    HOST,
    app::{App, Proxy, Site, post},
    netem::{Band, Netem, TRANSIT, counter},
    pattern,
    role::Core,
    route::{Hop, Model, address},
    target::Tcp,
};

const OUTAGE: Duration = Duration::from_millis(1200);
const BULK: usize = 256 * 1024;
const HELD: usize = 4096;
const TAIL: usize = 8192;

/// 三轮传输和中断期间的块照常回传。尾块要等收到 FIN 才回传，否则反向数据可能先于半关闭到达。
async fn echo_after_fin(mut stream: TcpStream) {
    let (read, mut write) = stream.split();
    let mut prefix = BufReader::with_capacity(64 * 1024, read).take((3 * BULK + HELD) as u64);
    tokio::io::copy_buf(&mut prefix, &mut write).await.expect("回传");
    let mut tail = Vec::new();
    prefix.into_inner().read_to_end(&mut tail).await.expect("目标收到 FIN");
    write.write_all(&tail).await.expect("回传尾块");
    write.shutdown().await.expect("目标结束");
}

pub async fn run(model: Model) {
    let netem = Netem::install(Band::Transit);
    let (echo, origin) = (Tcp::start(echo_after_fin).await, Tcp::http_echo().await);
    let (mut exit, hops) = match model {
        Model::Double => {
            let exit = Core::from_env().exit(HOST, 0, &[]).await;
            let remote = Hop::between(address(TRANSIT, 0), address(HOST, exit.port)).await;
            let local = Hop::between(address(HOST, 0), address(TRANSIT, remote.port)).await;
            (exit, vec![local, remote])
        }
        Model::Mapped => {
            let exit = Core::from_env().exit(TRANSIT, 0, &[]).await;
            let local = Hop::between(address(HOST, 0), address(TRANSIT, exit.port)).await;
            (exit, vec![local])
        }
    };
    let mut client = Core::from_env().entry(hops[0].port, 0, &[]).await;
    let shape = |rate: u8| netem.change(Band::Transit, &format!("delay 120ms 25ms loss 2% rate {rate}mbit"));
    let measure = |phase: &str| {
        let queue = netem.queue(Band::Transit);
        let retransmits = counter("snmp", "Tcp", "RetransSegs");
        println!(
            "{}",
            json!({"phase": phase, "packets": queue.packets, "drops": queue.drops, "retransmits": retransmits})
        );
        (queue.drops, retransmits)
    };

    let initial = measure("start");
    shape(8);
    let mut apps = Vec::new();
    for proxy in [Proxy::Socks5, Proxy::Connect] {
        apps.push(App::open(client.port, proxy, echo.site()).await.expect("建立隧道"));
    }
    for (rate, seed) in [(8, 1), (2, 10)] {
        shape(rate);
        transfer(&mut apps, client.port, origin.site(), seed).await;
        measure(&format!("{rate} Mbit/s"));
    }

    // 中断期间不得提前交付任何字节，也不得断开；恢复后原连接继续。
    netem.change(Band::Transit, "loss 100%");
    let (before, _) = measure("outage");
    let held = pattern(HELD, 20);
    for app in &mut apps {
        app.stream.write_all(&held).await.expect("写入本地入口");
    }
    for app in &mut apps {
        assert!(timeout(OUTAGE, app.stream.peek(&mut [0])).await.is_err(), "中断期间收到数据或连接已断");
    }
    assert!(measure("outage over").0 > before, "没有数据包被丢弃");
    shape(8);
    for app in &mut apps {
        let mut back = vec![0; held.len()];
        app.stream.read_exact(&mut back).await.expect("恢复后继续");
        assert!(back == held);
    }
    transfer(&mut apps, client.port, origin.site(), 20).await;
    for (seed, app) in apps.into_iter().enumerate() {
        app.finish_with_echo(&pattern(TAIL, 30 + seed as u64)).await;
    }
    let last = pattern(64 * 1024, 40);
    assert!(post(client.port, origin.site(), &last).await.expect("上传") == (200, last));
    assert_eq!(origin.accepted(), 4, "目标收到的请求次数应与应用发出的一致");
    assert!(measure("end").1 > initial.1, "损伤没有造成重传");
    assert!(client.stop().await.success() && exit.stop().await.success());
    println!("模型 {} 通过", model.name());
}

/// 两条长连接与一次上传同时进行。
async fn transfer(apps: &mut [App], entry: u16, origin: Site<'_>, seed: u64) {
    let [first, second] = apps else { unreachable!("固定两条连接") };
    let upload = pattern(64 * 1024, seed + 2);
    let (left, right) = (pattern(BULK, seed), pattern(BULK, seed + 1));
    let (a, b, reply) = tokio::join!(first.exchange(&left), second.exchange(&right), post(entry, origin, &upload));
    a.and(b).expect("往返");
    assert!(reply.expect("上传") == (200, upload), "HTTP 正文错误");
}

#[tokio::test]
async fn final_echo_can_wait_for_fin() {
    let echo = Tcp::start(echo_after_fin).await;
    let mut app = App { stream: wataru_lab::app::connect(echo.port).await.unwrap() };
    timeout(Duration::from_secs(3), async {
        for size in [BULK, BULK, HELD, BULK] {
            app.exchange(&pattern(size, 1)).await.unwrap();
        }
        app.finish_with_echo(&pattern(TAIL, 2)).await;
    })
    .await
    .expect("目标等 FIN，应用不能先等回声");
}

#[tokio::test]
async fn half_close_rejects_bad_echo_and_reset() {
    let listener = tokio::net::TcpListener::bind((HOST, 0)).await.unwrap();
    for reply in [Some(&b"en"[..]), Some(b"end!"), Some(b"bad"), None] {
        let stream = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (mut target, _) = listener.accept().await.unwrap();
        let check = tokio::spawn(async move { App { stream }.finish_with_echo(b"end").await });
        timeout(Duration::from_secs(3), async {
            let mut tail = Vec::new();
            target.read_to_end(&mut tail).await.unwrap();
            assert_eq!(tail, b"end");
            if let Some(reply) = reply {
                target.write_all(reply).await.unwrap();
                target.shutdown().await.unwrap();
            } else {
                target.write_all(&tail).await.unwrap();
                socket2::SockRef::from(&target).set_linger(Some(Duration::ZERO)).unwrap();
                drop(target);
            }
            assert!(check.await.expect_err("尾块有误或连接复位时不能通过").is_panic());
        })
        .await
        .unwrap();
    }
}
