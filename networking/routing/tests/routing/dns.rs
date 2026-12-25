//! 查询的去向、出口侧解析与失效。

use crate::{
    messages::{A, AAAA, PTR, answer, query},
    support::*,
};
use bytes::Bytes;
use serde_json::json;
use twinferry_base::{Abort, Result};
use twinferry_dns::{Context, Transport};
use twinferry_routing::{Network, Purpose};
use twinferry_tunnel::proto::status;

pub const UDP: Context<'static> =
    Context { host: "192.0.2.1", port: 53, protocol: Transport::Udp, app: None, component: None };

pub async fn ask(network: &Network, packet: &[u8], context: Context<'_>) -> Result<Bytes> {
    soon(network.answer_dns(packet, &context, &Abort::new())).await
}

fn servers(servers: &[&str]) -> serde_json::Value {
    json!({"dnsServers": servers, "capture": {"mode": "transparent", "dnsProxy": true}})
}

/// 只支持 TCP 的出口也能完成查询：不论原查询用什么协议，隧道内都是到解析器 53 端口的 TCP。
#[tokio::test]
async fn proxied_questions_are_answered_at_the_exit() {
    for (server, shown) in [("127.0.0.53", "127.0.0.53:53"), ("2001:db8::53", "[2001:db8::53]:53")] {
        let (exit, names) = (Exit::start("exit").await, Names::default());
        let network = network(&[line("plain", "tcp", exit.port)], &names, servers(&[server]));
        let question = async |id: u16| {
            let packet = query(&format!("q{id}.test"), if id % 2 == 1 { AAAA } else { A }, id);
            let protocol = if id % 4 < 2 { Transport::Udp } else { Transport::Tcp };
            assert_eq!(ask(&network, &packet, Context { protocol, ..UDP }).await.unwrap(), answer(&packet, 2));
        };
        for batch in 0..4u16 {
            let id = |offset| batch * 8 + offset;
            tokio::join!(
                question(id(0)),
                question(id(1)),
                question(id(2)),
                question(id(3)),
                question(id(4)),
                question(id(5)),
                question(id(6)),
                question(id(7)),
            );
        }
        exit.drained().await;
        // 收齐应答后仍正常结束隧道，在出口看来不是中断。
        assert_eq!((exit.opened(), exit.interrupted()), (vec![shown.to_owned(); 32], 0));
        assert!(names.asked().is_empty());
        // 查询不改变业务正在使用的线路。
        assert!(!network.sample().contains_key("activeRouteID"));
        // 仍在有效期内的应答直接复用。
        let repeated = query("q0.test", A, 999);
        let reused = ask(&network, &repeated, UDP).await.unwrap();
        assert!(reused.starts_with(&repeated[..2]) && reused.ends_with(&[192, 0, 2, 2]));
        assert_eq!(exit.opened().len(), 32);
    }
}

/// 解析器不关闭连接时，应答照常交付，连接在后台限期收尾。
#[tokio::test]
async fn a_lingering_resolver_does_not_delay_the_answer() {
    let (exit, names) = (Exit::start("exit").await, Names::default());
    exit.set(|behaviour| behaviour.resolver = Upstream::Lingers);
    let mut options = servers(&["127.0.0.53"]);
    options["connectMs"] = json!(2000);
    let network = network(&[line("plain", "tcp", exit.port)], &names, options);
    let packet = query("a.test", A, 1);
    assert_eq!(ask(&network, &packet, UDP).await.unwrap(), answer(&packet, 2));
    assert_eq!(exit.sessions(), 1);
    exit.drained().await;
}

#[tokio::test]
async fn direct_and_undecided_questions_return_to_the_original_resolver() {
    let (exit, names) = (Exit::start("exit").await, Names::default());
    let mut options = servers(&["127.0.0.53"]);
    options["policy"] = json!({"mode": "smart"});
    let network = network(&[line("plain", "tcp", exit.port)], &names, options);
    let app = Context { app: Some("org.test.viewer"), ..UDP };
    for (packet, context) in [
        (query("www.baidu.com", A, 1), UDP),
        (query("unreachable.test", A, 1), app),
        (query("printer.local", AAAA, 1), UDP),
        // 反向查询按它所指的地址判定。
        (query("1.0.168.192.in-addr.arpa", PTR, 1), UDP),
        (query("github.com", A, 1), Context { component: Some(true), ..UDP }),
    ] {
        let fault = ask(&network, &packet, context).await.unwrap_err();
        assert_eq!((fault.code(), fault.to_string()), ("ERR_DNS_LOCAL", "使用原解析器".into()));
    }
    assert!(exit.business().is_empty() && names.asked().is_empty());
    let foreign = query("github.com", A, 1);
    assert!(ask(&network, &foreign, UDP).await.is_ok());

    // 这个应用已经只能经代理到达该域名，查询随之走代理；别的应用不受影响。
    let destination = from_app("org.test.viewer", "Unreachable.test", 443);
    let watch = Recorder::default();
    open(&network, &destination, Purpose::Business, &watch).await.unwrap().learned.commit();
    let packet = query("unreachable.test", A, 1);
    assert_eq!(ask(&network, &packet, app).await.unwrap(), answer(&packet, 2));
    assert_eq!(ask(&network, &packet, UDP).await.unwrap_err().code(), "ERR_DNS_LOCAL");
    network.network_changed(None);
    assert_eq!(ask(&network, &packet, app).await.unwrap_err().code(), "ERR_DNS_LOCAL");
}

/// 连接线路自身需要的名称不能依赖尚未接通的隧道。来源明确的应用查询同名域名时仍按业务处理。
#[tokio::test]
async fn names_needed_by_the_lines_are_resolved_outside() {
    let (exit, names) = (Exit::start("exit").await, Names::default());
    let lines = [
        line("plain", "tcp", exit.port),
        line("edge", "tcp", 1).host("Edge.Example.test."),
        line("unicode", "tcp", 1).host("例子.test"),
    ];
    let network = network(&lines, &names, servers(&["127.0.0.53"]));
    network.update(vec![lines[0].status(json!({"outside": ["signal.example.test", "192.0.2.9"]}))]);
    for host in ["edge.example.test", "xn--fsqu00a.test", "signal.example.test"] {
        for app in [None, Some("com.apple.mDNSResponder")] {
            let fault = ask(&network, &query(host, A, 1), Context { app, ..UDP }).await.unwrap_err();
            assert_eq!(fault.code(), "ERR_DNS_LOCAL", "{host} {app:?}");
        }
        assert!(exit.business().is_empty());
        let packet = query(host, A, 1);
        let business = Context { app: Some("org.test.viewer"), ..UDP };
        assert_eq!(ask(&network, &packet, business).await.unwrap(), answer(&packet, 2));
        network.network_changed(None);
        exit.drained().await;
        exit.forget();
    }
    assert!(ask(&network, &query("other.example.test", A, 1), UDP).await.is_ok());
}

/// 出口连不上解析器时换下一个。问题提交之后不再换，也绝不改用本机解析。
#[tokio::test]
async fn only_an_unreachable_resolver_gives_way_to_the_next() {
    let packet = query("a.test", A, 7);
    let (exit, names) = (Exit::start("exit").await, Names::default());
    let refuse = |hosts: &[&str]| {
        exit.forget();
        exit.set(|behaviour| {
            behaviour.refused = hosts.iter().map(|host| (host.to_string(), status::CONNECTION_REFUSED)).collect();
        });
    };
    let start = |list: &[&str]| network(&[line("plain", "tcp", exit.port)], &names, servers(list));
    refuse(&["10.0.0.1"]);
    // 同一地址重复出现也不能提前放弃其余的解析器。
    let network = start(&["10.0.0.1", "10.0.0.2", "10.0.0.1"]);
    assert_eq!(ask(&network, &packet, UDP).await.unwrap(), answer(&packet, 2));
    assert_eq!(exit.opened(), ["10.0.0.1:53", "10.0.0.2:53"]);

    let network = start(&["10.0.0.1", "10.0.0.2"]);
    refuse(&["10.0.0.1", "10.0.0.2"]);
    let fault = ask(&network, &packet, UDP).await.unwrap_err();
    assert_eq!((fault.code(), fault.status), ("ERR_TARGET", Some(status::CONNECTION_REFUSED)));
    assert_eq!(exit.opened().len(), 2);

    refuse(&[]);
    for (behaviour, code) in [(Upstream::Drops, ""), (Upstream::Empty, "ERR_DNS_PACKET")] {
        exit.set(|current| current.resolver = behaviour);
        exit.forget();
        let fault = ask(&network, &packet, UDP).await.unwrap_err();
        assert_eq!(fault.code(), code);
        assert_eq!(exit.business(), [Seen::Open("10.0.0.1:53".into()), Seen::Body(packet.clone())]);
    }
    exit.drained().await;
    exit.stop().await;
    assert_eq!(ask(&network, &packet, UDP).await.unwrap_err().code(), "ECONNREFUSED");

    // 到不了出口与选哪个解析器无关，不逐个重试。
    let stranger = Exit::with("stranger", "tls-server.pem", [1; 32], 0).await;
    let network =
        crate::support::network(&[line("plain", "tcp", stranger.port)], &names, servers(&["10.0.0.1", "10.0.0.2"]));
    assert_eq!(ask(&network, &packet, UDP).await.unwrap_err().code(), "ERR_TUNNEL_AUTH");
    stranger.drained().await;
    assert_eq!(stranger.interrupted(), 1);
    assert!(names.asked().is_empty());
}

/// 切网作废在途查询，不论它正在连接出口还是等待应答，原因都一样。
#[tokio::test]
async fn a_network_change_ends_questions_in_flight() {
    let (exit, names) = (Exit::start("exit").await, Names::default());
    let network = network(&[line("plain", "tcp", exit.port)], &names, servers(&["127.0.0.53"]));
    let packet = query("a.test", A, 1);
    for connecting in [true, false] {
        exit.forget();
        exit.hold(connecting.then_some(Step::Accept));
        exit.set(|behaviour| behaviour.resolver = Upstream::Silent);
        let (result, ()) = tokio::join!(ask(&network, &packet, UDP), async {
            if connecting {
                exit.occupied(|sessions| sessions == 1).await;
            } else {
                exit.received(Seen::Body(packet.clone())).await;
            }
            network.network_changed(Some("wired/two".into()));
        });
        let fault = result.unwrap_err();
        assert_eq!((fault.code(), fault.stage.as_deref()), ("ERR_DNS_CHANGED", Some("DNS")), "{connecting}");
        exit.drained().await;
    }
    exit.set(|behaviour| behaviour.resolver = Upstream::Answers);
    assert_eq!(ask(&network, &packet, UDP).await.unwrap(), answer(&packet, 2));
    // 重载规则也让已有的应答失效。
    network.reload_rules().unwrap();
    exit.forget();
    ask(&network, &packet, UDP).await.unwrap();
    assert_eq!(exit.opened().len(), 1);
}

/// 重载规则之后，同一名称按新的规则选择解析位置，不沿用之前的应答。
#[tokio::test]
async fn reloaded_rules_move_a_cached_name() {
    let (exit, names, rules) = (Exit::start("exit").await, Names::default(), Rules::new("moving"));
    rules.write("0", "moving.test");
    let mut options = servers(&["127.0.0.53"]);
    options["policy"] = json!({"mode": "smart"});
    options["rulesFile"] = json!(rules.path());
    let network = network(&[line("plain", "tcp", exit.port)], &names, options);
    let packet = query("moving.test", AAAA, 1);
    for (version, foreign) in [("1", "moving.test"), ("2", "other.test"), ("3", "moving.test")] {
        rules.write(version, foreign);
        network.reload_rules().unwrap();
        let result = ask(&network, &packet, UDP).await;
        if foreign == "moving.test" {
            assert_eq!(result.unwrap(), answer(&packet, 2));
        } else {
            assert_eq!(result.unwrap_err().code(), "ERR_DNS_LOCAL");
        }
    }
    assert_eq!(exit.opened().len(), 2);
}

/// 扩展在等待应答时离开，经出口到解析器的连接随即释放。
#[tokio::test]
async fn an_abandoned_question_releases_the_resolver() {
    let (exit, names) = (Exit::start("exit").await, Names::default());
    exit.set(|behaviour| behaviour.resolver = Upstream::Silent);
    let network = network(&[line("plain", "tcp", exit.port)], &names, servers(&["127.0.0.53"]));
    let packet = query("a.test", A, 1);
    tokio::select! {
        _ = ask(&network, &packet, UDP) => panic!("解析器没有应答"),
        () = exit.received(Seen::Body(packet.clone())) => {}
    }
    exit.drained().await;
    assert_eq!(exit.opened().len(), 1);
}
