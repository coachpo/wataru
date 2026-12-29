//! 监管者与入口、启动方之间的消息。
//!
//! 消息可能带有本机桥的令牌和私钥，因此这些类型不实现 `Debug`。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::net::SocketAddr;
use wataru_base::Fault;
use wataru_config::{Configuration, RouteStatus};
pub use wataru_transports::Report;

/// 入口实际监听的地址。`host` 是请求监听的主机，其余来自系统。
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Listening {
    pub host: String,
    pub port: u16,
    pub bound_address: String,
    pub bound_family: String,
}

/// 入口发来的消息。
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum FromWorker {
    Listening(Listening),
    /// 本机桥已就绪，先于 `Listening`。
    Bridge {
        bridge: Value,
    },
    /// 经某条线路的本地端口真实建链成功。
    Connected {
        #[serde(rename = "routeID")]
        route_id: String,
        dial_port: Option<u16>,
    },
    /// 配置系统路由之前，请求重新采集外层地址。
    RefreshOutside {
        id: String,
        peer: SocketAddr,
    },
    /// 没有连接再使用这条线路。
    Released {
        line: u64,
    },
    /// 候选配置已经准备好，等待 [`ToWorker::Commit`]。
    Prepared {
        id: String,
    },
    /// 候选配置已经生效。
    Applied {
        id: String,
        generation: u64,
        /// 此刻仍有连接或配置在使用的线路。
        lines: Vec<u64>,
    },
    Event {
        event: Report,
    },
    StartupError {
        code: String,
    },
    Metrics {
        id: String,
        metrics: Value,
    },
    ProbeProgress {
        id: String,
        data: Report,
        event: Report,
    },
    ProbeResult {
        id: String,
        data: Option<Report>,
        error: Option<Value>,
    },
    Updated {
        id: String,
        data: Option<Value>,
        error: Option<Value>,
    },
}

/// 发给入口的消息。
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum ToWorker<'a> {
    /// 运行配置。每个入口只收一次，且先于其他消息。
    Configure {
        configuration: &'a Configuration,
        states: &'a [RouteStatus],
        rules_file: &'a str,
        #[serde(rename = "networkID", skip_serializing_if = "Option::is_none")]
        network_id: Option<&'a str>,
        /// 上一代本机桥的端口。沿用它，扩展的配置才继续有效。
        #[serde(skip_serializing_if = "Option::is_none")]
        bridge_port: Option<&'a Value>,
        /// 含私钥，只经本通道交给入口。
        #[serde(skip_serializing_if = "Option::is_none")]
        bridge_identity: Option<&'a Value>,
    },
    Routes {
        states: &'a [RouteStatus],
    },
    Outside {
        id: &'a str,
        /// 缺少本次 IP 会话必需的排除项时不提供状态，入口拒绝接管。
        #[serde(skip_serializing_if = "Option::is_none")]
        states: Option<&'a [RouteStatus]>,
    },
    Sample {
        id: &'a str,
    },
    Probe {
        id: &'a str,
        probe: &'a Report,
    },
    /// 准备一份配置，不影响正在使用的。
    Prepare {
        id: &'a str,
        configuration: &'a Configuration,
        states: &'a [RouteStatus],
        reload: bool,
        limit_ms: u64,
    },
    Commit {
        id: &'a str,
    },
    /// 确认一份配置的默认出口能用，不让它生效。
    Check {
        id: &'a str,
        configuration: &'a Configuration,
        states: &'a [RouteStatus],
        limit_ms: u64,
    },
    /// 放弃同一标识的检查或准备。
    Cancel {
        id: &'a str,
    },
    /// 断开一条业务连接。
    Disconnect {
        id: &'a str,
        #[serde(rename = "tunnelID")]
        tunnel_id: &'a str,
    },
    NetworkChanged {
        id: &'a str,
        #[serde(rename = "networkID", skip_serializing_if = "Option::is_none")]
        network_id: Option<&'a str>,
    },
    ClearLearning {
        id: &'a str,
    },
    ReloadRules {
        id: &'a str,
    },
}

/// 启动方核对并认领的一代实例。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    #[serde(rename = "requestID")]
    pub request_id: String,
    #[serde(rename = "supervisorID")]
    pub supervisor_id: String,
    #[serde(rename = "runID")]
    pub run_id: String,
}

/// 启动方对提议的答复。撤销在准备期间、提议之后和最终应答未读时都有效。
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LaunchCommand {
    Accept(Claim),
    Withdraw,
}

/// 监管者在交接期间发给启动方的消息。
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LaunchReply {
    Offer(Claim),
    /// 最终应答：已认领实例的完整快照。
    Data(Value),
    /// 命令行后台启动的最终应答：状态文字。
    Status(String),
    Error(LaunchError),
}

/// 启动拒绝只传错误码。清理失败另带已脱敏的原因和实际失败的线路。
#[derive(Serialize, Deserialize)]
pub struct LaunchError {
    code: String,
    unknown: bool,
    #[serde(rename = "routeID", skip_serializing_if = "Option::is_none")]
    route_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

impl LaunchError {
    pub fn startup(code: &str, unknown: bool) -> Self {
        Self { code: code.to_owned(), unknown, route_id: None, message: None }
    }

    pub fn cleanup(fault: &Fault) -> Self {
        Self {
            code: fault.code().to_owned(),
            unknown: true,
            route_id: fault.route_id.clone(),
            message: Some(fault.to_string()),
        }
    }

    pub fn into_fault(self) -> Fault {
        let message = self.message.unwrap_or_else(|| match self.code.as_str() {
            "EADDRINUSE" => "本地监听端口已被占用".into(),
            _ => "后台启动失败，请查看日志".into(),
        });
        let mut fault = Fault::new(self.code, message);
        if let Some(id) = self.route_id {
            fault = fault.with_route(id);
        }
        if self.unknown { fault.unknown() } else { fault }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(message: Value) -> FromWorker {
        serde_json::from_value(message).unwrap_or_else(|error| panic!("{error}"))
    }

    #[test]
    fn worker_messages_keep_their_wire_names() {
        let listening = parse(json!({
            "type": "listening", "host": "::", "port": 57724, "boundAddress": "::", "boundFamily": "IPv6",
        }));
        assert!(matches!(listening, FromWorker::Listening(l) if (l.host.as_str(), l.port) == ("::", 57724)));
        let connected = parse(json!({"type": "connected", "routeID": "cf", "dialPort": 4000}));
        assert!(matches!(connected, FromWorker::Connected { route_id, dial_port: Some(4000) } if route_id == "cf"));
        let outside = parse(json!({"type": "refreshOutside", "id": "1", "peer": "127.0.0.1:4000"}));
        assert!(matches!(outside, FromWorker::RefreshOutside { id, peer } if id == "1" && peer.port() == 4000));
        let failed = parse(json!({"type": "startupError", "code": "EADDRINUSE"}));
        assert!(matches!(failed, FromWorker::StartupError { code } if code == "EADDRINUSE"));
        let bridge = parse(json!({"type": "bridge", "bridge": {"bridgePort": 1}}));
        assert!(matches!(bridge, FromWorker::Bridge { bridge } if bridge["bridgePort"] == 1));
        assert!(matches!(parse(json!({"type": "released", "line": 3})), FromWorker::Released { line: 3 }));
        assert!(matches!(parse(json!({"type": "prepared", "id": "1"})), FromWorker::Prepared { id } if id == "1"));
        let applied = parse(json!({"type": "applied", "id": "1", "generation": 2, "lines": [1, 4]}));
        assert!(matches!(applied, FromWorker::Applied { generation: 2, lines, .. } if lines == [1, 4]));
        let refused = parse(json!({"type": "probeResult", "id": "1", "error": {"code": "ERR_PROBE"}}));
        assert!(matches!(refused, FromWorker::ProbeResult { data: None, error: Some(_), .. }));
        for message in [
            json!({"type": "event", "event": {}}),
            json!({"type": "metrics", "id": "1", "metrics": {}}),
            json!({"type": "probeProgress", "id": "1", "data": {}, "event": {}}),
            json!({"type": "probeResult", "id": "1", "data": {}}),
            json!({"type": "updated", "id": "1", "data": {}}),
        ] {
            parse(message);
        }
    }

    #[test]
    fn supervisor_messages_keep_their_wire_names() {
        let probe = json!({"mode": "quick"});
        for (message, wire) in [
            (ToWorker::Routes { states: &[] }, json!({"type": "routes", "states": []})),
            (ToWorker::Outside { id: "1", states: Some(&[]) }, json!({"type": "outside", "id": "1", "states": []})),
            (ToWorker::Outside { id: "2", states: None }, json!({"type": "outside", "id": "2"})),
            (ToWorker::Sample { id: "1" }, json!({"type": "sample", "id": "1"})),
            (
                ToWorker::Probe { id: "1", probe: probe.as_object().unwrap() },
                json!({"type": "probe", "id": "1", "probe": probe}),
            ),
            (ToWorker::Commit { id: "1" }, json!({"type": "commit", "id": "1"})),
            (ToWorker::Cancel { id: "1" }, json!({"type": "cancel", "id": "1"})),
            (
                ToWorker::Disconnect { id: "1", tunnel_id: "t" },
                json!({"type": "disconnect", "id": "1", "tunnelID": "t"}),
            ),
            (
                ToWorker::NetworkChanged { id: "1", network_id: Some("wifi/1") },
                json!({"type": "networkChanged", "id": "1", "networkID": "wifi/1"}),
            ),
            (ToWorker::ClearLearning { id: "1" }, json!({"type": "clearLearning", "id": "1"})),
            (ToWorker::ReloadRules { id: "1" }, json!({"type": "reloadRules", "id": "1"})),
        ] {
            assert_eq!(json!(message), wire);
        }
    }
}
