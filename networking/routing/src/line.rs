//! 一条线路的运行状态与最近结果。

use crate::{
    faults::{is_before_target, is_link_failure},
    order::Latency,
};
use serde::Serialize;
use std::time::Duration;
use twinferry_base::{
    Abort, Fault,
    clock::iso_now,
    fault::Text,
    profile::{RouteState, RouteStatus},
};
use twinferry_tunnel::{open::stage, packet::Capabilities, proto::CAPABILITY};

#[derive(Default)]
pub(crate) struct LineState {
    pub status: Option<RouteStatus>,
    /// 每次重新开始测量时加一。按旧代次开始的建链既不写回结果，也不交接。
    pub generation: u64,
    pub health: Option<Health>,
    /// 只计入主动探测。业务建链的耗时还包含目标拨号，不能相互比较。
    pub latency: Option<Latency>,
    /// 最近一次因线路故障失败，尚未恢复。
    pub unreachable: bool,
    /// 出口只支持 v6，没有可供探测的操作。结果改由真实业务和手动检查更新。
    pub legacy: bool,
    /// 等待探测。
    pub due: bool,
    /// 正在进行的探测。取消后它的结果不再记录。
    pub probe: Option<Abort>,
}

/// 最近一次结果，字段名与控制台的线路状态一致。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Health {
    #[serde(flatten)]
    pub capabilities: Option<Capabilities>,
    checked_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    healthy: Option<bool>,
    stage: Text,
    #[serde(skip_serializing_if = "Option::is_none")]
    latency_ms: Option<u64>,
    /// 由调用方与组件的错误码合并后输出。
    #[serde(skip)]
    pub code: Option<Text>,
}

/// 其中任何一项变化，旧的测量和在途结果都不再适用。
fn identity(status: &RouteStatus) -> impl PartialEq {
    let session = status.uu.as_ref().map(|uu| (uu.generation, &uu.session));
    let endpoint = (&status.dial_host, status.dial_port);
    (status.state, status.component_generation, endpoint, session, &status.path)
}

fn millis(elapsed: Duration) -> f64 {
    (elapsed.as_secs_f64() * 1000.0).round()
}

impl LineState {
    pub fn update(&mut self, status: RouteStatus) {
        let changed = self.status.as_ref().map(identity) != Some(identity(&status));
        self.status = Some(status);
        if changed {
            self.reset();
        }
    }

    /// 作废已有的测量和在途的工作，并重新探测。
    pub fn reset(&mut self) {
        let probe = self.probe.take();
        if let Some(probe) = &probe {
            probe.abort(Fault::aborted("线路已变化"));
        }
        let (status, generation) = (self.status.take(), self.generation + 1);
        *self = Self { status, generation, due: true, probe, ..Self::default() };
    }

    pub fn is_online(&self) -> bool {
        self.status.as_ref().is_some_and(RouteStatus::is_online)
    }

    /// 仍可能自行就绪，值得等待。
    pub fn may_recover(&self) -> bool {
        self.status.as_ref().is_none_or(|status| match status.state {
            RouteState::Starting => true,
            RouteState::Ready => {
                let session = status.uu.as_ref().map(|uu| uu.session.as_str());
                matches!(session, Some("connecting" | "reconnecting"))
            }
            RouteState::Stopped | RouteState::Backoff | RouteState::Failed => false,
        })
    }

    pub fn capabilities(&self) -> Option<Capabilities> {
        self.health.as_ref().and_then(|health| health.capabilities)
    }

    fn record(&mut self, elapsed: Duration, capabilities: Option<Capabilities>, stage: Text, fault: Option<&Fault>) {
        self.health = Some(Health {
            capabilities: capabilities.or(self.capabilities()),
            checked_at: iso_now(),
            healthy: Some(fault.is_none()),
            stage,
            latency_ms: Some(millis(elapsed) as u64),
            code: fault.and_then(|fault| fault.code.clone()),
        });
    }

    /// 业务已接通目标。
    pub fn opened(&mut self, elapsed: Duration, capabilities: Option<Capabilities>) {
        self.record(elapsed, capabilities, stage::OPEN.into(), None);
        self.unreachable = false;
    }

    /// 主动探测已通过认证。
    pub fn verified(&mut self, elapsed: Duration, capabilities: Capabilities) {
        self.record(elapsed, Some(capabilities), stage::AUTH.into(), None);
        self.unreachable = false;
        self.latency = Some(Latency::observe(self.latency, millis(elapsed)));
    }

    /// 目标一侧的失败和能力不足不改变线路的结论。
    pub fn failed(&mut self, elapsed: Duration, fault: &Fault) {
        if is_before_target(fault) && !fault.is(CAPABILITY) {
            let stage = fault.stage.clone().unwrap_or(stage::CONNECT.into());
            self.record(elapsed, None, stage, Some(fault));
            self.unreachable |= is_link_failure(fault);
        }
    }

    /// 协商确认出口只支持 v6。TLS 成功不等于通过认证，因此不给出健康结论。
    pub fn found_legacy(&mut self) {
        self.legacy = true;
        self.health = Some(Health {
            capabilities: Some(Capabilities::default()),
            checked_at: iso_now(),
            healthy: None,
            stage: stage::CONNECT.into(),
            latency_ms: None,
            code: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::status;
    use serde_json::{Value, json};

    const MOMENT: Duration = Duration::from_micros(12_600);
    const UDP: Capabilities = Capabilities { udp: true, ip: false };

    /// 不含时间戳的健康字段。
    fn health(line: &LineState) -> Value {
        let mut health = json!(line.health);
        let at = health.as_object_mut().unwrap().shift_remove("checkedAt").unwrap();
        assert!(at.as_str().unwrap().ends_with('Z'));
        health["code"] = json!(line.health.as_ref().unwrap().code);
        health
    }

    #[test]
    fn results_keep_known_capabilities_and_only_probes_are_measured() {
        let mut line = LineState::default();
        line.verified(MOMENT, UDP);
        let verified =
            json!({"udp": true, "ip": false, "healthy": true, "stage": "AUTH", "latencyMs": 13, "code": null});
        assert_eq!(health(&line), verified);
        let measured = line.latency;
        assert!(measured.is_some());
        line.opened(Duration::from_secs(3), None);
        assert_eq!(
            health(&line),
            json!({"udp": true, "ip": false, "healthy": true, "stage": "OPEN/RESULT", "latencyMs": 3000, "code": null})
        );
        assert_eq!(line.latency, measured);
        line.failed(MOMENT, &Fault::new("ECONNREFUSED", "x").at(stage::CONNECT));
        assert_eq!(
            health(&line),
            json!({"udp": true, "ip": false, "healthy": false, "stage": "TCP/TLS", "latencyMs": 13, "code": "ECONNREFUSED"})
        );
        assert!(line.unreachable);
        line.verified(MOMENT, UDP);
        assert_eq!((health(&line), line.unreachable), (verified, false));
    }

    #[test]
    fn target_failures_leave_the_line_alone() {
        let mut line = LineState::default();
        for fault in [
            Fault::new("ERR_TARGET", "x").at(stage::OPEN),
            Fault::new("ECONNRESET", "x").at(stage::OPEN),
            Fault::new("ERR_TARGET_DNS", "x").at(stage::DNS),
            Fault::new("ERR_TUNNEL_CAPABILITY", "x").at(stage::CONNECT),
        ] {
            line.failed(MOMENT, &fault);
            assert!(line.health.is_none() && !line.unreachable, "{fault:?}");
        }
        // 证书和凭据错误需要用户处理，但不是线路不通。
        line.failed(MOMENT, &Fault::new("ERR_TUNNEL_AUTH", "x").at(stage::AUTH));
        assert_eq!(health(&line)["stage"], "AUTH");
        assert!(!line.unreachable);
    }

    #[test]
    fn an_old_exit_is_neither_healthy_nor_failed() {
        let mut line = LineState::default();
        line.found_legacy();
        assert_eq!(health(&line), json!({"udp": false, "ip": false, "stage": "TCP/TLS", "code": null}));
        line.opened(MOMENT, None);
        assert_eq!(
            health(&line),
            json!({"udp": false, "ip": false, "healthy": true, "stage": "OPEN/RESULT", "latencyMs": 13, "code": null})
        );
    }

    /// 只有影响连接本身的变化才使测量作废，说明性的字段不会。
    #[test]
    fn measurements_end_with_the_connection_they_belong_to() {
        for (change, restarts) in [
            (json!({}), false),
            (json!({"code": "ERR_CLOUDFLARE_CONNECT", "access": "unknown", "outside": ["192.0.2.1"]}), false),
            (json!({"connections": 5, "deviceOnline": true, "problem": "x", "version": "2"}), false),
            (json!({"state": "backoff"}), true),
            (json!({"dialHost": "::1"}), true),
            (json!({"dialPort": 2}), true),
            (json!({"generation": 2}), true),
            (json!({"componentGeneration": 2}), true),
            (json!({"session": "reconnecting"}), true),
            (json!({"path": "relay"}), true),
        ] {
            let mut line = LineState::default();
            line.update(status("a", "uu", json!({})));
            assert!((line.generation, line.due) == (1, true));
            line.due = false;
            line.verified(MOMENT, UDP);
            line.unreachable = true;
            line.legacy = true;
            let probe = Abort::new();
            line.probe = Some(probe.clone());
            line.update(status("a", "uu", change.clone()));
            let reset =
                (line.generation == 2, line.due, line.health.is_none(), line.latency.is_none(), !line.unreachable);
            assert_eq!(reset, (restarts, restarts, restarts, restarts, restarts), "{change}");
            assert_eq!((probe.is_aborted(), !line.legacy), (restarts, restarts), "{change}");
            // 探测任务尚未退出，名额仍被占用。
            assert!(line.probe.is_some());
        }
    }

    #[test]
    fn only_unsettled_lines_are_worth_waiting_for() {
        let mut line = LineState::default();
        assert!(line.may_recover() && !line.is_online());
        for (change, online, recovers) in [
            (json!({}), true, false),
            (json!({"session": "connecting"}), false, true),
            (json!({"session": "reconnecting"}), false, true),
            (json!({"session": "failed"}), false, false),
            (json!({"state": "starting"}), false, true),
            (json!({"state": "backoff"}), false, false),
            (json!({"state": "failed"}), false, false),
            (json!({"state": "stopped"}), false, false),
        ] {
            line.update(status("a", "uu", change.clone()));
            assert_eq!((line.is_online(), line.may_recover()), (online, recovers), "{change}");
        }
    }
}
