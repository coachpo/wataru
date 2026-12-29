//! 链路检查经过真实入口与出口。

#[path = "support/lab.rs"]
mod lab;

use lab::*;
use rustls::{
    ServerConfig, ServerConnection,
    crypto::aws_lc_rs::default_provider,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
};
use serde_json::{Value, json};
use std::{
    future::poll_fn,
    net::SocketAddr,
    pin::pin,
    sync::{Arc, Mutex},
    task::Poll,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use tokio_rustls::TlsAcceptor;
use wataru_base::{Abort, Fault, Target, clock::Tick, ipc, service::listen, sock::reset};
use wataru_client::{
    checks::Checks,
    connection::Local,
    desktop::Desktop,
    fixed,
    open::{Egress, Entry},
    probe::{Outcome, Plan, Report, Runner},
    socks5,
};
use wataru_routing::{Network, Options};
use wataru_tls::{Trust, WebTls};
use wataru_tunnel::Tcp;

async fn serve_entry(lab: &TestEntry) -> (SocketAddr, JoinHandle<()>) {
    let listening = listen("127.0.0.1", 0).await.unwrap();
    let address = listening.address;
    let (entry, checks) = (lab.entry.clone(), lab.checks.clone());
    let task = tokio::spawn(async move {
        loop {
            let accepted = listening.socket.accept().await.unwrap();
            tokio::spawn(admit(entry.clone(), checks.clone(), accepted));
        }
    });
    (address, task)
}

/// 按产品的方式接入：认领检查，检查结束时中止会话。
async fn admit(entry: Arc<Entry>, checks: Checks, (stream, peer): (TcpStream, SocketAddr)) {
    let check = checks.claim(peer, stream.local_addr().unwrap());
    let local = Local { tcp: Tcp::new(stream), peer: peer.to_string(), check: check.clone() };
    let session = dispatch(&entry, local);
    match &check {
        Some(check) => check.supervise(session).await,
        None => session.await,
    }
}

async fn dispatch(entry: &Entry, local: Local) {
    match &entry.target {
        Some(target) => fixed::serve(entry, local, target).await,
        None => socks5::serve(entry, local).await,
    }
}

fn runner(lab: &TestEntry, entry: SocketAddr) -> Runner {
    Runner { checks: lab.checks.clone(), entry, web: WebTls::new(&Trust::bundled()) }
}

fn fixed_plan() -> Value {
    json!({"probeID": "p", "mode": "fixed", "cases": [{"caseID": "c", "protocol": "TCP"}]})
}

/// 等待组件、实际拨号、收到复位时分别是三代组件。结论和日志必须保留拨号的那一代。
#[tokio::test]
async fn checks_keep_the_component_used_to_dial() {
    let helper = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = helper.local_addr().unwrap();
    let profile = json!({
        "routes": [{"id": "line", "kind": "uu", "endpointID": "exit"}], "endpointID": "exit",
        "selectedRouteID": "line", "routePolicy": "locked", "policy": {"mode": "direct"}, "capture": {"mode": "manual"},
    });
    let states = |generation, session| {
        serde_json::from_value(json!([{
            "id": "line", "kind": "uu", "endpointID": "exit", "state": "ready", "componentGeneration": generation,
            "dialHost": address.ip(), "dialPort": address.port(), "identity": "authorized", "session": session,
            "generation": 1, "route": "p2p", "connections": 0,
        }]))
        .unwrap()
    };
    let ((supervisor, mut replies), channel) = ipc::pair().unwrap();
    let (sender, inbox) = ipc::adopt(channel).unwrap();
    let desktop = Desktop::new(sender);
    let mut lab = TestEntry::new(address);
    lab.checks = desktop.checks.clone();
    let entry = Arc::get_mut(&mut lab.entry).unwrap();
    let common = entry.common.clone();
    let options = Options { common, identity: Some(identity(TOKEN)), rules_file: None, notify: None };
    let network = Network::new(serde_json::from_value(profile).unwrap(), states(6, "connecting"), options).unwrap();
    entry.egress = Egress::Network(network.clone());
    entry.target = Some(Target::new("target.test", 443));
    let (local, _task) = serve_entry(&lab).await;
    let listening = tokio::spawn(desktop.listen(inbox, Some(network.clone()), local, true));

    supervisor.send(&json!({"type": "probe", "id": "r", "probe": fixed_plan()}));
    let mut next = async || soon(replies.recv::<Value>()).await.unwrap();
    let local = next().await;
    assert_eq!(local["data"]["stage"], "LOCAL");
    assert!(local["data"].get("routeID").is_none() && local["data"].get("componentGeneration").is_none());
    let waiting = next().await;
    network.update(states(7, "connected"));
    let dialing = next().await;
    let mut stream = soon(helper.accept()).await.unwrap().0;
    soon(stream.read_u8()).await.unwrap();
    network.update(states(8, "reconnecting"));
    reset(stream, false);
    let failed = next().await;
    for (reply, stage, generation) in [(&waiting, "UU", 6), (&dialing, "TCP/TLS", 7), (&failed, "TCP/TLS", 7)] {
        assert_eq!(reply["type"], "probeProgress");
        for item in [&reply["data"], &reply["event"]] {
            assert_eq!(
                json!([item["stage"], item["routeID"], item["componentGeneration"]]),
                json!([stage, "line", generation])
            );
        }
    }
    assert_eq!(failed["data"]["code"], "ECONNRESET");
    assert_eq!(next().await["event"]["kind"], "probe.summary");
    let result = next().await;
    assert_eq!(result["type"], "probeResult");
    assert_eq!(result["data"]["results"], json!([failed["data"]]));
    drop(supervisor);
    soon(listening).await.unwrap();
}

async fn run(runner: &Runner, plan: &Plan, signal: &Abort) -> (Vec<Report>, Vec<String>) {
    let stages = Arc::new(Mutex::new(Vec::new()));
    let seen = stages.clone();
    let report = move |report: &Report| {
        if report.outcome.is_none() {
            seen.lock().unwrap().push(report.stage.to_string());
        }
    };
    let results = soon(runner.run(plan, signal, report)).await;
    let stages = stages.lock().unwrap().clone();
    (results, stages)
}

#[tokio::test]
async fn a_fixed_check_sends_nothing_to_the_target() {
    let exit = TestExit::start(&[]).await;
    let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = Target::new("127.0.0.1", site.local_addr().unwrap().port());
    let long = Duration::from_secs(5);
    let lab = TestEntry::with(exit.address, TOKEN, Some(target), long, long);
    let (entry, _task) = serve_entry(&lab).await;
    let plan = Plan::parse(&fixed_plan(), true).unwrap();
    let (results, stages) = run(&runner(&lab, entry), &plan, &Abort::new()).await;
    assert_eq!((results[0].outcome, results[0].code.as_deref()), (Some(Outcome::Succeeded), None));
    assert_eq!(stages, ["LOCAL", "TCP/TLS", "AUTH", "OPEN/RESULT"]);
    let mut upstream = soon(site.accept()).await.unwrap().0;
    let mut received = Vec::new();
    // 检查结束后礼貌收尾，目标只看到一次正常结束。
    soon(upstream.read_to_end(&mut received)).await.unwrap();
    assert!(received.is_empty());
    drop(upstream);
    exit.drained().await;
    // 检查不进入业务统计，也不留下回执。
    let sample = lab.entry.metrics.as_ref().unwrap().sample();
    assert_eq!((&sample["activeCount"], &sample["recentClosed"]), (&json!(0), &json!([])));
}

/// 目标接通后既不发言也不结束，例如等待客户端先开口的服务。结论不等它，后台收尾也只用到这项检查的期限。
#[tokio::test]
async fn a_silent_target_holds_neither_the_verdict_nor_the_slot() {
    let exit = TestExit::start(&[]).await;
    let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = Target::new("127.0.0.1", site.local_addr().unwrap().port());
    let (long, limit) = (Duration::from_secs(60), Duration::from_secs(3));
    let lab = TestEntry::with(exit.address, TOKEN, Some(target), long, long);
    let (entry, _task) = serve_entry(&lab).await;
    let mut request = fixed_plan();
    request["deadlineMs"] = json!(limit.as_millis() as u64);
    let plan = Plan::parse(&request, true).unwrap();
    let started = Tick::now();
    let (results, _) = run(&runner(&lab, entry), &plan, &Abort::new()).await;
    assert_eq!((results[0].outcome, results[0].code.as_deref()), (Some(Outcome::Succeeded), None));
    assert!(started.elapsed() < limit);
    let mut upstream = soon(site.accept()).await.unwrap().0;
    assert_eq!(soon(upstream.read(&mut [0; 1])).await.unwrap(), 0);
    exit.drained().await;
    // 期限之前一直礼貌等待，到期才放弃。
    assert!((limit..limit * 3).contains(&started.elapsed()), "{:?}", started.elapsed());
    assert_eq!(lab.entry.metrics.as_ref().unwrap().sample()["activeCount"], 0);
}

/// 在固定检查给出结论后、排空任务首次被调度之前越过原期限，不能重新起表。
#[tokio::test]
async fn scheduling_delay_does_not_extend_the_fixed_check_budget() {
    let exit = TestExit::start(&[]).await;
    let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = Target::new("127.0.0.1", site.local_addr().unwrap().port());
    let (long, limit) = (Duration::from_secs(60), Duration::from_secs(3));
    let lab = TestEntry::with(exit.address, TOKEN, Some(target), long, long);
    let (entry, _task) = serve_entry(&lab).await;
    let mut request = fixed_plan();
    request["deadlineMs"] = json!(limit.as_millis() as u64);
    let plan = Plan::parse(&request, true).unwrap();
    let (results, _) = run(&runner(&lab, entry), &plan, &Abort::new()).await;
    assert_eq!(results[0].outcome, Some(Outcome::Succeeded));
    assert_eq!(exit.slots.used(), 1);
    tokio::time::pause();
    tokio::time::advance(limit).await;
    tokio::time::resume();
    tokio::time::timeout(limit / 2, exit.drained()).await.expect("排空又获得了一份检查期限");
    let total = lab.entry.metrics.as_ref().unwrap().sample();
    assert_eq!([&total["activeCount"], &total["upBytes"], &total["downBytes"]], [0, 0, 0]);
    assert_eq!(total["recentClosed"], json!([]));
}

#[tokio::test]
async fn failures_are_attributed_to_the_entrys_own_report() {
    let exit = TestExit::start(&[]).await;
    let unused = {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap().port()
    };
    let long = Duration::from_secs(5);
    let refused = TestEntry::with(exit.address, TOKEN, Some(Target::new("127.0.0.1", unused)), long, long);
    let denied = TestEntry::with(exit.address, &"A".repeat(43), Some(Target::new("127.0.0.1", 1)), long, long);
    let down = TestEntry::with(([127, 0, 0, 1], unused).into(), TOKEN, Some(Target::new("127.0.0.1", 1)), long, long);
    for (lab, stage, code, result, retryable) in [
        (refused, "OPEN/RESULT", "ERR_TARGET", Some(5), false),
        (denied, "AUTH", "ERR_TUNNEL_AUTH", None, false),
        (down, "TCP/TLS", "ECONNREFUSED", None, true),
    ] {
        let (entry, _task) = serve_entry(&lab).await;
        let plan = Plan::parse(&fixed_plan(), true).unwrap();
        let (results, _) = run(&runner(&lab, entry), &plan, &Abort::new()).await;
        let report = &results[0];
        assert_eq!((report.stage.as_ref(), report.code.as_deref()), (stage, Some(code)));
        assert_eq!((report.result_byte, report.retryable), (result, Some(retryable)));
        assert_eq!(report.outcome, Some(Outcome::Failed));
    }
}

/// 入口可能在检查侧得知连接成功之前就已失败并复位。原因仍以入口的报告为准，不能误报为本地入口不可达。
#[tokio::test]
async fn an_immediate_failure_is_still_attributed_to_the_entry() {
    let unused = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
    let long = Duration::from_secs(5);
    let lab = TestEntry::with(unused, TOKEN, Some(Target::new("127.0.0.1", 1)), long, long);
    let listening = listen("127.0.0.1", 0).await.unwrap();
    let (runner, plan) = (runner(&lab, listening.address), Plan::parse(&fixed_plan(), true).unwrap());
    let signal = Abort::new();
    let mut running = pin!(runner.run(&plan, &signal, |_| {}));
    // 检查侧发出连接后不再运行，直到入口完成认领、报告和复位。
    assert!(poll_fn(|cx| Poll::Ready(running.as_mut().poll(cx).is_pending())).await);
    let accepted = soon(listening.socket.accept()).await.unwrap();
    soon(admit(lab.entry.clone(), lab.checks.clone(), accepted)).await;
    let report = soon(running).await.remove(0);
    assert_eq!((report.stage.as_ref(), report.code.as_deref()), ("TCP/TLS", Some("ECONNREFUSED")));
    assert_eq!((report.outcome, report.retryable), (Some(Outcome::Failed), Some(true)));
}

/// 分项已到期，计时任务还没恢复轮询。接入侧不能重新获得一次完整的建链期限。
#[tokio::test]
async fn a_late_check_never_opens_the_fixed_target() {
    let exit = TestExit::start(&[]).await;
    let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = Target::new("127.0.0.1", site.local_addr().unwrap().port());
    let long = Duration::from_secs(30);
    let lab = TestEntry::with(exit.address, TOKEN, Some(target), long, long);
    let listening = listen("127.0.0.1", 0).await.unwrap();
    let mut request = fixed_plan();
    request["deadlineMs"] = 1_000.into();
    let plan = Plan::parse(&request, true).unwrap();
    let (runner, signal) = (runner(&lab, listening.address), Abort::new());
    let mut running = pin!(runner.run(&plan, &signal, |_| {}));
    assert!(poll_fn(|cx| Poll::Ready(running.as_mut().poll(cx).is_pending())).await);
    let accepted = soon(listening.socket.accept()).await.unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::time::resume();
    tokio::select! {
        () = soon(admit(lab.entry.clone(), lab.checks.clone(), accepted)) => {}
        _ = site.accept() => panic!("到期的检查仍然提交了 OPEN"),
    }
    assert_eq!(soon(running).await[0].code.as_deref(), Some("ETIMEDOUT"));
}

/// 报告第一步时就被撤销的检查不能再连接本地入口。
#[tokio::test(start_paused = true)]
async fn cancelling_at_local_never_starts_the_connection() {
    let listening = listen("127.0.0.1", 0).await.unwrap();
    let runner = Runner { checks: Checks::default(), entry: listening.address, web: WebTls::new(&Trust::bundled()) };
    let plan = Plan::parse(&fixed_plan(), true).unwrap();
    let signal = Abort::new();
    let stop = signal.clone();
    let cancel = move |report: &Report| {
        if report.outcome.is_none() {
            assert_eq!(report.stage, "LOCAL");
            stop.abort(Fault::aborted("取消"));
        }
    };
    let results = runner.run(&plan, &signal, cancel).await;
    assert_eq!(results[0].outcome, Some(Outcome::Cancelled));
    assert!(tokio::time::timeout(Duration::from_secs(1), listening.socket.accept()).await.is_err());
}

/// 迟到的接入也必须被认作检查，不能当成业务去拨号。
#[tokio::test]
async fn cancelling_before_the_entry_accepts_never_dials() {
    let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let long = Duration::from_secs(5);
    let lab = TestEntry::with(site.local_addr().unwrap(), TOKEN, Some(Target::new("127.0.0.1", 1)), long, long);
    let listening = listen("127.0.0.1", 0).await.unwrap();
    let plan = Plan::parse(&fixed_plan(), true).unwrap();
    let signal = Abort::new();
    let runner = runner(&lab, listening.address);
    let mut running = pin!(runner.run(&plan, &signal, |_| {}));
    // 发出本地连接后立刻取消，入口还没有开始接入。
    assert!(poll_fn(|cx| Poll::Ready(running.as_mut().poll(cx).is_pending())).await);
    signal.abort(Fault::aborted("取消"));
    let results = soon(running).await;
    assert_eq!((results[0].outcome, results[0].code.as_deref()), (Some(Outcome::Cancelled), Some("ABORT_ERR")));
    let (stream, peer) = soon(listening.socket.accept()).await.unwrap();
    let check = lab.checks.claim(peer, stream.local_addr().unwrap()).expect("仍应认得这条检查");
    // 认领后立即派发，不给后台清理登记的任务先执行的机会。
    soon(check.supervise(async { panic!("已取消的检查不能启动入口会话") })).await;
}

#[tokio::test]
async fn an_exhausted_budget_is_a_timeout_and_later_cases_do_not_start() {
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let long = Duration::from_secs(5);
    let lab = TestEntry::with(silent.local_addr().unwrap(), TOKEN, Some(Target::new("127.0.0.1", 1)), long, long);
    let (entry, _task) = serve_entry(&lab).await;
    let mut request = fixed_plan();
    request["deadlineMs"] = 2_000.into();
    let plan = Plan::parse(&request, true).unwrap();
    let (results, _) = run(&runner(&lab, entry), &plan, &Abort::new()).await;
    assert_eq!((results[0].stage.as_ref(), results[0].code.as_deref()), ("TCP/TLS", Some("ETIMEDOUT")));
    let cancelled = Abort::new();
    cancelled.abort(Fault::aborted("取消"));
    assert!(run(&runner(&lab, entry), &plan, &cancelled).await.0.is_empty());
}

#[test]
fn requests_that_could_reach_the_wrong_service_are_refused() {
    let case = |protocol: &str, url: &str| json!({"caseID": protocol, "protocol": protocol, "url": url});
    let quick = |case: Value| json!({"probeID": "p", "mode": "quick", "cases": [case]});
    for accepted in ["https://example.test/", &format!("https://{}/", "test.".repeat(51))] {
        assert!(Plan::parse(&quick(case("CONNECT", accepted)), false).is_ok(), "{accepted}");
    }
    for (request, fixed) in [
        (quick(case("CONNECT", "https://example.test/")), true),
        (fixed_plan(), false),
        (quick(case("CONNECT", "http://example.test/")), false),
        (quick(case("CONNECT", "https:/example.test/")), false),
        (quick(case("CONNECT", "https:///example.test/")), false),
        (quick(case("CONNECT", "https://user@example.test/")), false),
        (quick(case("CONNECT", "https://example.test:0/")), false),
        (quick(case("CONNECT", "https://example.test/ a")), false),
        (quick(case("CONNECT", "https://example.test\\a")), false),
        // 出口用一个字节记录域名长度，要按规范化之后的写法核对。
        (quick(case("CONNECT", &format!("https://{}a/", "test.".repeat(51)))), false),
        (quick(case("CONNECT", &format!("https://{}a/", "é.".repeat(32)))), false),
        (quick(case("CONNECT", &format!("https://{}a/", "%C3%A9.".repeat(32)))), false),
        (quick(case("HTTP", "http://example.test/")), false),
        (json!({"probeID": "", "mode": "quick", "cases": [case("CONNECT", "https://example.test/")]}), false),
        (json!({"probeID": "p", "mode": "full", "cases": [case("CONNECT", "https://a.test/")]}), false),
        (
            json!({"probeID": "p", "mode": "fixed", "cases": [{"caseID": "c", "protocol": "TCP", "url": "http://a.test"}]}),
            true,
        ),
    ] {
        assert_eq!(Plan::parse(&request, fixed).err().expect("应当拒绝").code(), "ERR_PROBE_CONFIG", "{request}");
    }
}

/// 完整检查中 SOCKS5 一项的请求。其余两项只用来满足校验，得到第一项的结论后就停止。
fn socks_plan(url: &str, expected: &str, deadline: Duration) -> Plan {
    let one = |protocol: &str, url: &str| json!({"caseID": protocol, "protocol": protocol, "url": url});
    let mut request = json!({"probeID": "p", "mode": "full", "deadlineMs": deadline.as_millis() as u64, "cases": [
        one("SOCKS5", url), one("HTTP", "http://unused.test/"), one("CONNECT", "https://unused.test/"),
    ]});
    request["cases"][0]["expectedText"] = expected.into();
    Plan::parse(&request, false).unwrap()
}

async fn socks_check(runner: &Runner, plan: &Plan) -> Report {
    let signal = Abort::new();
    let stop = signal.clone();
    let report = move |report: &Report| {
        if report.outcome.is_some() {
            stop.abort(Fault::aborted("到此为止"));
        }
    };
    let mut results = soon(runner.run(plan, &signal, report)).await;
    assert_eq!(results.len(), 1);
    results.remove(0)
}

/// 读到请求头结束。
async fn request_head(stream: &mut (impl AsyncRead + Unpin)) -> String {
    let mut request = Vec::new();
    while !request.ends_with(b"\r\n\r\n") {
        request.push(stream.read_u8().await.unwrap());
    }
    String::from_utf8(request).unwrap()
}

/// 使用公开夹具证书的网站，名称是 localhost。
fn website() -> Arc<ServerConfig> {
    let certificate = CertificateDer::from_pem_slice(&pem("tls-server.pem")).unwrap();
    let key = PrivateKeyDer::from_pem_slice(&pem("tls-server-key.pem")).unwrap();
    let config = ServerConfig::builder_with_provider(Arc::new(default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certificate], key)
        .unwrap();
    Arc::new(config)
}

fn pem(name: &str) -> Vec<u8> {
    std::fs::read(format!("{FIXTURES}/{name}")).unwrap()
}

/// 有些站点回答完就断开 TCP，不发 TLS 结束告警。正文是否完整由分帧判断，不能一概当成错误。
#[tokio::test]
async fn https_sites_may_leave_without_closing_tls() {
    let acceptor = TlsAcceptor::from(website());
    let exit = TestExit::start(&["--max-connections=1"]).await;
    let site = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let url = format!("https://localhost:{}/", site.local_addr().unwrap().port());
    for (answer, outcome, status) in [
        ("HTTP/1.1 200 OK\r\n\r\nneedle", None, Some(200)),
        ("HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\nneedle", Some("ERR_INCOMPLETE_RESPONSE"), Some(200)),
        ("", Some("ECONNRESET"), None),
    ] {
        let lab = TestEntry::new(exit.address);
        let (entry, _task) = serve_entry(&lab).await;
        let (acceptor, site) = (acceptor.clone(), site.clone());
        let served = tokio::spawn(async move {
            let mut stream = acceptor.accept(site.accept().await.unwrap().0).await.unwrap();
            request_head(&mut stream).await;
            stream.write_all(answer.as_bytes()).await.unwrap();
            stream.flush().await.unwrap();
        });
        let web = WebTls::new(&Trust::from_pem(&pem("tls-ca.pem")));
        let runner = Runner { checks: lab.checks.clone(), entry, web };
        let result = socks_check(&runner, &socks_plan(&url, "needle", Duration::from_secs(5))).await;
        assert_eq!((result.code.as_deref(), result.http_status), (outcome, status), "{answer}");
        assert_eq!(result.stage, "RESPONSE");
        soon(served).await.unwrap();
        exit.drained().await;
    }
}

/// 检查得出失败结论时，目标可能还有字节没有送到。连接仍要正常结束，否则出口会把隧道记为被截断。
#[tokio::test]
async fn a_failed_site_still_sees_an_orderly_end() {
    let handshake = |hello: &[u8]| {
        let mut tls = ServerConnection::new(website()).unwrap();
        tls.read_tls(&mut &hello[..]).unwrap();
        tls.process_new_packets().unwrap();
        let mut flight = Vec::new();
        while tls.wants_write() {
            tls.write_tls(&mut flight).unwrap();
        }
        flight
    };
    let garbage = |_: &[u8]| b"nonsense\r\n\r\nand more than that".to_vec();
    let oversized = |_: &[u8]| format!("HTTP/1.1 200 OK\r\nX: {}\r\n\r\n", "a".repeat(20_000)).into_bytes();
    let exit = TestExit::start(&["--max-connections=1"]).await;
    type Answer = dyn Fn(&[u8]) -> Vec<u8>;
    for (scheme, answer, code) in [
        ("https", &handshake as &Answer, "UNABLE_TO_VERIFY_LEAF_SIGNATURE"),
        ("http", &garbage, "HPE_INVALID_CONSTANT"),
        ("http", &oversized, "HPE_HEADER_OVERFLOW"),
    ] {
        let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("{scheme}://localhost:{}/", site.local_addr().unwrap().port());
        let lab = TestEntry::new(exit.address);
        let (entry, _task) = serve_entry(&lab).await;
        let (runner, plan) = (runner(&lab, entry), socks_plan(&url, "", Duration::from_secs(5)));
        let served = async {
            let mut stream = site.accept().await.unwrap().0;
            let mut opening = vec![0; 16 * 1024];
            let count = stream.read(&mut opening).await.unwrap();
            let bytes = answer(&opening[..count]);
            // 末尾一段晚到，此时检查侧已经得出结论。
            let (head, tail) = bytes.split_at(bytes.len() - 12);
            stream.write_all(head).await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            stream.write_all(tail).await.unwrap();
            stream.read_to_end(&mut Vec::new()).await
        };
        let (result, ended) = soon(async { tokio::join!(socks_check(&runner, &plan), served) }).await;
        assert_eq!((result.stage.as_ref(), result.code.as_deref()), ("RESPONSE", Some(code)));
        assert!(ended.is_ok(), "{code}: 目标看到了复位");
        exit.drained().await;
    }
}

/// 目标已经应答但正文停住。结论是超时，同时保留状态码，让用户看出目标其实有回应。
#[tokio::test]
async fn an_answer_that_stalls_keeps_its_status() {
    let exit = TestExit::start(&[]).await;
    let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://127.0.0.1:{}/", site.local_addr().unwrap().port());
    let lab = TestEntry::new(exit.address);
    let (entry, _task) = serve_entry(&lab).await;
    let _served = tokio::spawn(async move {
        let mut stream = site.accept().await.unwrap().0;
        request_head(&mut stream).await;
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npartial").await.unwrap();
        std::future::pending::<()>().await;
    });
    let result = socks_check(&runner(&lab, entry), &socks_plan(&url, "", Duration::from_secs(3))).await;
    assert_eq!((result.stage.as_ref(), result.code.as_deref()), ("RESPONSE", Some("ETIMEDOUT")));
    assert_eq!((result.outcome, result.http_status), (Some(Outcome::Failed), Some(200)));
    exit.drained().await;
}

/// 应答已经读完、正在等站点关闭连接时撤销，不能再等满收尾期限。
#[tokio::test]
async fn cancelling_while_a_site_lingers_is_immediate() {
    let exit = TestExit::start(&[]).await;
    let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://127.0.0.1:{}/", site.local_addr().unwrap().port());
    let lab = TestEntry::new(exit.address);
    let (entry, _task) = serve_entry(&lab).await;
    let (left, leaving) = tokio::sync::oneshot::channel();
    let _served = tokio::spawn(async move {
        let mut stream = site.accept().await.unwrap().0;
        request_head(&mut stream).await;
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await.unwrap();
        // 检查侧已经结束写侧，说明它读完了应答，正在等站点关闭。
        assert_eq!(stream.read(&mut [0; 1]).await.unwrap(), 0);
        left.send(()).unwrap();
        std::future::pending::<()>().await;
    });
    let (plan, signal) = (socks_plan(&url, "", Duration::from_secs(8)), Abort::new());
    let runner = runner(&lab, entry);
    let (results, cancelled) = soon(async {
        tokio::join!(runner.run(&plan, &signal, |_| {}), async {
            leaving.await.unwrap();
            signal.abort(Fault::aborted("取消"));
            Tick::now()
        })
    })
    .await;
    assert!(cancelled.elapsed() < Duration::from_secs(1), "{:?}", cancelled.elapsed());
    assert_eq!((results.len(), results[0].outcome), (1, Some(Outcome::Cancelled)));
    assert_eq!((results[0].code.as_deref(), results[0].http_status), (Some("ABORT_ERR"), Some(200)));
    exit.drained().await;
}

/// SOCKS5 检查完整走一遍：协商、请求、读完正文、状态与内容核对。
#[tokio::test]
async fn proxied_checks_read_the_whole_answer() {
    let exit = TestExit::start(&["--max-connections=1"]).await;
    let site = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let port = site.local_addr().unwrap().port();
    let extra = "a".repeat(16 * 1024);
    let oversized = format!("HTTP/1.1 200 OK\r\nX-Extra: {extra}\r\n\r\n");
    let trailed =
        format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nok\r\n0\r\nX-Extra: {extra}\r\n\r\n");
    for (answer, expected, outcome) in [
        (oversized.as_str(), "", Some("HPE_HEADER_OVERFLOW")),
        (trailed.as_str(), "", Some("ERR_INCOMPLETE_RESPONSE")),
        ("HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nxx needle", "needle", None),
        ("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nxx", "needle", Some("ERR_BODY_MISMATCH")),
        ("HTTP/1.1 404 No\r\nContent-Length: 0\r\n\r\n", "", Some("ERR_HTTP_STATUS")),
        ("HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\nneedle", "needle", Some("ERR_INCOMPLETE_RESPONSE")),
        ("", "", Some("ECONNRESET")),
        ("HTTP/1.1 200 OK\r\nContent-Length: 1, 2\r\n\r\n", "", Some("HPE_INVALID_CONTENT_LENGTH")),
    ] {
        let lab = TestEntry::new(exit.address);
        let (entry, _task) = serve_entry(&lab).await;
        let served = {
            let (site, answer) = (site.clone(), answer.to_owned());
            tokio::spawn(async move {
                let mut stream = site.accept().await.unwrap().0;
                let request = request_head(&mut stream).await;
                // 应答头超限时检查侧会提前离开。
                let _ = stream.write_all(answer.as_bytes()).await;
                request
            })
        };
        let plan = socks_plan(&format!("http://127.0.0.1:{port}/a?b=1#c"), expected, Duration::from_secs(5));
        let result = socks_check(&runner(&lab, entry), &plan).await;
        assert_eq!(result.code.as_deref(), outcome, "{answer}");
        assert_eq!(result.stage, "RESPONSE");
        let request = soon(served).await.unwrap();
        assert!(request.starts_with("GET /a?b=1 HTTP/1.1\r\n"), "{request}");
        assert!(request.contains(&format!("\r\nHost: 127.0.0.1:{port}\r\n")));
        // 下一项开始前已经释放唯一的出口名额。
        exit.drained().await;
    }
}
