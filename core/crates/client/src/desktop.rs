//! 与监管者之间的消息：状态采样、线路更新、链路检查。

use crate::{
    checks::Checks,
    events::{Publisher, event},
    metrics::{Metrics, target_error},
    probe::{Outcome, Plan, Report, Runner},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
};
use tokio::sync::oneshot;
use uuid::Uuid;
use wataru_base::{
    Abort, Fault, Result,
    ipc::{Receiver, Sender},
    profile::RouteStatus,
};
use wataru_routing::Network;
use wataru_tls::{Trust, WebTls};
use wataru_tunnel::{Tunnel, link::Observer};

/// 监管者经父子通道发来的消息。
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum Message {
    Routes {
        states: Vec<RouteStatus>,
    },
    /// 对 `refreshOutside` 的应答，没有 `states` 表示采样失败。
    Outside {
        id: String,
        states: Option<Vec<RouteStatus>>,
    },
    Sample {
        id: Value,
    },
    Probe {
        id: Value,
        probe: Value,
    },
    CancelProbe {
        id: Value,
    },
    #[serde(rename_all = "camelCase")]
    NetworkChanged {
        id: Value,
        #[serde(rename = "networkID")]
        network_id: Option<String>,
    },
    ClearLearning {
        id: Value,
    },
    ReloadRules {
        id: Value,
    },
}

/// 入口与监管者的连接。
pub struct Desktop {
    sender: Sender,
    pub metrics: Arc<Metrics>,
    pub checks: Checks,
    /// `refreshOutside` 的结果，成功时选路已经采用新的状态。
    outside: Mutex<HashMap<String, Sample>>,
    running: Mutex<HashMap<String, Abort>>,
}

struct Sample {
    tunnel: Observer,
    reply: oneshot::Sender<bool>,
}

/// 采样等不到应答时，撤销请求也必须释放会话引用。
struct Registration<'a> {
    desktop: &'a Desktop,
    id: &'a str,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.desktop.outside.lock().expect("采样登记锁").remove(self.id);
    }
}

impl Desktop {
    pub fn new(sender: Sender) -> Arc<Self> {
        let metrics = Metrics::new(Publisher::new(sender.clone()));
        Arc::new(Self {
            sender,
            metrics,
            checks: Checks::default(),
            outside: Mutex::default(),
            running: Mutex::default(),
        })
    }

    pub fn send(&self, message: &Value) {
        self.sender.send(message);
    }

    /// 启动失败：监管者据此区分端口占用、配置错误等原因，不解析日志。
    pub async fn startup_failed(&self, fault: &Fault) {
        let code = if fault.code().is_empty() { "ERR_CONFIG" } else { fault.code() };
        self.send(&json!({"type": "startupError", "code": code}));
        self.sender.flushed().await;
    }

    /// 请监管者核对本次 IP 会话实际使用的拨号端点，等到选路已经采用本次采样。
    pub(crate) async fn refresh_outside(&self, tunnel: &Tunnel) -> Result<()> {
        let id = Uuid::new_v4().to_string();
        let (reply, answer) = oneshot::channel();
        let sample = Sample { tunnel: tunnel.observer(), reply };
        self.outside.lock().expect("采样登记锁").insert(id.clone(), sample);
        let _registration = Registration { desktop: self, id: &id };
        self.send(&json!({"type": "refreshOutside", "id": id, "peer": tunnel.peer()}));
        if answer.await.unwrap_or_default() {
            return Ok(());
        }
        Err(Fault::new("ERR_OUTSIDE", "无法确认传输线路的路由排除项"))
    }

    pub fn dropped(&self, count: u64) {
        self.metrics.publish(event(json!({
            "source": "client", "level": "WARN", "kind": "client.dropped", "stage": "LOCAL",
            "message": "连接数已达上限", "count": count,
        })));
    }

    pub fn logs_skipped(&self, count: u64) {
        self.metrics.publish(event(json!({
            "source": "client", "level": "WARN", "kind": "log.gap",
            "message": "日志背压期间部分输出被跳过", "count": count,
        })));
    }

    /// 处理消息直到监管者断开。`entry` 是入口可连接的地址，`fixed` 表示固定 TCP 映射。
    pub async fn listen(
        self: Arc<Self>,
        mut messages: Receiver,
        network: Option<Arc<Network>>,
        entry: SocketAddr,
        fixed: bool,
    ) {
        while let Some(message) = messages.recv::<Message>().await {
            match (message, &network) {
                (Message::Sample { id }, _) => self.sample(&id, network.as_deref()),
                (Message::Probe { id, probe }, _) => self.clone().start_probe(id, probe, entry, fixed),
                (Message::CancelProbe { id }, _) => {
                    if let Some(signal) = self.running.lock().expect("检查登记锁").get(&id.to_string()) {
                        signal.abort(Fault::aborted("检查已取消"));
                    }
                }
                (Message::Outside { id, states }, network) => {
                    // 驱动可能已公布 END，而激活任务还没恢复轮询，不能只看应答是否有人等待。
                    let sample = self.outside.lock().expect("采样登记锁").remove(&id);
                    let Some(Sample { tunnel, reply }) = sample else { continue };
                    if reply.is_closed() || !tunnel.packet_active() {
                        continue;
                    }
                    let adopted = states.zip(network.as_ref()).map(|(states, network)| network.update(states));
                    let _ = reply.send(adopted.is_some());
                }
                (Message::Routes { states }, Some(network)) => network.update(states),
                (Message::NetworkChanged { id, network_id }, Some(network)) => {
                    network.network_changed(network_id);
                    self.updated(&id, Ok(()));
                }
                (Message::ClearLearning { id }, Some(network)) => {
                    network.clear_learning();
                    self.updated(&id, Ok(()));
                }
                (Message::ReloadRules { id }, Some(network)) => self.updated(&id, network.reload_rules()),
                (_, None) => {}
            }
        }
        self.outside.lock().expect("采样登记锁").clear();
    }

    fn sample(&self, id: &Value, network: Option<&Network>) {
        let mut metrics = self.metrics.sample();
        metrics.extend(network.map(Network::sample).unwrap_or_default());
        self.send(&json!({"type": "metrics", "id": id, "metrics": metrics}));
    }

    fn updated(&self, id: &Value, result: Result<()>) {
        self.send(&match result {
            Ok(()) => json!({"type": "updated", "id": id, "data": {}}),
            Err(fault) => {
                let code = if fault.code().is_empty() { "ERR_POLICY" } else { fault.code() };
                json!({"type": "updated", "id": id, "error": {"code": code, "message": fault.to_string()}})
            }
        });
    }

    fn start_probe(self: Arc<Self>, id: Value, request: Value, entry: SocketAddr, fixed: bool) {
        let signal = Abort::new();
        let key = id.to_string();
        self.running.lock().expect("检查登记锁").insert(key.clone(), signal.clone());
        tokio::spawn(async move {
            match Plan::parse(&request, fixed) {
                Ok(plan) => self.run_probe(&id, &plan, &signal, entry).await,
                Err(fault) => self.send(&json!({
                    "type": "probeResult", "id": id,
                    "error": {"code": fault.code(), "message": "无法执行链路检查"},
                })),
            }
            self.running.lock().expect("检查登记锁").remove(&key);
        });
    }

    async fn run_probe(self: &Arc<Self>, id: &Value, plan: &Plan, signal: &Abort, entry: SocketAddr) {
        let runner = Runner { checks: self.checks.clone(), entry, web: WebTls::new(&site_trust()) };
        // 确定性的分项进度随应答通道交付，监管者按同一份外层状态归因进度与日志。
        let (desktop, request) = (self.clone(), id.clone());
        let progress = move |report: &Report| {
            let event = probe_event(report);
            desktop.send(&json!({"type": "probeProgress", "id": request, "data": report, "event": event}));
        };
        let results = runner.run(plan, signal, progress).await;
        // 结论与检查应答一起交付，不因普通事件拥塞而丢失。
        self.send(&json!({"type": "event", "event": probe_summary(plan, &results, signal.is_aborted())}));
        self.send(&json!({"type": "probeResult", "id": id, "data": {"probeID": plan.id, "results": results}}));
    }
}

/// 检查目标是普通网站，与出口身份使用的信任无关。
fn site_trust() -> Trust {
    #[cfg(feature = "fixture-site")]
    return Trust::from_pem(include_bytes!("../../../test/fixtures/tls-ca.pem"));
    #[cfg(not(feature = "fixture-site"))]
    Trust::bundled()
}

fn probe_event(report: &Report) -> Map<String, Value> {
    let (level, kind, message) = match report.outcome {
        None => ("INFO", "probe.stage", "正在检查链路"),
        Some(Outcome::Failed) => ("ERROR", "probe.failed", report.result_byte.map_or("检查失败", target_error)),
        Some(Outcome::Succeeded) => ("INFO", "probe.succeeded", "检查通过"),
        Some(Outcome::Cancelled) => ("INFO", "probe.cancelled", "检查已取消"),
    };
    event(json!({
        "source": "probe", "probeID": report.probe_id, "caseID": report.case_id, "protocol": report.protocol,
        "routeID": report.route_id, "componentGeneration": report.component_generation,
        "stage": report.stage, "code": report.code, "resultByte": report.result_byte,
        "elapsedMs": report.elapsed_ms, "httpStatus": report.http_status,
        "level": level, "kind": kind, "message": message,
    }))
}

/// 汇总不属于任何分项。中途取消仍以计划的分项数作分母，不能只统计已完成的项目。
fn probe_summary(plan: &Plan, results: &[Report], cancelled: bool) -> Map<String, Value> {
    let total = plan.case_count();
    let passed = results.iter().filter(|report| report.outcome == Some(Outcome::Succeeded)).count();
    let title = match plan.mode.as_str() {
        "fixed" => "固定目标建链检查",
        "full" => "完整检查",
        _ => "快速检查",
    };
    let (outcome, level, label) = match () {
        () if cancelled => (Outcome::Cancelled, "WARN", "已取消"),
        () if passed == total => (Outcome::Succeeded, "INFO", "通过"),
        () => (Outcome::Failed, "ERROR", "未通过"),
    };
    event(json!({
        "source": "probe", "kind": "probe.summary", "probeID": plan.id, "passedCount": passed, "totalCount": total,
        "level": level, "outcome": outcome, "message": format!("{title}{label} · {passed}/{total}"),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::support::{PATIENCE, against_raw};
    use wataru_base::ipc::{adopt, pair};
    use wataru_tls::Protocol;

    #[tokio::test]
    async fn a_late_outside_reply_cannot_confirm_the_next_ip_session() {
        let ((sender, inbox), channel) = pair().unwrap();
        let (supervisor, mut requests) = adopt(channel).unwrap();
        let desktop = Desktop::new(sender);
        let (tunnel, _peer) = against_raw(Protocol::Packet, PATIENCE).await;
        let listening = tokio::spawn(desktop.clone().listen(inbox, None, tunnel.peer(), false));
        let previous = tokio::select! {
            _ = desktop.refresh_outside(&tunnel) => panic!("尚未收到第一份应答"),
            request = requests.recv::<Value>() => request.unwrap(),
        };
        assert_eq!(previous["peer"], json!(tunnel.peer()));
        assert!(desktop.outside.lock().unwrap().is_empty(), "放弃等待后仍保留采样登记");
        let next = desktop.refresh_outside(&tunnel);
        tokio::pin!(next);
        let current = tokio::select! {
            _ = &mut next => panic!("尚未收到第二份应答"),
            request = requests.recv::<Value>() => request.unwrap(),
        };
        assert_ne!(previous["id"], current["id"]);
        supervisor.send(&json!({"type": "outside", "id": previous["id"]}));
        supervisor.send(&json!({"type": "sample", "id": "barrier"}));
        tokio::select! {
            biased;
            _ = &mut next => panic!("错误采用了第一份应答"),
            reply = requests.recv::<Value>() => assert_eq!(reply.unwrap()["id"], "barrier"),
        }
        supervisor.send(&json!({"type": "outside", "id": current["id"]}));
        assert_eq!(next.await.unwrap_err().code(), "ERR_OUTSIDE");
        drop(supervisor);
        listening.await.unwrap();
    }
}
