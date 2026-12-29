//! 链路检查中的 HTTP 与 CONNECT 项经过真实入口与出口。

#[path = "support/lab.rs"]
mod lab;
#[path = "support/http.rs"]
mod support;

use lab::*;
use serde_json::json;
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use support::*;
use tokio::task::JoinHandle;
use wataru_base::{Abort, Fault, service::listen};
use wataru_client::{
    connection::Local,
    http,
    probe::{Outcome, Plan, Report, Runner},
    socks5,
};
use wataru_tls::{Trust, WebTls};
use wataru_tunnel::Tcp;

/// 按产品的方式接入：认领检查，再由首字节区分协议。
async fn serve_entry(lab: &TestEntry) -> (SocketAddr, JoinHandle<()>) {
    let listening = listen("127.0.0.1", 0).await.unwrap();
    let address = listening.address;
    let (entry, checks) = (lab.entry.clone(), lab.checks.clone());
    let task = tokio::spawn(async move {
        loop {
            let (stream, peer) = listening.socket.accept().await.unwrap();
            let check = checks.claim(peer, stream.local_addr().unwrap()).expect("只有检查会连接");
            let local = Local { tcp: Tcp::new(stream), peer: peer.to_string(), check: Some(check.clone()) };
            let entry = entry.clone();
            tokio::spawn(async move {
                let session = async {
                    match local.tcp.first().await {
                        Ok(Some(socks5::VERSION)) => socks5::serve(&entry, local).await,
                        _ => http::serve(entry, local).await,
                    }
                };
                check.supervise(session).await;
            });
        }
    });
    (address, task)
}

/// 完整检查。HTTP 一项访问 `url`，另外两项都访问 `refused`，那里没有人监听。
fn plan(url: &str, refused: u16, status: u16) -> Plan {
    let request = json!({"probeID": "p", "mode": "full", "cases": [
        {"caseID": "socks", "protocol": "SOCKS5", "url": format!("http://127.0.0.1:{refused}/")},
        {"caseID": "http", "protocol": "HTTP", "url": url, "expectedStatus": status},
        {"caseID": "connect", "protocol": "CONNECT", "url": format!("https://127.0.0.1:{refused}/")},
    ]});
    Plan::parse(&request, false).unwrap()
}

/// 运行一轮检查，返回结论和 HTTP 一项经过的阶段。
async fn run(lab: &TestEntry, entry: SocketAddr, plan: &Plan, signal: &Abort) -> (Vec<Report>, Vec<String>) {
    let runner = Runner { checks: lab.checks.clone(), entry, web: WebTls::new(&Trust::bundled()) };
    let stages = Arc::new(Mutex::new(Vec::new()));
    let seen = stages.clone();
    let report = move |report: &Report| {
        if report.case_id == "http" && report.outcome.is_none() {
            seen.lock().unwrap().push(report.stage.to_string());
        }
    };
    let results = soon(runner.run(plan, signal, report)).await;
    let stages = stages.lock().unwrap().clone();
    (results, stages)
}

/// 出口只有一个名额。前一项必须正常结束隧道，下一项才能建链，无论目标的应答是否完整。
#[tokio::test]
async fn http_checks_finish_their_tunnel_before_the_next_one() {
    let exit = TestExit::start(|config| config.common.max_connections = 1).await;
    let refused = unused_port().await;
    for (response, status, code, seen) in [
        ("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok", 200, None, Some(200)),
        // 目标自己返回的 502 与入口生成的不同。
        ("HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n", 502, None, Some(502)),
        ("HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nprefix", 200, Some("ERR_INCOMPLETE_RESPONSE"), None),
        ("", 200, Some("ERR_INCOMPLETE_RESPONSE"), None),
        ("nonsense\r\n\r\n", 200, Some("ERR_INCOMPLETE_RESPONSE"), None),
    ] {
        let origin = Origin::start().await;
        let lab = patient(exit.address);
        let (entry, _task) = serve_entry(&lab).await;
        let plan = plan(&origin.url("/check"), refused, status);
        let signal = Abort::new();
        let answering = async {
            let (mut site, head) = origin.request().await;
            assert!(head.starts_with(&format!("GET {} HTTP/1.1\r\n", origin.url("/check"))), "{head}");
            site.send(response).await;
            // 应答不完整时，结束的方式仍是正常关闭。
            if code.is_some() {
                site.finish().await;
            }
            site.ends(Ended::Fin).await;
        };
        let ((results, stages), ()) = tokio::join!(run(&lab, entry, &plan, &signal), answering);
        assert_eq!(stages, ["LOCAL", "TCP/TLS", "AUTH", "OPEN/RESULT", "RESPONSE"]);
        let report = &results[1];
        assert_eq!((report.stage.as_ref(), report.code.as_deref(), report.http_status), ("RESPONSE", code, seen));
        for other in [&results[0], &results[2]] {
            // 名额已经释放，失败的原因是目标本身。
            assert_eq!((other.code.as_deref(), other.result_byte), (Some("ERR_TARGET"), Some(5)));
        }
        exit.drained().await;
        // 检查不进入业务统计，也不留下回执。
        let sample = lab.entry.metrics.sample();
        assert_eq!((&sample["activeCount"], &sample["recentClosed"]), (&json!(0), &json!([])));
    }
}

/// 网址太长在本机就会被拒绝，不能误报成目标的响应头过大。
#[tokio::test]
async fn an_oversized_address_is_refused_locally() {
    let exit = TestExit::start(|_| {}).await;
    let origin = Origin::start().await;
    let lab = patient(exit.address);
    let (entry, _task) = serve_entry(&lab).await;
    let plan = plan(&origin.url(&format!("/{}", "a".repeat(17_000))), unused_port().await, 200);
    let (results, stages) = run(&lab, entry, &plan, &Abort::new()).await;
    assert_eq!(stages, ["LOCAL"]);
    let report = &results[1];
    assert_eq!((report.stage.as_ref(), report.code.as_deref()), ("LOCAL", Some("HPE_HEADER_OVERFLOW")));
    assert_eq!(report.http_status, None);
    origin.untouched().await;
}

/// 出口迟迟不结束时有界回收，不改变已经得出的结论。
#[tokio::test]
async fn a_lingering_exit_does_not_change_the_verdict() {
    let mut gateway = Gateway::start(LONG).await;
    let lab = patient(gateway.address);
    let (entry, _task) = serve_entry(&lab).await;
    let plan = plan("http://h.test/", 1, 200);
    let answering = async {
        gateway.next().await.refuse(5).await;
        let mut session = gateway.next().await;
        session.grant();
        session.until("\r\n\r\n").await;
        session.send(answer("ok"));
        let started = Instant::now();
        // 检查先正常结束自己的写侧，等不到对端结束才取消。
        assert_eq!(soon(session.tunnel.read()).await, Ok(None));
        soon(session.tunnel.failed()).await;
        assert!(started.elapsed() >= Duration::from_secs(1), "{:?}", started.elapsed());
        gateway.next().await.refuse(5).await;
    };
    let signal = Abort::new();
    let ((results, _), ()) = tokio::join!(run(&lab, entry, &plan, &signal), answering);
    assert_eq!((results[1].outcome, results[1].http_status), (Some(Outcome::Succeeded), Some(200)));
}

#[tokio::test]
async fn cancelling_a_check_releases_its_tunnel() {
    let mut gateway = Gateway::start(LONG).await;
    let lab = patient(gateway.address);
    let (entry, _task) = serve_entry(&lab).await;
    let plan = plan("http://h.test/", 1, 200);
    let signal = Abort::new();
    let answering = async {
        gateway.next().await.refuse(5).await;
        let mut session = gateway.next().await;
        session.grant();
        session.until("\r\n\r\n").await;
        signal.abort(Fault::aborted("取消"));
        session.cancelled().await;
    };
    let ((results, _), ()) = tokio::join!(run(&lab, entry, &plan, &signal), answering);
    assert_eq!(results.len(), 2);
    assert_eq!((results[1].outcome, results[1].code.as_deref()), (Some(Outcome::Cancelled), Some("ABORT_ERR")));
}
