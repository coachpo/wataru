//! 入口与出口各为独立进程，四种入口方式同时收发大块内容，并经出口做双栈 DNS 查询。
//!
//! `WATARU_LAB_CLIENT` 或 `WATARU_LAB_SERVER` 可以把一端换成同一协议的另一实现。需要监听本机 53 端口，
//! 只在一次性断网容器里运行。

use serde_json::json;
use std::{
    collections::HashSet,
    io,
    net::{self, UdpSocket},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinSet,
};
use wataru_base::{Abort, Fault, config::Common, resolve::Resolver};
use wataru_dns::{Context, Transport};
use wataru_lab::{
    HOST,
    app::{App, Proxy, connect, post},
    fixture, pattern,
    role::Core,
    soon,
    stats::{established_to, sockets_drained},
    target::Tcp,
    until,
};
use wataru_routing::{Network, Options};

/// 每条业务的内容，大于途中的全部缓冲。
const BODY: usize = 2 * 1024 * 1024;
const LOCAL_DNS: &str = "127.0.0.2";
const BATCH: u16 = 8;
const ROUND: u16 = 4 * BATCH;
const QUESTIONS: u16 = 4 * ROUND;

pub async fn run() {
    let core = Core::from_env();
    for host in [HOST, "::1"] {
        resolve_through(&core, host).await;
    }
    crate::experiment("transport", 30, traffic(&core)).await;
}

async fn traffic(core: &Core) {
    let (echo, origin) = (Tcp::echo().await, Tcp::http_echo().await);
    let mut exit = core.exit(HOST, 0, &[]).await;
    let destination = ["--target".to_owned(), format!("{HOST}:{}", echo.port)];
    let mut entry = core.entry(exit.port, 0, &[]).await;
    let mut fixed = core.entry(exit.port, 0, &destination).await;
    let [first, second, third, fourth] = [1, 2, 3, 4].map(|seed| pattern(BODY, seed));
    let through = async |proxy, body: &[u8]| {
        let app = soon(App::open(entry.port, proxy, echo.site())).await.expect("建立隧道");
        send_all(app.stream, body).await.expect("往返");
    };
    let mapped = async { send_all(connect(fixed.port).await?, &third).await };
    let ((), (), mapped, uploaded) = tokio::join!(
        through(Proxy::Socks5, &first),
        through(Proxy::Connect, &second),
        mapped,
        post(entry.port, origin.site(), &fourth),
    );
    mapped.expect("固定目标往返");
    assert!(uploaded.expect("上传") == (200, fourth), "HTTP 正文错误");
    assert_eq!((echo.accepted(), origin.accepted()), (3, 1), "目标收到的请求次数应与应用发出的一致");

    // 两端同在一台主机，能访问目标不足以证明由出口拨号。改由出口拒绝它，入口不得自己去连。
    let allowed = ["--allow-target".to_owned(), format!("{HOST}:{}", origin.port)];
    let mut strict = core.exit(HOST, 0, &allowed).await;
    let mut barred = core.entry(strict.port, 0, &destination).await;
    let mut app = connect(barred.port).await.expect("连接本地入口");
    let _ = app.write_all(b"forbidden").await;
    let mut reply = Vec::new();
    let _ = soon(app.read_to_end(&mut reply)).await;
    assert_eq!((reply.len(), echo.accepted()), (0, 3), "出口拒绝的目标仍被访问");

    for role in [&mut barred, &mut strict, &mut fixed, &mut entry, &mut exit] {
        assert!(role.stop().await.success(), "没有正常退出：{}", role.log());
    }
    println!("传输通过：四种入口同时收发各 {BODY} 字节，出口的拒绝有效，双栈各 {QUESTIONS} 条 DNS 查询");
}

/// 发完即结束写方向，收到完整的回声和正常结束。
async fn send_all(mut stream: TcpStream, body: &[u8]) -> io::Result<()> {
    let mut back = Vec::new();
    let (mut read, mut write) = stream.split();
    let sending = async {
        write.write_all(body).await?;
        write.shutdown().await
    };
    soon(async { tokio::try_join!(sending, read.read_to_end(&mut back)) }).await?;
    assert!(back == body, "回传数据错误");
    Ok(())
}

/// 经出口向它一侧的解析器查询。问题原样到达且各只提交一次，应答原样返回。
async fn resolve_through(core: &Core, host: &str) {
    let listener = TcpListener::bind((host, 53)).await.expect("监听 53 端口");
    let allowed = ["--allow-target".to_owned(), listener.local_addr().expect("解析器地址").to_string()];
    let exit = core.exit(HOST, 0, &allowed).await;
    let line = json!({"id": "tcp", "endpointID": "exit", "kind": "tcp", "dialHost": HOST, "dialPort": exit.port});
    let mut state = line.clone();
    (state["state"], state["componentGeneration"]) = (json!("ready"), json!(1));
    let profile = json!({
        "routes": [line], "endpointID": "exit", "selectedRouteID": "tcp", "routePolicy": "locked",
        "policy": {"mode": "proxy"}, "capture": {"mode": "transparent", "dnsProxy": true}, "dnsServers": [host],
    });
    let limit = Duration::from_secs(20);
    let common =
        Common { host: HOST.into(), port: 0, connect: limit, heartbeat: limit, stall: limit, max_connections: 0 };
    let options = Options { common, identity: Some(fixture::identity(fixture::TOKEN)), rules_file: None, notify: None };
    let states = serde_json::from_value(json!([state])).expect("线路状态");
    let local = Arc::new(AtomicUsize::new(0));
    let calls = local.clone();
    let resolver = Resolver::with_lookup(Duration::ZERO, move |_, _| {
        calls.fetch_add(1, Relaxed);
        Err(Fault::plain("代理查询不应调用本机解析"))
    });
    let profile = serde_json::from_value(profile).expect("网络配置");
    let network = Network::with_resolver(profile, states, options, resolver).expect("选路");

    for round in (0..QUESTIONS).step_by(ROUND.into()) {
        // 原解析器用另一个回环地址。即使直连只发出请求、不等应答，队列里也会留下记录。
        let tcp = net::TcpListener::bind((LOCAL_DNS, 53)).expect("原 TCP 解析器");
        let udp = UdpSocket::bind((LOCAL_DNS, 53)).expect("原 UDP 解析器");
        tcp.set_nonblocking(true).unwrap();
        udp.set_nonblocking(true).unwrap();
        for first in (round..round + ROUND).step_by(BATCH.into()) {
            soon(resolve_batch(&network, &listener, exit.pid(), first)).await;
        }
        assert_eq!(tcp.accept().unwrap_err().kind(), io::ErrorKind::WouldBlock);
        assert_eq!(udp.recv_from(&mut [0]).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        drop((tcp, udp));
        until("入口、解析器和出口排空", Duration::from_secs(5), || {
            sockets_drained(std::process::id()) && sockets_drained(exit.pid())
        })
        .await;
        assert_eq!(local.load(Relaxed), 0, "调用了本机解析");
    }
    let listener = listener.into_std().expect("取回解析器监听");
    assert_eq!(listener.accept().unwrap_err().kind(), io::ErrorKind::WouldBlock, "额外的出口查询");
    exit.stop_after_tunnels(QUESTIONS.into()).await;
}

async fn resolve_batch(network: &Arc<Network>, listener: &TcpListener, exit: u32, first: u16) {
    let mut asking = JoinSet::new();
    let mut expected = HashSet::new();
    for id in first..first + BATCH {
        let question = question(id, if id % 2 == 1 { AAAA } else { A });
        expected.insert(question.clone());
        let network = network.clone();
        asking.spawn(async move {
            let protocol = if id % 4 < 2 { Transport::Udp } else { Transport::Tcp };
            let context = Context { host: LOCAL_DNS, port: 53, protocol, app: None, component: None };
            let reply = network.answer_dns(&question, &context, &Abort::new()).await.expect("查询");
            assert_eq!(reply, answer(&question), "{id}");
        });
    }

    // 暂缓整批应答，核对实际持有解析器连接的进程；入口和出口同在一个网络空间，都能连上解析器。
    let mut pending = Vec::new();
    for _ in 0..BATCH {
        let (mut stream, _) = listener.accept().await.expect("接受查询");
        let mut question = vec![0; stream.read_u16().await.expect("查询长度").into()];
        stream.read_exact(&mut question).await.expect("读取查询");
        assert!(expected.remove(&question), "重复或不符的查询：{question:?}");
        pending.push((stream, answer(&question)));
    }
    assert_eq!(established_to(exit, 53), pending.len(), "解析器连接未全部由出口持有");
    assert_eq!(established_to(std::process::id(), 53), 0, "入口直连了解析器");
    for (mut stream, reply) in pending {
        stream.write_u16(reply.len() as u16).await.expect("应答长度");
        stream.write_all(&reply).await.expect("发送应答");
        stream.shutdown().await.expect("结束应答");
        assert_eq!(stream.read(&mut [0]).await.expect("正常结束查询"), 0, "查询后仍有数据");
    }
    while let Some(asked) = asking.join_next().await {
        asked.expect("查询");
    }
}

const A: u16 = 1;
const AAAA: u16 = 28;

/// 要求递归的 IN 类查询。
fn question(id: u16, kind: u16) -> Vec<u8> {
    let name = format!("q{id}");
    let head = [id, 0x0100, 1, 0, 0, 0].map(u16::to_be_bytes);
    let labels = [&[name.len() as u8][..], name.as_bytes(), b"\x04test\0"].concat();
    [head.as_flattened(), &labels, &kind.to_be_bytes(), &[0, 1]].concat()
}

/// 含一条文档地址的应答，TTL 为 60 秒。
fn answer(question: &[u8]) -> Vec<u8> {
    let kind = &question[question.len() - 4..question.len() - 2];
    let address: &[u8] = if kind == AAAA.to_be_bytes() {
        &[0x20, 1, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]
    } else {
        &[192, 0, 2, 2]
    };
    let mut reply = [question, &[0xc0, 12], kind, &[0, 1, 0, 0, 0, 60, 0, address.len() as u8], address].concat();
    reply[2..4].copy_from_slice(&[0x81, 0x80]);
    reply[7] = 1;
    reply
}
