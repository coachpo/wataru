//! 与另一版本的内核双向互通。
//!
//! `TWINFERRY_LAB_CLIENT` 或 `TWINFERRY_LAB_SERVER` 把一端换成另一版本，另一端仍是当前内核。换成的出口须是只支持 TCP
//! 的旧版。需要监听本机 53 端口，只在一次性断网容器里运行。

use serde_json::json;
use std::{
    collections::HashSet,
    env, io,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinSet,
};
use twinferry_base::{Abort, Target, config::Common};
use twinferry_dns::{Context, Transport};
use twinferry_lab::{
    HOST,
    app::{App, Proxy, connect, post},
    datagram, fixture, pattern,
    role::Core,
    soon,
    target::Tcp,
};
use twinferry_routing::{Network, Options};
use twinferry_tunnel::packet::Request;

/// 每条业务的内容，大于途中的全部缓冲。
const BODY: usize = 2 * 1024 * 1024;
const QUESTIONS: u16 = 128;

pub async fn run() {
    let is_old_exit = env::var_os("TWINFERRY_LAB_SERVER").is_some();
    // 现行出口同时开放数据报能力，旧入口仍要能按原来的协议使用它。
    let capability = if is_old_exit { vec![] } else { vec!["--udp".to_owned(), "1".to_owned()] };
    let core = Core::from_env();
    let (echo, origin) = (Tcp::echo().await, Tcp::http_echo().await);
    let mut exit = core.exit(HOST, 0, &capability).await;
    if is_old_exit {
        refuse_datagrams(exit.port, echo.port).await;
        assert_eq!(echo.accepted(), 0, "被拒绝的会话接触了目标");
    }
    for host in [HOST, "::1"] {
        resolve_through(exit.port, host).await;
    }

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
    println!("互通通过：四种入口同时收发各 {BODY} 字节，出口的拒绝有效，双栈各 {QUESTIONS} 条 DNS 查询");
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

/// 旧出口明确拒绝全部数据报会话，不能退回 TCP。
async fn refuse_datagrams(exit: u16, target: u16) {
    let exit = datagram::exit(HOST, exit);
    for request in [Request::Udp(Target::new(HOST, target)), Request::Ip { mtu: 1280 }, Request::Probe] {
        let refused = soon(datagram::open(&exit, &request, &Abort::new())).await.err().expect("旧出口不支持数据报");
        assert_eq!(refused.code(), "ERR_TUNNEL_CAPABILITY", "{request:?}");
    }
}

/// 经出口向它一侧的解析器查询。问题原样到达且各只提交一次，应答原样返回。
async fn resolve_through(exit: u16, host: &'static str) {
    let listener = TcpListener::bind((host, 53)).await.expect("监听 53 端口");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let resolver = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.expect("接受查询");
            tokio::spawn(resolve(stream, log.clone()));
        }
    });

    let line = json!({"id": "tcp", "endpointID": "exit", "kind": "tcp", "dialHost": HOST, "dialPort": exit});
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
    let network = Network::new(serde_json::from_value(profile).expect("网络配置"), states, options).expect("选路");

    let mut asking = JoinSet::new();
    for id in 0..QUESTIONS {
        let network = network.clone();
        asking.spawn(async move {
            let question = question(id, if id % 2 == 1 { AAAA } else { A });
            let protocol = if id % 4 < 2 { Transport::Udp } else { Transport::Tcp };
            let context = Context { host: "192.0.2.1", port: 53, protocol, app: None, component: None };
            let reply = soon(network.answer_dns(&question, &context, &Abort::new())).await.expect("查询");
            assert_eq!(reply, answer(&question), "{id}");
        });
        // 同时最多八条。
        if asking.len() == 8 {
            asking.join_next().await.expect("还有查询").expect("查询");
        }
    }
    while let Some(asked) = asking.join_next().await {
        asked.expect("查询");
    }
    resolver.abort();
    let seen = seen.lock().expect("记录锁");
    let distinct: HashSet<_> = seen.iter().collect();
    assert_eq!((seen.len(), distinct.len()), (QUESTIONS.into(), QUESTIONS.into()), "每个问题应当恰好到达一次");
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

async fn resolve(mut stream: TcpStream, seen: Arc<Mutex<Vec<Vec<u8>>>>) -> io::Result<()> {
    let mut question = vec![0; stream.read_u16().await?.into()];
    stream.read_exact(&mut question).await?;
    let reply = answer(&question);
    seen.lock().expect("记录锁").push(question);
    stream.write_u16(reply.len() as u16).await?;
    stream.write_all(&reply).await
}
