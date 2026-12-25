//! 与独立运行的出口互通。
//!
//! 出口由调用者启动，可以是原版 5.0.0。它使用公开夹具证书和全 9 的 32 字节凭据，并能连接
//! `127.0.0.53:53` 上按 `messages::answer` 应答的 TCP 解析器。运行方式：
//!
//! `EXIT_PORT=端口 cargo test -p twinferry-routing --test routing -- --ignored`

use crate::{
    messages::{A, AAAA, answer, query},
    support::*,
};
use serde_json::json;
use twinferry_base::Abort;
use twinferry_dns::{Context, Transport};
use twinferry_routing::Purpose;
use twinferry_tunnel::packet::Request;

#[tokio::test]
#[ignore = "需要独立启动的出口"]
async fn an_external_exit_serves_business_and_dns() {
    let port = std::env::var("EXIT_PORT").unwrap().parse().unwrap();
    let (site, names) = (Site::start().await, Names::default());
    let network = network(
        &[line("plain", "tcp", port)],
        &names,
        // 没有解析器监听第一个地址，出口会明确拒绝。
        json!({"dnsServers": ["127.0.0.54", "127.0.0.53"], "capture": {"mode": "transparent", "dnsProxy": true}}),
    );
    bind(&network);
    let probed = settled(&network, "plain", |route| route.get("udp").is_some()).await;
    // 旧出口只支持 TCP，协商确认后不给出健康结论。
    let legacy = probed.get("healthy").is_none();
    assert_eq!(probed["stage"], if legacy { "TCP/TLS" } else { "AUTH" });

    let destination = target(LOCAL, site.port);
    let watch = Recorder::default();
    for purpose in [Purpose::Fixed, Purpose::Check] {
        let ready = open(&network, &destination, purpose, &watch).await.unwrap();
        assert_eq!(soon(exchange(&ready.channel, "body")).await.as_deref(), Ok("direct"));
    }
    assert_eq!(site.bodies(), [b"body", b"body"]);
    let used = sample(&network, "plain");
    assert_eq!((&used["healthy"], &used["stage"], &used["udp"]), (&json!(true), &json!("OPEN/RESULT"), &probed["udp"]));

    for id in 0..64 {
        let packet = query(&format!("q{id}.test"), if id % 2 == 1 { AAAA } else { A }, id);
        let protocol = if id % 4 < 2 { Transport::Udp } else { Transport::Tcp };
        let context = Context { host: "192.0.2.1", port: 53, protocol, app: None, component: None };
        let reply = soon(network.answer_dns(&packet, &context, &Abort::new())).await;
        assert_eq!(reply.unwrap(), answer(&packet, 2));
    }
    assert!(names.asked().is_empty());

    if legacy {
        let request = Request::Udp(destination.target.clone());
        let fault = soon(network.datagrams(&request, &target("a.test", 7), &Abort::new(), &watch)).await.err().unwrap();
        assert_eq!((fault.code(), fault.stage.as_deref()), ("ERR_TUNNEL_CAPABILITY", Some("TCP/TLS")));
    }
}
