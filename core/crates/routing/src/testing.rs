//! 单元测试共用的线路配置与观察者。不建立真实连接。

use crate::{Options, Path, Watch, connect::Wanted, lease::Leases, selection::Selection};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use wataru_base::{Abort, clock::Tick, config::Token};
use wataru_config::{Configuration, Plan, RouteStatus};
use wataru_policy::Action;
use wataru_tls::{ClientTls, Trust};
use wataru_tunnel::open::Identity;

fn merge(base: Value, extra: Value) -> Value {
    let (Value::Object(mut base), Value::Object(extra)) = (base, extra) else { panic!("需要对象") };
    base.extend(extra);
    base.into()
}

/// `lines` 是 `[标识, 类型, 出口]` 的列表，出口省略时为 `exit`。首条为所选线路。`options` 并入配置，其中的
/// `routePolicy` 是所选出口的线路策略。
pub fn plan(lines: &Value, mut options: Value) -> Plan {
    let lines = lines.as_array().unwrap();
    let owner = |line: &Value| line[2].as_str().unwrap_or("exit").to_owned();
    let route = |line: &Value| {
        let mut route = json!({"id": line[0], "endpointID": owner(line), "kind": line[1]});
        let extra = match line[1].as_str().unwrap() {
            "uu" => json!({"uu": {"deviceID": "device", "exitHost": "127.0.0.1", "exitPort": 57723}}),
            "cloudflare" => json!({"cloudflare": {"hostname": "exit.example.com"}}),
            _ => json!({"dialHost": "127.0.0.1", "dialPort": 1}),
        };
        route.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        route
    };
    let mut owners: Vec<_> = lines.iter().map(owner).collect();
    owners.dedup();
    let policy = options.as_object_mut().unwrap().shift_remove("routePolicy").unwrap_or(json!("automatic"));
    // 其他出口的线路只有规则点名才会用到。
    let named = lines.iter().filter(|line| owner(line) != owner(&lines[0]));
    let rule = |line: &Value| json!({"id": line[0], "type": "domain", "value": "named.test", "action": "proxy", "routeID": line[0]});
    let base = json!({
        "version": 2, "inbound": {"listenPort": 0},
        "endpoints": owners.iter().map(|id| json!({"id": id})).collect::<Vec<_>>(),
        "routes": lines.iter().map(route).collect::<Vec<_>>(),
        "selection": {"direct": false, "routeID": lines[0][0], "policy": policy},
        "policy": {"mode": "proxy", "rules": named.map(rule).collect::<Vec<_>>()},
    });
    Plan::new(Configuration::parse(merge(base, options)).unwrap()).unwrap()
}

/// 已就绪的线路状态。出口为 `exit`，端口为 1。
pub fn status(id: &str, kind: &str, options: Value) -> RouteStatus {
    let session = json!({
        "session": "connected", "identity": "authorized", "generation": 1, "route": "p2p", "connections": 0,
    });
    let base = json!({
        "id": id, "endpointID": "exit", "kind": kind, "componentGeneration": 1, "state": "ready",
        "dialHost": "127.0.0.1", "dialPort": 1,
    });
    let base = if kind == "uu" { merge(base, session) } else { base };
    serde_json::from_value(merge(base, options)).unwrap()
}

pub fn identity() -> Identity {
    Identity { name: "localhost".into(), tls: ClientTls::new(&Trust::bundled()), token: Token::new([7; 32]) }
}

/// 尚未得到线路状态的选路。
pub fn unreported(plan: Plan) -> Selection {
    let identities: HashMap<_, _> = plan.endpoints().map(|endpoint| (endpoint.id.clone(), identity())).collect();
    let options = Options { identities, network_id: None, ..Options::default() };
    let leases = Leases::new(Arc::new(|_| {}));
    let lines = plan.routes().iter().map(|route| leases.take(crate::LineID { route_id: route.id.clone(), number: 0 }));
    let lines = lines.collect();
    Selection::new(plan, &options, &[], lines).unwrap()
}

/// 全部线路都已就绪，端口依次为 1、2、3……。`options` 见 [`plan`]，另可用 `networkID` 指定网络。
pub fn selection(lines: Value, mut options: Value) -> Selection {
    let network = options.as_object_mut().unwrap().shift_remove("networkID");
    let selection = unreported(plan(&lines, options));
    if let Some(network) = network {
        selection.change_network(network.as_str().map(str::to_owned));
    }
    let states = (1..).zip(lines.as_array().unwrap()).map(|(port, line)| {
        let options = json!({"dialPort": port, "endpointID": line[2].as_str().unwrap_or("exit")});
        status(line[0].as_str().unwrap(), line[1].as_str().unwrap(), options)
    });
    selection.update(states.collect());
    selection
}

pub fn wanted<'a>(signal: &'a Abort, limit: Duration, watch: &'a Recorder) -> Wanted<'a> {
    let path = Path {
        action: Action::Proxy,
        reason: "测试".into(),
        rule_id: None,
        endpoint_id: None,
        route_id: None,
        component_generation: None,
        app: None,
        capture: None,
    };
    Wanted { path, signal, deadline: Tick::now() + limit, adopt: true, watch }
}

/// 记录报告过的阶段和去向。
#[derive(Clone, Default)]
pub struct Recorder(Arc<Mutex<(Vec<&'static str>, Vec<Path>)>>);

impl Recorder {
    pub fn stages(&self) -> Vec<&'static str> {
        self.0.lock().unwrap().0.clone()
    }

    pub fn paths(&self) -> Vec<Path> {
        self.0.lock().unwrap().1.clone()
    }
}

impl Watch for Recorder {
    fn stage(&self, stage: &'static str) {
        self.0.lock().unwrap().0.push(stage);
    }

    fn path(&self, path: Path) {
        self.0.lock().unwrap().1.push(path);
    }
}
