//! 受控制台监管的入口：运行配置、状态采样、热切换、线路和链路检查都经父子通道进行。

use super::{describe, mismatched, resolvers::system_resolvers};
use crate::shell::{self, Parent, until_stopped};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    net::IpAddr,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::sync::oneshot;
use uuid::Uuid;
use wataru_base::{Abort, Fault, Result, events::event};
use wataru_client::{
    Bridge, Engine, Host, IpSession, Listening, Prepared, Settings,
    metrics::target_error,
    probe::{Outcome, Plan, Report},
};
use wataru_config::{Configuration, RouteStatus};
use wataru_process::{
    Signals,
    ipc::{Receiver, Sender},
    startup,
};
use wataru_routing::LineID;
use wataru_tls::{BridgeIdentity, Trust};

/// 监管者在入口启动后发来的运行配置，先于其他消息。
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum Setup {
    #[serde(rename_all = "camelCase")]
    Configure {
        configuration: Value,
        states: Vec<RouteStatus>,
        rules_file: Option<PathBuf>,
        #[serde(rename = "networkID")]
        network_id: Option<String>,
        /// 上一代本机桥的端口。沿用它，扩展的配置才继续有效。
        bridge_port: Option<u16>,
        bridge_identity: Option<BridgeIdentity>,
    },
}

/// 监管者发来的消息。带 `id` 的都有应答，以 `updated`、`metrics` 等同一标识返回。
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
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
        id: String,
    },
    Probe {
        id: String,
        probe: Value,
    },
    /// 准备一份配置，完成后以 `prepared` 应答，等待 `Commit`。
    Prepare {
        id: String,
        configuration: Value,
        states: Vec<RouteStatus>,
        #[serde(default)]
        reload: bool,
        limit_ms: u64,
    },
    /// 让准备好的配置生效，以 `applied` 应答。
    Commit {
        id: String,
    },
    /// 确认一份配置的默认出口能用，不让它生效。
    Check {
        id: String,
        configuration: Value,
        states: Vec<RouteStatus>,
        limit_ms: u64,
    },
    /// 放弃同一标识的检查或准备。
    Cancel {
        id: String,
    },
    Disconnect {
        id: String,
        #[serde(rename = "tunnelID")]
        tunnel_id: String,
    },
    NetworkChanged {
        id: String,
        #[serde(rename = "networkID")]
        network_id: Option<String>,
    },
    ClearLearning {
        id: String,
    },
    ReloadRules {
        id: String,
    },
}

/// 由监管者管理传输组件的宿主。
struct Shell {
    sender: Sender,
    samples: Samples,
}

/// 等待监管者答复的外层采样，键为请求标识。
#[derive(Clone, Default)]
struct Samples(Arc<Mutex<HashMap<String, Sample>>>);

struct Sample {
    session: IpSession,
    /// 采样的结果，成功时选路已经采用新的状态。
    reply: oneshot::Sender<bool>,
}

/// 采样等不到应答时，撤销请求也必须释放会话引用。
struct Registration<'a> {
    samples: &'a Samples,
    id: &'a str,
}

impl Samples {
    fn pending(&self) -> MutexGuard<'_, HashMap<String, Sample>> {
        self.0.lock().expect("采样登记锁")
    }

    /// 答复一次采样。会话可能已经结束，而装载路由的一方还没恢复轮询，不能只看应答是否有人等待。
    fn answer(&self, id: &str, adopt: impl FnOnce() -> bool) {
        let Some(Sample { session, reply }) = self.pending().remove(id) else { return };
        if !reply.is_closed() && session.is_active() {
            let _ = reply.send(adopt());
        }
    }
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.samples.pending().remove(self.id);
    }
}

impl Host for Shell {
    fn system_resolvers(&self) -> Vec<IpAddr> {
        system_resolvers()
    }

    fn refresh_outside(&self, session: IpSession) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        Box::pin(async move {
            let id = Uuid::new_v4().to_string();
            let (reply, answer) = oneshot::channel();
            // 监管者核对本次会话实际使用的拨号端点。
            let request = json!({"type": "refreshOutside", "id": id, "peer": session.peer()});
            self.samples.pending().insert(id.clone(), Sample { session, reply });
            let _registration = Registration { samples: &self.samples, id: &id };
            self.sender.send(&request);
            if answer.await.unwrap_or_default() {
                return Ok(());
            }
            Err(Fault::new("ERR_OUTSIDE", "无法确认传输线路的路由排除项"))
        })
    }

    fn connected(&self, route_id: &str, dial_port: u16) {
        self.sender.send(&json!({"type": "connected", "routeID": route_id, "dialPort": dial_port}));
    }

    fn released(&self, line: &LineID) {
        self.sender.send(&json!({"type": "released", "line": line.number}));
    }
}

struct Desktop {
    parent: Parent,
    engine: Engine,
    samples: Samples,
    /// 正在进行的检查和准备。
    running: Mutex<HashMap<String, Abort>>,
    /// 已经准备好、等待提交的配置。
    prepared: Mutex<Option<(String, Prepared)>>,
}

pub async fn run(args: Vec<String>, parent: Parent, mut messages: Receiver) -> Result<()> {
    shell::guard();
    parent.report_skipped_logs("client");
    match start(args, &parent, &mut messages).await {
        Ok(None) => Ok(()),
        Ok(Some((desktop, signals))) => {
            let listening = desktop.clone().listen(messages);
            let disconnected = tokio::spawn(listening);
            let stop = desktop.engine.stop();
            until_stopped(signals, Some(async { drop(disconnected.await) }), stop).await
        }
        Err(fault) => {
            parent.startup_failed(&fault).await;
            Err(fault)
        }
    }
}

/// 启动期间监管者断开时返回 `None`。
async fn start(args: Vec<String>, parent: &Parent, messages: &mut Receiver) -> Result<Option<(Arc<Desktop>, Signals)>> {
    // 命令行只由旧版监管者给出，它随后发来的配置也是旧格式。
    if !args.is_empty() {
        return Err(mismatched());
    }
    // 监管者在交出配置之前断开，说明启动已被撤销。
    let setup = messages.recv().await.ok_or_else(|| Fault::aborted("启动已撤销"))?;
    let Setup::Configure { configuration, states, rules_file, network_id, bridge_port, bridge_identity } = setup;
    let bridge = bridge_identity.map(|identity| Bridge { identity, port: bridge_port.unwrap_or_default() });
    let settings = Settings {
        lines: states,
        rules_file,
        network_id,
        bridge,
        sites: site_trust(),
        ..Settings::new(Configuration::parse(configuration)?)
    };
    let samples = Samples::default();
    let engine = Engine::new(Shell { sender: parent.sender.clone(), samples: samples.clone() }, settings)?;
    tokio::spawn(parent.clone().forward(engine.subscribe(), "client"));
    let Some(started) = startup(parent.supervised, Some(messages), engine.start()).await else { return Ok(None) };
    let Listening { address, .. } = started?;
    let signals = Signals::watch();
    let configuration = engine.configuration();
    let egress = if configuration.selection.direct { "本机直连" } else { "按配置选路" };
    describe(&configuration, &address, egress);
    if let Some(bridge) = engine.bridge() {
        parent.sender.send(&json!({"type": "bridge", "bridge": bridge}));
    }
    parent.listening(&configuration.inbound.listen_host, &address);
    let desktop =
        Desktop { parent: parent.clone(), engine, samples, running: Mutex::default(), prepared: Mutex::default() };
    Ok(Some((Arc::new(desktop), signals)))
}

impl Desktop {
    /// 处理消息直到监管者断开。
    async fn listen(self: Arc<Self>, mut messages: Receiver) {
        while let Some(message) = messages.recv().await {
            self.receive(message);
        }
        self.samples.pending().clear();
    }

    fn receive(self: &Arc<Self>, message: Message) {
        let answer = |id: &str, result: Result<Value>| self.parent.answer(id, result, "ERR_POLICY");
        match message {
            Message::Routes { states } => self.engine.update(states),
            // 与 `Routes` 按到达的次序采用，旧的采样不能盖掉随后的状态。
            Message::Outside { id, states } => {
                self.samples.answer(&id, || states.map(|states| self.engine.update(states)).is_some());
            }
            Message::Sample { id } => {
                let metrics = self.engine.sample();
                self.parent.sender.send(&json!({"type": "metrics", "id": id, "metrics": metrics}));
            }
            Message::Probe { id, probe } => {
                self.begin(id, move |this, id, signal| async move { this.probe(&id, &probe, &signal).await });
            }
            Message::Prepare { id, configuration, states, reload, limit_ms } => {
                let limit = Duration::from_millis(limit_ms);
                self.begin(id, move |this, id, signal| async move {
                    this.prepare(id, configuration, states, reload, &signal, limit).await;
                });
            }
            Message::Commit { id } => self.commit(&id),
            Message::Check { id, configuration, states, limit_ms } => {
                let limit = Duration::from_millis(limit_ms);
                self.begin(id, move |this, id, signal| async move {
                    let checked = async {
                        let configuration = Configuration::parse(configuration)?;
                        this.engine.verify(configuration, states, &signal, limit).await
                    };
                    let checked = checked.await.map(|report| json!(report));
                    this.parent.answer(&id, checked, "ERR_ROUTE_UNAVAILABLE");
                });
            }
            Message::Cancel { id } => {
                if let Some(signal) = self.running.lock().expect("操作登记锁").get(&id) {
                    signal.abort(Fault::aborted("操作已取消"));
                }
                self.prepared.lock().expect("候选配置锁").take_if(|(prepared, _)| *prepared == id);
            }
            Message::Disconnect { id, tunnel_id } => {
                answer(&id, Ok(json!({"closed": self.engine.disconnect(&tunnel_id)})));
            }
            Message::NetworkChanged { id, network_id } => {
                self.engine.network_changed(network_id);
                answer(&id, Ok(json!({})));
            }
            Message::ClearLearning { id } => {
                self.engine.clear_learning();
                answer(&id, Ok(json!({})));
            }
            Message::ReloadRules { id } => answer(&id, self.engine.reload_rules().map(|()| json!({}))),
        }
    }

    /// 派生一个可以按标识取消的操作。
    fn begin<F: Future<Output = ()> + Send + 'static>(
        self: &Arc<Self>,
        id: String,
        work: impl FnOnce(Arc<Self>, String, Abort) -> F,
    ) {
        let signal = Abort::new();
        self.running.lock().expect("操作登记锁").insert(id.clone(), signal.clone());
        let work = work(self.clone(), id.clone(), signal);
        let this = self.clone();
        tokio::spawn(async move {
            work.await;
            this.running.lock().expect("操作登记锁").remove(&id);
        });
    }

    async fn prepare(
        &self,
        id: String,
        configuration: Value,
        states: Vec<RouteStatus>,
        reload: bool,
        signal: &Abort,
        limit: Duration,
    ) {
        let prepared = async {
            let configuration = Configuration::parse(configuration)?;
            self.engine.prepare(configuration, states, reload, signal, limit).await
        };
        match prepared.await {
            Ok(prepared) => {
                {
                    // 与取消互斥：取消之后到达的结果不能留下。
                    let mut slot = self.prepared.lock().expect("候选配置锁");
                    if signal.is_aborted() {
                        return;
                    }
                    *slot = Some((id.clone(), prepared));
                }
                self.parent.sender.send(&json!({"type": "prepared", "id": id}));
            }
            Err(fault) => self.parent.answer(&id, Err(fault), "ERR_CONFIG"),
        }
    }

    fn commit(&self, id: &str) {
        let prepared = self.prepared.lock().expect("候选配置锁").take_if(|(prepared, _)| prepared == id);
        let superseded = || Fault::new("ERR_SUPERSEDED", "已被新的选择取代");
        let applied = prepared.ok_or_else(superseded).and_then(|(_, prepared)| self.engine.commit(prepared));
        match applied {
            Ok(generation) => {
                // 旧线路上可能还有连接，监管者据此决定保留哪些组件。
                let lines: Vec<_> = self.engine.lines().into_iter().map(|line| line.number).collect();
                self.parent
                    .sender
                    .send(&json!({"type": "applied", "id": id, "generation": generation, "lines": lines}));
            }
            Err(fault) => self.parent.answer(id, Err(fault), "ERR_CONFIG"),
        }
    }

    async fn probe(&self, id: &str, request: &Value, signal: &Abort) {
        let plan = match Plan::parse(request, self.engine.is_fixed()) {
            Ok(plan) => plan,
            Err(fault) => {
                let error = json!({"code": fault.code(), "message": "无法执行链路检查"});
                self.parent.sender.send(&json!({"type": "probeResult", "id": id, "error": error}));
                return;
            }
        };
        // 确定性的分项进度随应答通道交付，监管者按同一份外层状态归因进度与日志。
        let (sender, request) = (self.parent.sender.clone(), id.to_owned());
        let progress = move |report: &Report| {
            let event = probe_event(report);
            sender.send(&json!({"type": "probeProgress", "id": request, "data": report, "event": event}));
        };
        let results = self.engine.probe(&plan, signal, progress).await.unwrap_or_default();
        // 结论与检查应答一起交付，不因普通事件拥塞而丢失。
        self.parent.event(&probe_summary(&plan, &results, signal.is_aborted()));
        let data = json!({"probeID": plan.id, "results": results});
        self.parent.sender.send(&json!({"type": "probeResult", "id": id, "data": data}));
    }
}

/// 检查目标是普通网站，与出口身份使用的信任无关。
fn site_trust() -> Trust {
    #[cfg(feature = "fixture-site")]
    return Trust::from_pem(include_bytes!("../../../../core/test/fixtures/tls-ca.pem"));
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
#[path = "../../../../core/crates/tunnel/tests/support/mod.rs"]
mod support;

#[cfg(test)]
mod tests {
    use super::*;
    use support::{PATIENCE, against_raw, soon};
    use tokio::io::AsyncWriteExt;
    use wataru_process::ipc::{adopt, pair};
    use wataru_tls::Protocol;
    use wataru_tunnel::frame::END_FRAME;

    fn shell() -> (Shell, Receiver) {
        let ((sender, _), channel) = pair().unwrap();
        (Shell { sender, samples: Samples::default() }, adopt(channel).unwrap().1)
    }

    #[tokio::test]
    async fn a_late_outside_reply_cannot_confirm_the_next_ip_session() {
        let (shell, mut requests) = shell();
        let (tunnel, _peer) = against_raw(Protocol::Packet, PATIENCE).await;
        let previous = tokio::select! {
            _ = shell.refresh_outside(IpSession::from(&tunnel)) => panic!("尚未收到第一份应答"),
            request = requests.recv::<Value>() => request.unwrap(),
        };
        assert_eq!((&previous["type"], &previous["peer"]), (&json!("refreshOutside"), &json!(tunnel.peer())));
        assert!(shell.samples.pending().is_empty(), "放弃等待后仍保留采样登记");
        let mut next = shell.refresh_outside(IpSession::from(&tunnel));
        let current = tokio::select! {
            _ = &mut next => panic!("尚未收到第二份应答"),
            request = requests.recv::<Value>() => request.unwrap(),
        };
        assert_ne!(previous["id"], current["id"]);
        shell.samples.answer(previous["id"].as_str().unwrap(), || panic!("错误采用了第一份应答"));
        shell.samples.answer(current["id"].as_str().unwrap(), || false);
        assert_eq!(soon(next).await.unwrap_err().code(), "ERR_OUTSIDE");
        assert!(shell.samples.pending().is_empty());
    }

    /// 驱动可能已经公布 END，而装载路由的任务还没恢复轮询。这时采到的地址不能盖掉之后更新的状态。
    #[tokio::test]
    async fn an_ended_ip_session_never_adopts_its_sample() {
        let (shell, mut requests) = shell();
        let (tunnel, mut peer) = against_raw(Protocol::Packet, PATIENCE).await;
        let mut pending = shell.refresh_outside(IpSession::from(&tunnel));
        let request = tokio::select! {
            _ = &mut pending => panic!("尚未收到应答"),
            request = requests.recv::<Value>() => request.unwrap(),
        };
        peer.write_all(&END_FRAME).await.unwrap();
        peer.flush().await.unwrap();
        soon(tunnel.ended()).await;
        shell.samples.answer(request["id"].as_str().unwrap(), || panic!("已结束会话的采样仍被采用"));
        assert_eq!(soon(pending).await.unwrap_err().code(), "ERR_OUTSIDE");
    }

    /// 分项用的是哪条线路、哪一代组件，进度和日志里都要写明。
    #[test]
    fn check_events_name_the_line_they_used() {
        let report = |route: Option<&str>, generation| Report {
            probe_id: "p".into(),
            case_id: "c".into(),
            protocol: wataru_client::probe::Kind::Tcp,
            stage: "TCP/TLS".into(),
            route_id: route.map(str::to_owned),
            component_generation: generation,
            code: None,
            http_status: None,
            result_byte: None,
            outcome: None,
            elapsed_ms: None,
            finished_at: None,
            retryable: None,
        };
        let event = probe_event(&report(Some("line"), Some(7)));
        assert_eq!((&event["routeID"], &event["componentGeneration"]), (&json!("line"), &json!(7)));
        let event = probe_event(&report(None, None));
        assert!(!event.contains_key("routeID") && !event.contains_key("componentGeneration"));
    }
}
