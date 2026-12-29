//! 监管者、入口与控制台共用的网络配置和线路状态。字段名是跨进程契约。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RoutePolicy {
    Automatic,
    #[serde(rename = "preferUU")]
    PreferUu,
    PreferCloudflare,
    Locked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CaptureMode {
    Manual,
    System,
    Transparent,
    Tun,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Capture {
    pub mode: CaptureMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtu: Option<u16>,
    #[serde(default)]
    pub dns_proxy: bool,
}

impl Capture {
    /// 是否由系统扩展接入，需要本机桥。
    pub fn uses_extension(&self) -> bool {
        self.dns_proxy || matches!(self.mode, CaptureMode::Transparent | CaptureMode::Tun)
    }
}

/// 线路的承载方式。外部映射按 `Tcp` 处理，不归本产品管理。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RouteKind {
    Uu,
    Cloudflare,
    Tcp,
}

/// 内置 UU 组件的启动参数。`target` 是设备侧的出口端点。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UuRoute {
    pub helper: String,
    pub state_dir: String,
    #[serde(rename = "deviceID")]
    pub device_id: String,
    pub target: String,
    /// 本地入口的监听端口，组件不得占用。
    pub listen_port: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudflareRoute {
    pub hostname: String,
    pub helper: String,
    pub state_dir: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Route {
    pub id: String,
    #[serde(rename = "endpointID")]
    pub endpoint_id: String,
    pub kind: RouteKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dial_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dial_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uu: Option<UuRoute>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloudflare: Option<CloudflareRoute>,
}

/// 只在调用方省略策略时采用默认值，显式 null 仍由策略编译器拒绝。
pub fn default_policy() -> Value {
    Value::Object(Default::default())
}

/// 预检通过的一份运行配置。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Network {
    pub routes: Vec<Route>,
    #[serde(rename = "endpointID")]
    pub endpoint_id: String,
    #[serde(rename = "selectedRouteID")]
    pub selected_route_id: String,
    pub route_policy: RoutePolicy,
    /// 按网络类别覆盖线路偏好，键为网络标识中 `/` 之前的部分。
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub route_policies: HashMap<String, RoutePolicy>,
    /// 分流规则，由策略模块解释。
    #[serde(default = "default_policy")]
    pub policy: Value,
    pub capture: Capture,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns_servers: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bypass: Option<Vec<String>>,
    /// 固定 TCP 入口。
    #[serde(default)]
    pub fixed: bool,
    #[serde(rename = "networkID", default, skip_serializing_if = "Option::is_none")]
    pub network_id: Option<String>,
}

impl Network {
    /// 是否有业务可能经过线路。纯直连的配置不启动传输组件，也不做健康检查。
    pub fn needs_routes(&self) -> bool {
        self.fixed || self.capture.mode == CaptureMode::Tun || self.policy["mode"] != "direct" || self.forces_proxy()
    }

    /// 有启用的规则要求经过代理。
    fn forces_proxy(&self) -> bool {
        self.policy["rules"].as_array().is_some_and(|rules| {
            rules.iter().any(|rule| rule["enabled"] != Value::Bool(false) && rule["action"] == "proxy")
        })
    }
}

/// 没有指定时使用的 DNS 服务器。
pub const DEFAULT_RESOLVERS: [&str; 2] = ["1.1.1.1", "2606:4700:4700::1111"];

impl Network {
    /// 出口侧使用的 DNS 服务器。
    pub fn resolvers(&self) -> Vec<String> {
        match &self.dns_servers {
            Some(servers) if !servers.is_empty() => servers.clone(),
            _ => DEFAULT_RESOLVERS.map(str::to_owned).to_vec(),
        }
    }

    /// 随 TUN 安装到系统的 DNS 服务器。已有独立 DNS 代理，或没有业务需要经过隧道时不安装。
    pub fn tunnel_resolvers(&self) -> Vec<String> {
        let direct = self.policy["mode"] == "direct" && !self.forces_proxy();
        if self.capture.dns_proxy || direct { Vec::new() } else { self.resolvers() }
    }
}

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

impl RouteStatus {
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

    fn network(policy: Value, mode: &str) -> Network {
        serde_json::from_value(json!({
            "routes": [], "endpointID": "exit", "selectedRouteID": "r", "routePolicy": "preferUU",
            "policy": policy, "capture": {"mode": mode, "mtu": 1280, "dnsProxy": false},
        }))
        .unwrap()
    }

    #[test]
    fn only_purely_direct_profiles_need_no_route() {
        assert!(!network(json!({"mode": "direct"}), "system").needs_routes());
        assert!(
            !network(json!({"mode": "direct", "rules": [{"enabled": false, "action": "proxy"}]}), "manual")
                .needs_routes()
        );
        assert!(network(json!({"mode": "direct", "rules": [{"action": "proxy"}]}), "manual").needs_routes());
        assert!(network(json!({"mode": "direct"}), "tun").needs_routes());
        assert!(network(json!({}), "manual").needs_routes());
    }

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
