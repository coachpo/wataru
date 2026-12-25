//! 单元测试共用的线路配置与观察者。不建立真实连接。

use crate::{Path, Watch, connect::Wanted, selection::Selection};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use twinferry_base::{
    Abort,
    clock::Tick,
    config::{Common, HEARTBEAT, STALL, Token},
    profile::{Network, RouteStatus},
};
use twinferry_policy::Action;
use twinferry_tls::{ClientTls, Trust};
use twinferry_tunnel::open::Identity;

fn merge(base: Value, extra: Value) -> Value {
    let (Value::Object(mut base), Value::Object(extra)) = (base, extra) else { panic!("需要对象") };
    base.extend(extra);
    base.into()
}

/// `lines` 是 `[标识, 类型]` 的列表，首条为所选线路，都属于出口 `exit`。
pub fn profile(lines: &Value, options: Value) -> Network {
    let route =
        |line: &Value| json!({"id": line[0], "endpointID": line[2].as_str().unwrap_or("exit"), "kind": line[1]});
    let lines = lines.as_array().unwrap();
    let base = json!({
        "routes": lines.iter().map(route).collect::<Vec<_>>(), "endpointID": "exit", "selectedRouteID": lines[0][0],
        "routePolicy": "automatic", "policy": {"mode": "proxy"}, "capture": {"mode": "manual"},
    });
    serde_json::from_value(merge(base, options)).unwrap()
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

pub fn common() -> Common {
    Common {
        host: "127.0.0.1".into(),
        port: 0,
        connect: Duration::from_secs(15),
        heartbeat: HEARTBEAT,
        stall: STALL,
        max_connections: 0,
    }
}

/// 全部线路都已就绪，端口依次为 1、2、3……
pub fn selection(lines: Value, options: Value) -> Selection {
    let selection = Selection::new(&profile(&lines, options), &common(), Some(identity()), None).unwrap();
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
