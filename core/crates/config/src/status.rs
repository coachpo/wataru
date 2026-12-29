//! 线路的运行状态，由管理传输组件的宿主提供。字段名是跨进程契约。

use crate::{Route, RouteKind};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RouteState {
    Stopped,
    Starting,
    Ready,
    Backoff,
    Failed,
}

/// 一条线路此刻的状态。`Ready` 只表示有可拨号的本地端点，不代表会话、认证或目标可用。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteStatus {
    pub id: String,
    /// 区分同一条线路先后使用的不同参数。宿主不管理组件时为 0。
    #[serde(default, skip_serializing_if = "is_zero")]
    pub line: u64,
    #[serde(rename = "endpointID")]
    pub endpoint_id: String,
    pub kind: RouteKind,
    pub component_generation: u64,
    pub state: RouteState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dial_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dial_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at: Option<String>,
    /// 已连接的 UU 会话所走的路径。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Cloudflare Access 状态。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<String>,
    /// UU 会话的详细状态，与上面的字段平级。
    #[serde(flatten)]
    pub uu: Option<UuStatus>,
    /// 组件实际使用的外层地址。只用于路由排除，不进入日志和界面。
    #[serde(default)]
    pub outside: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UuStatus {
    pub session: String,
    pub identity: String,
    pub generation: u64,
    pub route: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_online: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
    pub connections: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

fn is_zero(line: &u64) -> bool {
    *line == 0
}

impl RouteStatus {
    /// 由内核直接拨号的线路，地址写明即可使用。
    pub fn ready(route: &Route, host: &str, port: u16) -> Self {
        Self {
            id: route.id.clone(),
            line: 0,
            endpoint_id: route.endpoint_id.clone(),
            kind: route.kind(),
            component_generation: 1,
            state: RouteState::Ready,
            dial_host: Some(host.to_owned()),
            dial_port: Some(port),
            code: None,
            retry_at: None,
            path: None,
            access: None,
            uu: None,
            outside: Vec::new(),
        }
    }

    /// 可以立即用于建链。UU 组件就绪后还要等会话连通。
    pub fn is_online(&self) -> bool {
        self.state == RouteState::Ready
            && (self.kind != RouteKind::Uu || self.uu.as_ref().is_some_and(|uu| uu.session == "connected"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn statuses_keep_the_flat_wire_shape() {
        let uu = json!({
            "id": "a", "endpointID": "e", "kind": "uu", "componentGeneration": 2, "state": "ready",
            "dialHost": "127.0.0.1", "dialPort": 4000, "retryAt": "2026-12-25T00:00:00.000Z", "path": "p2p",
            "session": "connected", "identity": "authorized", "generation": 3, "route": "p2p",
            "deviceOnline": true, "connections": 0, "version": "0.1.0", "outside": ["192.0.2.1"],
        });
        let status: RouteStatus = serde_json::from_value(uu.clone()).unwrap();
        assert!(status.is_online());
        assert_eq!(serde_json::to_value(&status).unwrap(), uu);
        let cloudflare = json!({
            "id": "b", "endpointID": "e", "kind": "cloudflare", "componentGeneration": 1, "state": "failed",
            "code": "ERR_CLOUDFLARE_HELPER", "outside": [],
        });
        let status: RouteStatus = serde_json::from_value(cloudflare.clone()).unwrap();
        assert!(status.uu.is_none() && !status.is_online());
        assert_eq!(serde_json::to_value(&status).unwrap(), cloudflare);
    }
}
