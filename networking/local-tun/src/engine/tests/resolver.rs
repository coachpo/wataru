//! 直连域名的解析，上游是本机上的替身。

use super::{
    super::{handle::DEADLINE, resolver::lookup},
    *,
};
use futures::future::join_all;
use std::{collections::HashSet, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, UdpSocket},
    task::{spawn_blocking, spawn_local, yield_now},
    time::{advance, sleep, timeout},
};
use wataru_base::clock::Tick;

/// 收到查询后依次发出的报文。
type React = fn(&[u8]) -> Vec<Vec<u8>>;

struct Upstream {
    address: SocketAddr,
    /// 经 UDP 收到的查询。
    datagrams: Rc<RefCell<Vec<Vec<u8>>>>,
    /// 经 TCP 收到的查询。
    streams: Rc<RefCell<Vec<Vec<u8>>>>,
}

impl Upstream {
    fn calls(&self) -> (usize, usize) {
        (self.datagrams.borrow().len(), self.streams.borrow().len())
    }

    async fn receives(&self, calls: (usize, usize)) {
        let started = std::time::Instant::now();
        while self.calls() != calls {
            assert!(started.elapsed() < DEADLINE, "没有收到查询：{:?}", self.calls());
            yield_now().await;
        }
    }
}

/// 冻结的时钟在运行时空闲时会跳到下一个期限，真实套接字上的报文却可能还没送达。
/// 交出的句柄释放之前，时钟只随 `advance` 前进。
fn hold_clock() -> std::sync::mpsc::Sender<()> {
    let (hold, released) = std::sync::mpsc::channel();
    spawn_blocking(move || released.recv());
    hold
}

/// `tcp` 为空时不监听 TCP。TCP 上发完全部报文就关闭连接。
async fn upstream(udp: React, tcp: Option<React>) -> Upstream {
    delayed(udp, tcp, Duration::ZERO).await
}

async fn delayed(udp: React, tcp: Option<React>, delay: Duration) -> Upstream {
    let (socket, listener) = loop {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        if let Ok(listener) = TcpListener::bind(socket.local_addr().unwrap()).await {
            break (socket, listener);
        }
    };
    let address = socket.local_addr().unwrap();
    let (datagrams, streams) = (Rc::<RefCell<Vec<_>>>::default(), Rc::<RefCell<Vec<_>>>::default());
    let log = datagrams.clone();
    spawn_local(async move {
        let mut buffer = [0; 512];
        while let Ok((size, client)) = socket.recv_from(&mut buffer).await {
            log.borrow_mut().push(buffer[..size].to_vec());
            if !delay.is_zero() {
                sleep(delay).await;
            }
            for reply in udp(&buffer[..size]) {
                socket.send_to(&reply, client).await.unwrap();
            }
        }
    });
    if let Some(tcp) = tcp {
        let log = streams.clone();
        spawn_local(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut query = vec![0; stream.read_u16().await.unwrap().into()];
                stream.read_exact(&mut query).await.unwrap();
                log.borrow_mut().push(query.clone());
                if !delay.is_zero() {
                    sleep(delay).await;
                }
                for reply in tcp(&query) {
                    stream.write_u16(reply.len() as u16).await.unwrap();
                    stream.write_all(&reply).await.unwrap();
                }
            }
        });
    }
    Upstream { address, datagrams, streams }
}

const NOERROR: u16 = 0x8180;
const TRUNCATED: u16 = 0x8380;
const CNAME: u16 = 5;

fn reply(query: &[u8], flags: u16, answers: &[Vec<u8>]) -> Vec<u8> {
    let mut packet = query.to_vec();
    packet[2..4].copy_from_slice(&flags.to_be_bytes());
    packet[6..8].copy_from_slice(&(answers.len() as u16).to_be_bytes());
    packet.extend(answers.concat());
    packet
}

/// 一条记录。`owner` 为空时与问题同名。
fn record(owner: &str, kind: u16, class: u16, data: &[u8]) -> Vec<u8> {
    let mut record = if owner.is_empty() { vec![0xc0, 12] } else { name(owner) };
    record.extend([kind, class, 0, 60, data.len() as u16].map(u16::to_be_bytes).concat());
    record.extend(data);
    record
}

fn name(host: &str) -> Vec<u8> {
    let mut name: Vec<u8> =
        host.split('.').flat_map(|label| [&[label.len() as u8], label.as_bytes()].concat()).collect();
    name.push(0);
    name
}

/// `198.51.100.<last>`。
fn a(last: u8) -> Vec<u8> {
    record("", A, 1, &[198, 51, 100, last])
}

fn good(query: &[u8]) -> Vec<Vec<u8>> {
    vec![reply(query, NOERROR, &[a(7)])]
}

fn other(query: &[u8]) -> Vec<Vec<u8>> {
    vec![reply(query, NOERROR, &[a(8)])]
}

fn silent(_: &[u8]) -> Vec<Vec<u8>> {
    Vec::new()
}

fn truncated(query: &[u8]) -> Vec<Vec<u8>> {
    vec![reply(query, TRUNCATED, &[a(1)])]
}

/// 只有首部的 REFUSED，不附上问题。
fn bare(query: &[u8]) -> Vec<Vec<u8>> {
    let mut packet = reply(&query[..12], 0x8185, &[]);
    packet[5] = 0;
    vec![packet]
}

/// 最后一条记录之后还有多余的字节。
fn padded(query: &[u8]) -> Vec<Vec<u8>> {
    vec![[reply(query, NOERROR, &[a(7)]), vec![0; 16]].concat()]
}

/// 事务号差一位。
fn misnumbered(mut packet: Vec<u8>) -> Vec<u8> {
    packet[1] ^= 1;
    packet
}

struct Case {
    title: &'static str,
    family: Family,
    servers: Vec<(React, Option<React>)>,
    found: Option<Vec<&'static str>>,
    /// 各服务器经 UDP 和 TCP 收到的查询数。
    calls: Vec<(usize, usize)>,
    /// 期间等满几个期限。
    waits: u32,
}

fn case(
    title: &'static str,
    servers: &[(React, Option<React>)],
    found: Option<&[&'static str]>,
    calls: &[(usize, usize)],
) -> Case {
    let found = found.map(<[_]>::to_vec);
    Case { title, family: Family::V4, servers: servers.to_vec(), found, calls: calls.to_vec(), waits: 0 }
}

const SEVEN: Option<&[&str]> = Some(&["198.51.100.7"]);
const EIGHT: Option<&[&str]> = Some(&["198.51.100.8"]);

async fn check(cases: Vec<Case>) {
    let limit = Duration::from_secs(2);
    let run = async |case: Case| {
        let servers = join_all(case.servers.iter().map(|(udp, tcp)| upstream(*udp, *tcp))).await;
        let addresses: Vec<_> = servers.iter().map(|server| server.address).collect();
        let started = Tick::now();
        let found = lookup("www.app.test", case.family, &addresses).await;
        let elapsed = started.elapsed();
        let found = found.map(|found| found.iter().map(ToString::to_string).collect::<Vec<_>>());
        assert_eq!(found, case.found.map(|found| found.into_iter().map(str::to_owned).collect()), "{}", case.title);
        assert_eq!(servers.iter().map(Upstream::calls).collect::<Vec<_>>(), case.calls, "{}", case.title);
        let range = limit * case.waits..limit * (case.waits + 1);
        assert!(range.contains(&elapsed), "{}：{elapsed:?}", case.title);
    };
    join_all(cases.into_iter().map(run)).await;
}

#[tokio::test(flavor = "local")]
async fn any_conclusive_answer_ends_the_lookup() {
    check(vec![
        case("得到地址", &[(good, None), (other, None)], SEVEN, &[(1, 0), (0, 0)]),
        case("SERVFAIL", &[(|q| vec![reply(q, 0x8182, &[])], None), (good, None)], None, &[(1, 0), (0, 0)]),
        case("REFUSED", &[(|q| vec![reply(q, 0x8185, &[])], None), (good, None)], None, &[(1, 0), (0, 0)]),
        case("NXDOMAIN", &[(|q| vec![reply(q, 0x8183, &[])], None), (good, None)], None, &[(1, 0), (0, 0)]),
        case("NXDOMAIN 却带有地址", &[(|q| vec![reply(q, 0x8183, &[a(9)])], None)], None, &[(1, 0)]),
        case("没有记录", &[(|q| vec![reply(q, NOERROR, &[])], None), (good, None)], None, &[(1, 0), (0, 0)]),
        case(
            "只有其他类型",
            &[(|q| vec![reply(q, NOERROR, &[record("", AAAA, 1, &[1; 16]), record("", 16, 1, &[1, 65])])], None)],
            None,
            &[(1, 0)],
        ),
        case(
            "只有别名",
            &[(|q| vec![reply(q, NOERROR, &[record("", CNAME, 1, &name("edge.test"))])], None), (good, None)],
            Some(&[]),
            &[(1, 0), (0, 0)],
        ),
    ])
    .await;
}

#[tokio::test(flavor = "local")]
async fn every_address_in_the_answer_section_is_returned_in_order() {
    let mut six = case(
        "IPv6",
        &[(
            |q| {
                let address = |text: &str| text.parse::<std::net::Ipv6Addr>().unwrap().octets();
                let answers = ["2001:db9::1", "::ffff:1.2.3.4"].map(|text| record("", AAAA, 1, &address(text)));
                vec![reply(q, NOERROR, &answers)]
            },
            None,
        )],
        Some(&["2001:db9::1", "::ffff:1.2.3.4"]),
        &[(1, 0)],
    );
    six.family = Family::V6;
    check(vec![
        case(
            "别名链",
            &[(
                |q| {
                    let edge = |last| record("edge.test", A, 1, &[198, 51, 100, last]);
                    vec![reply(q, NOERROR, &[record("", CNAME, 1, &name("edge.test")), edge(7), edge(8)])]
                },
                None,
            )],
            Some(&["198.51.100.7", "198.51.100.8"]),
            &[(1, 0)],
        ),
        case(
            "不核对记录的名称，也不去重",
            &[(|q| vec![reply(q, NOERROR, &[record("other.test", A, 1, &[198, 51, 100, 9]), a(7), a(7)])], None)],
            Some(&["198.51.100.9", "198.51.100.7", "198.51.100.7"]),
            &[(1, 0)],
        ),
        case(
            "其他类别",
            &[(|q| vec![reply(q, NOERROR, &[record("", A, 3, &[198, 51, 100, 9]), a(7)])], None)],
            SEVEN,
            &[(1, 0)],
        ),
        case(
            "附加段",
            &[(
                |q| {
                    let mut packet = reply(q, NOERROR, &[a(9)]);
                    packet.swap(7, 11);
                    vec![packet]
                },
                None,
            )],
            None,
            &[(1, 0)],
        ),
        six,
    ])
    .await;
}

#[tokio::test(flavor = "local")]
async fn unrelated_packets_are_ignored_and_broken_servers_are_skipped() {
    let mut mistaken = case(
        "只有事务号错误的应答",
        &[(|q| vec![misnumbered(reply(q, NOERROR, &[a(66)]))], None), (good, None)],
        SEVEN,
        &[(1, 0), (1, 0)],
    );
    mistaken.waits = 1;
    let mut unanswered = case("都不应答", &[(silent, None), (silent, None)], None, &[(1, 0), (1, 0)]);
    unanswered.waits = 2;
    check(vec![
        mistaken,
        unanswered,
        case(
            "先到的事务号错误",
            &[(|q| vec![misnumbered(reply(q, NOERROR, &[a(66)])), reply(q, NOERROR, &[a(7)])], None)],
            SEVEN,
            &[(1, 0)],
        ),
        case(
            "先到的问题不符",
            &[(
                |q| {
                    let mut wrong = reply(q, NOERROR, &[a(66)]);
                    wrong[13] = b'x';
                    vec![wrong, Vec::new(), q[..5].to_vec(), reply(q, NOERROR, &[a(7)])]
                },
                None,
            )],
            SEVEN,
            &[(1, 0)],
        ),
        case(
            "问题的大小写不同",
            &[(
                |q| {
                    let mut packet = reply(q, NOERROR, &[a(7)]);
                    packet[13] = b'W';
                    vec![packet]
                },
                None,
            )],
            SEVEN,
            &[(1, 0)],
        ),
        case("只有首部的错误应答", &[(bare, None), (good, None)], SEVEN, &[(1, 0), (1, 0)]),
        case("唯一的服务器只回首部", &[(bare, None)], None, &[(1, 0)]),
        case("末尾有多余的字节", &[(padded, None), (other, None)], SEVEN, &[(1, 0), (0, 0)]),
        case(
            "记录不完整",
            &[(|q| vec![reply(q, NOERROR, &[a(7)[..12].to_vec()])], None), (other, None)],
            EIGHT,
            &[(1, 0), (1, 0)],
        ),
    ])
    .await;
}

#[tokio::test(flavor = "local")]
async fn a_truncated_answer_is_asked_again_over_tcp_from_then_on() {
    fn partial(query: &[u8]) -> Vec<Vec<u8>> {
        vec![reply(query, TRUNCATED, &[a(9)])]
    }
    let many: Vec<&'static str> = vec!["198.51.100.7"; 300];
    check(vec![
        case("改用 TCP", &[(truncated, Some(good))], SEVEN, &[(1, 1)]),
        case("很长的应答", &[(truncated, Some(|q| vec![reply(q, NOERROR, &vec![a(7); 300])]))], Some(&many), &[(1, 1)]),
        case("TCP 上仍然截断", &[(truncated, Some(partial))], Some(&["198.51.100.9"]), &[(1, 1)]),
        case("没有监听 TCP", &[(truncated, None), (good, Some(other))], EIGHT, &[(1, 0), (0, 1)]),
        case("TCP 提前关闭", &[(truncated, Some(silent)), (good, Some(other))], EIGHT, &[(1, 1), (0, 1)]),
        case("TCP 上只回首部", &[(truncated, Some(bare)), (good, Some(other))], EIGHT, &[(1, 1), (0, 1)]),
        case("TCP 报文末尾有多余的字节", &[(truncated, Some(padded)), (good, Some(other))], SEVEN, &[(1, 1), (0, 0)]),
        case(
            "TCP 报文无效",
            &[(truncated, Some(|q| vec![reply(q, NOERROR, &[a(7)[..12].to_vec()])])), (good, Some(other))],
            EIGHT,
            &[(1, 1), (0, 1)],
        ),
        case(
            "TCP 上先到的事务号错误",
            &[(truncated, Some(|q| vec![misnumbered(reply(q, NOERROR, &[a(66)])), reply(q, NOERROR, &[a(7)])]))],
            SEVEN,
            &[(1, 1)],
        ),
        case(
            "TCP 上的错误也是结论",
            &[(truncated, Some(|q| vec![reply(q, 0x8182, &[])])), (good, Some(good))],
            None,
            &[(1, 1), (0, 0)],
        ),
    ])
    .await;
}

/// 端口没有监听时，系统会报告错误，不必等满期限。
#[tokio::test(flavor = "local")]
async fn a_closed_port_is_skipped_at_once() {
    let closed = UdpSocket::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
    let next = upstream(good, None).await;
    let started = Tick::now();
    let found = lookup("www.app.test", Family::V4, &[closed, next.address]).await;
    assert_eq!(found, Some(vec!["198.51.100.7".parse().unwrap()]));
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(lookup("www.app.test", Family::V4, &[closed]).await, None);
    assert_eq!(lookup("www.app.test", Family::V4, &[]).await, None);
}

/// 只把实际发包的地址换成回环替身，经过分域解析和完整的虚拟 DNS 应答。
async fn after_seven_silent_servers(last: Upstream, finish: impl AsyncFnOnce(&Upstream)) -> Vec<u8> {
    let _hold = hold_clock();
    let mut servers = join_all((0..7).map(|_| upstream(silent, None))).await;
    servers.push(last);
    let addresses: Vec<_> = servers.iter().map(|server| server.address).collect();
    let name = "www.app.test";
    let config = plan(json!({
        "dns": { "mode": "custom", "upstreams": vec!["203.0.113.53"; 8], "exclude": [name] },
        "profile": { "rules": [rule("domain", name, "direct")] }
    }));
    let lab = Lab::with(config, |host| {
        host.resolve = Rc::new(move |name, family, upstreams| {
            assert_eq!(upstreams.len(), addresses.len());
            let addresses = addresses.clone();
            async move { lookup(&name, family, &addresses).await }.boxed_local()
        });
    });
    let pass = async {
        for (index, server) in servers[..7].iter().enumerate() {
            server.receives((1, 0)).await;
            // 第一台等满 2 秒，其余各 1.5 秒。计时器按毫秒向上取整。
            advance(Duration::from_millis(if index == 0 { 2001 } else { 1501 })).await;
        }
        finish(&servers[7]).await;
    };
    let (reply, ()) = tokio::join!(timeout(DEADLINE, lab.exchange(name, A, 1)), pass);
    let reply = reply.expect("请求超时").unwrap();
    assert!(servers.iter().all(|server| server.calls().0 == 1));
    reply
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn the_last_server_can_answer_before_the_request_expires() {
    for (udp, tcp) in [(good as React, None), (truncated, Some(good as React))] {
        let delay = Duration::from_millis(1200);
        let last = delayed(udp, tcp, delay).await;
        let reply = after_seven_silent_servers(last, async |last| {
            last.receives((1, 0)).await;
            advance(delay + Duration::from_millis(1)).await;
            if tcp.is_some() {
                last.receives((1, 1)).await;
                advance(delay + Duration::from_millis(1)).await;
            }
        })
        .await;
        assert_eq!((code(&reply), address(&reply).as_deref()), (0, Some("198.51.100.7")));
    }
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn eight_silent_servers_return_servfail_before_the_request_expires() {
    let reply = after_seven_silent_servers(upstream(silent, None).await, async |last| {
        last.receives((1, 0)).await;
        advance(Duration::from_millis(1501)).await;
    })
    .await;
    assert_eq!((code(&reply), address(&reply)), (2, None));
}

/// 原查询在第一台服务器等待时被取消。后续同名查询不能从原来的下一台继续。
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_cancelled_lookup_is_not_resumed_by_a_later_request() {
    let _hold = hold_clock();
    let first = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let last = upstream(other, None).await;
    let servers = [first.local_addr().unwrap(), last.address];
    let name = "www.app.test";
    let config = plan(json!({
        "dns": { "exclude": [name] }, "profile": { "rules": [rule("domain", name, "direct")] }
    }));
    let lab = Lab::with(config, |host| {
        host.resolve =
            Rc::new(move |name, family, _| async move { lookup(&name, family, &servers).await }.boxed_local());
    });
    let mut buffer = [0; 512];
    tokio::select! {
        answer = lab.exchange(name, A, 1) => panic!("查询提前结束：{answer:?}"),
        result = first.recv_from(&mut buffer) => result.unwrap(),
    };
    advance(Duration::from_secs(3)).await;
    let mut next = std::pin::pin!(lab.exchange(name, A, 2));
    let reply = tokio::select! {
        answer = &mut next => answer.unwrap(),
        result = first.recv_from(&mut buffer) => {
            let (size, peer) = result.unwrap();
            first.send_to(&good(&buffer[..size])[0], peer).await.unwrap();
            next.await.unwrap()
        }
    };
    assert_eq!(last.calls(), (0, 0));
    assert_eq!(address(&reply).as_deref(), Some("198.51.100.7"));
}

/// 线程停顿跨过整轮期限后，不能再为下一台服务器发起连接。
#[tokio::test(flavor = "local", start_paused = true)]
async fn an_expired_lookup_never_contacts_another_server() {
    let hold = hold_clock();
    let first = upstream(truncated, None).await;
    let stalled = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let last = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let servers = [first.address, stalled.local_addr().unwrap(), last.local_addr().unwrap()];
    let mut request = std::pin::pin!(lookup("app.test", Family::V4, &servers));
    let _peer = tokio::select! {
        result = &mut request => panic!("查询提前结束：{result:?}"),
        peer = stalled.accept() => peer.unwrap(),
    };
    advance(DEADLINE).await;
    assert_eq!(request.await, None);
    drop(hold);
    assert!(timeout(Duration::from_secs(1), last.accept()).await.is_err());
}

/// 冒充服务器的报文即使事务号和问题都对，来源不符也收不到。
#[tokio::test(flavor = "local")]
async fn answers_from_another_source_are_never_seen() {
    let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let forger = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = server.local_addr().unwrap();
    let respond = async {
        let mut buffer = [0; 512];
        let (size, client) = server.recv_from(&mut buffer).await.unwrap();
        forger.send_to(&reply(&buffer[..size], NOERROR, &[a(66)]), client).await.unwrap();
        server.send_to(&good(&buffer[..size])[0], client).await.unwrap();
    };
    let servers = [address];
    let (found, ()) = tokio::join!(lookup("www.app.test", Family::V4, &servers), respond);
    assert_eq!(found, Some(vec!["198.51.100.7".parse().unwrap()]));
}

/// 标准的递归查询，不带 EDNS；事务号每次随机。
#[tokio::test(flavor = "local")]
async fn queries_are_plain_and_unpredictable() {
    let server = upstream(good, None).await;
    for _ in 0..8 {
        lookup("www.app.test", Family::V4, &[server.address]).await.unwrap();
    }
    assert_eq!(lookup("www.app.test", Family::V6, &[server.address]).await, None);
    let seen = server.datagrams.borrow();
    let ids: HashSet<_> = seen.iter().map(|packet| word(packet, 0)).collect();
    assert!(ids.len() > 1);
    for (index, packet) in seen.iter().enumerate() {
        let kind = if index < 8 { A } else { AAAA };
        assert_eq!(packet[2..], query("www.app.test", kind, 0)[2..]);
    }
}
