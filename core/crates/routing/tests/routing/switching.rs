//! 换配置时新旧业务各走哪条路。每个用例都核对没有选中的出口确实没有收到业务。

use crate::{
    dns::{UDP, ask},
    messages::{A, answer, query},
    support::*,
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::net::UdpSocket;
use wataru_base::{Abort, Fault, Result};
use wataru_config::Plan;
use wataru_routing::{Candidate, Datagrams, Destination, LineID, Purpose, Router};
use wataru_tunnel::packet::Request;

const LIMIT: Duration = Duration::from_secs(20);

async fn prepare(router: &Router, plan: Plan, lines: &[Line]) -> Result<Candidate> {
    soon(router.prepare(plan, states(lines), true, &Abort::new(), LIMIT)).await
}

/// 切到 `lines` 的首条线路，要求它通过认证。
async fn switch(router: &Router, lines: &[Line], options: Value) {
    let candidate = prepare(router, plan(lines, options), lines).await.unwrap();
    router.commit(candidate);
}

fn line_id(line: &Line) -> LineID {
    LineID { route_id: line.id.into(), number: 0 }
}

/// 两个身份不同的出口，各有一条线路。
struct Pair {
    near: Exit,
    far: Exit,
    names: Names,
    setup: Setup,
}

impl Pair {
    async fn start() -> Self {
        let far = Exit::with("far", "tls-server.pem", [5; 32], 0).await;
        let names = Names::default();
        let mut setup = Setup::new(&names);
        let token = wataru_base::config::Token::new([5; 32]);
        setup.options.identities.insert("other".into(), wataru_tunnel::open::Identity { token, ..identity() });
        Self { near: Exit::start("near").await, far, names, setup }
    }

    fn near(&self) -> Line {
        line("near", "tcp", self.near.port)
    }

    fn far(&self) -> Line {
        line("far", "tcp", self.far.port).at("other")
    }

    /// 默认走 `near`。
    fn router(&self, options: Value) -> Arc<Router> {
        let lines = [self.near()];
        let router = self.setup.start(plan(&lines, options), states(&lines));
        bind(&router);
        router
    }

    fn released(&self) -> Vec<LineID> {
        self.setup.released.lock().unwrap().clone()
    }
}

#[tokio::test]
async fn only_new_business_moves_and_open_streams_finish_where_they_are() {
    let pair = Pair::start().await;
    let router = pair.router(json!({}));
    let watch = Recorder::default();
    let long = open(&router, &target("long.test", 443), Purpose::Business, &watch).await.unwrap().hand_over().unwrap();
    assert_eq!(router.generation(), 1);
    switch(&router, &[pair.far()], json!({})).await;
    assert_eq!((router.generation(), &router.sample()["generation"]), (2, &json!(2)));

    let (reply, watch) = post(&router, &target("new.test", 443), "new").await;
    assert_eq!((reply.unwrap().as_str(), &watch.path()["endpointID"]), ("far", &json!("other")));
    // 旧连接占着旧线路，宿主还不能停止它的组件。
    assert_eq!(pair.released(), []);
    assert_eq!(exchange(&long, "still here").await.unwrap(), "near");
    drop(long);
    eventually(|| pair.released() == [line_id(&pair.near())]).await;
    assert_eq!(pair.near.opened(), ["long.test:443"]);
    assert_eq!(pair.far.opened(), ["new.test:443"]);
    assert_eq!(router.lines(), [line_id(&pair.far())]);
}

/// 候选没有通过认证之前什么都没有发生。原因要指明是哪条线路，凭据错误不能说成线路不通。
#[tokio::test]
async fn a_candidate_that_fails_leaves_the_current_path_alone() {
    let pair = Pair::start().await;
    let router = pair.router(json!({}));
    let (closed, stranger) = (Closed::new(), Exit::with("stranger", "tls-server.pem", [6; 32], 0).await);
    for (port, code, stage) in [(closed.port, "ECONNREFUSED", "TCP/TLS"), (stranger.port, "ERR_TUNNEL_AUTH", "AUTH")] {
        let line = line("broken", "tcp", port).at("other");
        let lines = [line];
        let fault = prepare(&router, plan(&lines, json!({})), &lines).await.err().unwrap();
        assert_eq!((fault.code(), fault.stage.as_deref()), (code, Some(stage)));
        assert_eq!(fault.route_id.as_deref(), Some("broken"));
        assert_eq!(router.generation(), 1);
        assert_eq!(post(&router, &target("kept.test", 443), "x").await.0.unwrap(), "near");
        eventually(|| pair.released().pop() == Some(line_id(&lines[0]))).await;
    }
    assert_eq!(stranger.business(), []);
    assert_eq!(pair.near.opened().len(), 2);
}

/// 准备途中可以放弃，也有期限。
#[tokio::test]
async fn waiting_for_a_candidate_is_bounded_and_can_be_cancelled() {
    let pair = Pair::start().await;
    let router = pair.router(json!({}));
    pair.far.hold(Step::Auth);
    let lines = [pair.far()];
    let signal = Abort::new();
    let late = router.prepare(plan(&lines, json!({})), states(&lines), true, &signal, Duration::from_millis(50));
    assert_eq!(soon(late).await.err().unwrap().code(), "ETIMEDOUT");
    let preparing = router.prepare(plan(&lines, json!({})), states(&lines), true, &signal, LIMIT);
    let leaving = async {
        pair.far.occupied(|sessions| sessions > 0).await;
        signal.abort(Fault::aborted("用户取消"));
    };
    let (result, ()) = tokio::join!(soon(preparing), leaving);
    assert_eq!(result.err().unwrap().to_string(), "用户取消");
    assert_eq!(router.generation(), 1);
    assert_eq!(pair.far.business(), []);
}

/// 还没有访问目标的请求改走新路径，应用看不到失败。原来的出口没有得知目标。
#[tokio::test]
async fn a_request_that_has_not_reached_its_target_is_decided_again() {
    for step in [Step::Accept, Step::Auth] {
        let pair = Pair::start().await;
        let router = pair.router(json!({}));
        pair.near.probed(1).await;
        pair.near.hold(step);
        let destination = target("waiting.test", 443);
        let switching = async {
            pair.near.occupied(|sessions| sessions > 0).await;
            switch(&router, &[pair.far()], json!({})).await;
        };
        let ((reply, watch), ()) = tokio::join!(post(&router, &destination, "once"), switching);
        assert_eq!(reply.unwrap(), "far", "{step:?}");
        let routes: Vec<_> = watch.paths().into_iter().filter_map(|path| path.route_id).collect();
        assert_eq!((routes.first().unwrap().as_str(), routes.last().unwrap().as_str()), ("near", "far"));
        pair.near.hold(None);
        pair.near.drained().await;
        assert_eq!(pair.near.business(), [], "{step:?}");
        assert_eq!(pair.far.opened(), ["waiting.test:443"]);
    }
}

/// 目标可能已经收到连接，不能再从另一条路提交一次。
#[tokio::test]
async fn a_submitted_request_is_answered_by_the_path_that_submitted_it() {
    let pair = Pair::start().await;
    let router = pair.router(json!({}));
    pair.near.probed(1).await;
    pair.near.hold(Step::Request);
    let destination = target("submitted.test", 443);
    let switching = async {
        pair.near.received(Seen::Open("submitted.test:443".into())).await;
        switch(&router, &[pair.far()], json!({})).await;
        pair.near.hold(None);
    };
    let ((reply, _), ()) = tokio::join!(post(&router, &destination, "once"), switching);
    assert_eq!(reply.unwrap(), "near");
    assert_eq!(pair.near.business().iter().filter(|seen| matches!(seen, Seen::Open(_))).count(), 1);
    assert_eq!(pair.far.business(), []);
    // 旧快照的结果不写进新快照。
    assert!(!router.sample().contains_key("activeRouteID"));
}

/// 从本机直连切到出口：卡在拨号上的直连改走出口，不必等到超时。切回直连同理。
#[tokio::test]
async fn unfinished_direct_dials_follow_the_selection() {
    let pair = Pair::start().await;
    let blackhole = Blackhole::start().await;
    let lines = [pair.near()];
    let router = pair.setup.start(plan(&lines, json!({"direct": true})), Vec::new());
    bind(&router);
    let destination = target("stuck.test", blackhole.port);
    let switching = async {
        pair.names.wait_asked("stuck.test").await;
        switch(&router, &lines, json!({})).await;
    };
    let ((reply, watch), ()) = tokio::join!(post(&router, &destination, "once"), switching);
    assert_eq!(reply.unwrap(), "near");
    let actions: Vec<_> = watch.paths().into_iter().map(|path| json!(path.action)).collect();
    assert_eq!((&actions[0], actions.last().unwrap()), (&json!("direct"), &json!("proxy")));

    let site = Site::start().await;
    pair.near.forget();
    router.commit(prepare(&router, plan(&[], json!({"direct": true})), &[]).await.unwrap());
    assert_eq!(post(&router, &target("local.test", site.port), "near").await.0.unwrap(), "direct");
    assert_eq!((pair.near.business(), site.bodies()), (vec![], vec![b"near".to_vec()]));
}

/// 学习到的去向只对得出它的那份配置有效。
#[tokio::test]
async fn conclusions_do_not_outlive_their_snapshot() {
    let pair = Pair::start().await;
    let router = pair.router(json!({"policy": {"mode": "auto"}, "connectMs": 4000}));
    let destination = target("unreachable.test", 9);
    assert_eq!(post(&router, &destination, "x").await.0.unwrap(), "near");
    assert_eq!(router.sample()["learned"].as_array().unwrap().len(), 1);
    let kept = settled(&router, "near", healthy).await;
    assert_eq!(kept["id"], "near");
    switch(&router, &[pair.far()], json!({"policy": {"mode": "auto"}, "connectMs": 4000})).await;
    let sample = Value::Object(router.sample());
    assert_eq!(sample["learned"], json!([]));
    let routes: Vec<_> = sample["routes"].as_array().unwrap().iter().map(|route| &route["id"]).collect();
    assert_eq!(routes, ["far"]);
}

/// 一个出口解析得到的应答只能由它自己复用：切到另一个出口要重新查询，切回来也从头开始。
#[tokio::test]
async fn answers_are_never_reused_across_exits() {
    let pair = Pair::start().await;
    let options = json!({"dnsServers": ["127.0.0.53"], "capture": {"mode": "transparent", "dnsProxy": true}});
    let router = pair.router(options.clone());
    let question = query("shared.test", A, 7);
    let counts = || [&pair.near, &pair.far].map(|exit| exit.opened().len());
    for _ in 0..2 {
        assert_eq!(ask(&router, &question, UDP).await.unwrap(), answer(&question, 2));
    }
    assert_eq!(counts(), [1, 0], "同一个出口复用应答");
    switch(&router, &[pair.far()], options.clone()).await;
    assert_eq!(ask(&router, &question, UDP).await.unwrap(), answer(&question, 2));
    assert_eq!(counts(), [1, 1]);
    switch(&router, &[pair.near()], options.clone()).await;
    assert_eq!(ask(&router, &question, UDP).await.unwrap(), answer(&question, 2));
    assert_eq!(counts(), [2, 1]);
    // 本机直连时查询交还原来的解析器，两个出口都收不到。
    let mut local = options;
    local["direct"] = json!(true);
    let lines = [pair.near()];
    router.commit(prepare(&router, plan(&lines, local), &lines).await.unwrap());
    assert_eq!(ask(&router, &question, UDP).await.unwrap_err().code(), "ERR_DNS_LOCAL");
    assert_eq!((counts(), pair.names.asked()), ([2, 1], vec![]));
}

fn udp_request(destination: &Destination) -> Request {
    Request::Udp(destination.target.clone())
}

/// 数据报会话还要承载之后的新报文：新配置不再允许原来的路径就必须结束，仍然允许的不受影响。
#[tokio::test]
async fn datagram_sessions_are_checked_against_the_new_snapshot() {
    let pair = Pair::start().await;
    let capture = json!({"capture": {"mode": "transparent"}});
    let router = pair.router(capture.clone());
    let site = UdpSocket::bind((LOCAL, 0)).await.unwrap();
    let destination = from_app("app", "peer.test", site.local_addr().unwrap().port());
    let begin = async || {
        let request = udp_request(&destination);
        soon(router.datagrams(&request, &destination, &Abort::new(), &Recorder::default())).await.unwrap()
    };
    let Datagrams::Session { tunnel, .. } = begin().await else { panic!("应当经过出口") };
    // 只改规则，默认出口不变。
    let mut options = capture.clone();
    options["policy"] = json!({"mode": "proxy", "rules": [
        {"id": "other", "type": "domain", "value": "unrelated.test", "action": "direct"},
    ]});
    switch(&router, &[pair.near()], options).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(tunnel.failure().is_none());
    switch(&router, &[pair.far()], capture.clone()).await;
    assert_eq!(soon(tunnel.failed()).await.code(), "ERR_NETWORK_CHANGED");

    // 换成本机直连，再换回来。
    let mut local = capture.clone();
    local["direct"] = json!(true);
    let candidate = prepare(&router, plan(&[pair.far()], local), &[pair.far()]).await.unwrap();
    router.commit(candidate);
    let Datagrams::Direct { permit, .. } = begin().await else { panic!("应当直连") };
    assert!(tokio::time::timeout(Duration::from_millis(50), permit.revoked()).await.is_err());
    switch(&router, &[pair.far()], capture).await;
    assert_eq!(soon(permit.revoked()).await.code(), "ERR_NETWORK_CHANGED");
}

/// 同名线路换了参数，新旧两组参数各自独立：旧组件的状态不能写进新快照。
#[tokio::test]
async fn an_edited_line_is_not_confused_with_its_former_self() {
    let pair = Pair::start().await;
    let old = line("same", "cloudflare", pair.near.port);
    let new = line("same", "cloudflare", pair.far.port).at("other");
    let numbered = |line: &Line, number: u64| line.status(json!({"line": number}));
    let router = pair.setup.start(plan(std::slice::from_ref(&old), json!({})), vec![numbered(&old, 1)]);
    bind(&router);
    let open_stream = open(&router, &target("long.test", 443), Purpose::Business, &Recorder::default()).await.unwrap();
    let signal = Abort::new();
    let preparing =
        router.prepare(plan(std::slice::from_ref(&new), json!({})), vec![numbered(&new, 2)], true, &signal, LIMIT);
    let candidate = soon(preparing).await.unwrap();
    router.commit(candidate);
    // 旧组件此时退出。
    router.update(vec![old.status(json!({"line": 1, "state": "backoff"})), numbered(&new, 2)]);
    assert_eq!(sample(&router, "same")["state"], "ready");
    assert_eq!(post(&router, &target("new.test", 443), "x").await.0.unwrap(), "far");
    drop(open_stream);
    eventually(|| pair.released() == [LineID { route_id: "same".into(), number: 1 }]).await;
}

/// 拒绝的目标既不直连也不代理，本机也不解析它的名称。
#[tokio::test]
async fn rejected_targets_are_never_contacted() {
    let pair = Pair::start().await;
    let rules = json!([{"id": "no", "type": "suffix", "value": "blocked.test", "action": "reject"}]);
    for direct in [false, true] {
        let lines = [pair.near()];
        let options = json!({"direct": direct, "policy": {"mode": "auto", "rules": rules}});
        let router = pair.setup.start(plan(&lines, options), states(&lines));
        bind(&router);
        let watch = Recorder::default();
        let destination = target("a.blocked.test", 443);
        let fault = open(&router, &destination, Purpose::Business, &watch).await.err().unwrap();
        assert_eq!(
            (fault.code(), fault.stage.as_deref(), fault.status),
            ("ERR_POLICY_REJECT", Some("POLICY"), Some(2))
        );
        assert_eq!((&watch.path()["action"], &watch.path()["ruleID"]), (&json!("reject"), &json!("no")));
        let request = udp_request(&destination);
        let refused = soon(router.datagrams(&request, &destination, &Abort::new(), &watch)).await.err().unwrap();
        assert_eq!(refused.code(), "ERR_POLICY_REJECT");
    }
    assert_eq!((pair.names.asked(), pair.near.business()), (vec![], vec![]));
}

/// 选择本机直连时不读取闲置出口的身份，也不为它建立连接。只有写明要代理的规则才会用到它。
#[tokio::test]
async fn an_idle_exit_costs_nothing() {
    let pair = Pair::start().await;
    let site = Site::start().await;
    let setup = Setup::new(&pair.names);
    let mut options = setup.options.clone();
    options.identities.clear();
    let setup = Setup { options, ..setup };
    let lines = [pair.near()];
    let endpoints = json!([{"id": "exit", "serverName": "localhost", "tokenFile": "/missing/token"}]);
    let router = setup.start(plan(&lines, json!({"direct": true, "endpoints": endpoints})), Vec::new());
    bind(&router);
    assert_eq!(router.sample()["routes"], json!([]));
    let (reply, watch) = post(&router, &target("local.test", site.port), "x").await;
    assert_eq!((reply.unwrap().as_str(), &watch.path()["reason"]), ("direct", &json!("默认出口 · 本机直连")));
    assert_eq!(pair.near.sessions(), 0);

    let forced = json!([{"id": "must", "type": "domain", "value": "forced.test", "action": "proxy"}]);
    let candidate = plan(&lines, json!({"direct": true, "endpoints": endpoints, "policy": {"rules": forced}}));
    let fault = prepare(&router, candidate, &lines).await.err().unwrap();
    assert!(fault.to_string().contains("/missing/token"), "{fault}");
    assert_eq!(router.generation(), 1);
}
