//! 业务目标与它实际所走的路径。

use serde::Serialize;
use twinferry_base::Target;
use twinferry_policy::Action;

/// 应用请求的目标，附带系统扩展提供的来源信息。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Destination {
    pub target: Target,
    /// 同一条系统流给出的 IP。`target` 为域名时直连仍使用它，不再重新解析。
    pub ip: Option<String>,
    pub app: Option<String>,
    /// 接入方式。未指定时由网络配置决定。
    pub capture: Option<&'static str>,
}

impl From<Target> for Destination {
    fn from(target: Target) -> Self {
        Self { target, ip: None, app: None, capture: None }
    }
}

/// 一条业务流的去向，字段名与事件和连接列表一致。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Path {
    pub action: Action,
    pub reason: String,
    #[serde(rename = "ruleID", skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<String>,
    #[serde(rename = "endpointID", skip_serializing_if = "Option::is_none")]
    pub endpoint_id: Option<String>,
    #[serde(rename = "routeID", skip_serializing_if = "Option::is_none")]
    pub route_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub component_generation: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture: Option<&'static str>,
}

/// 建链过程的观察者。
pub trait Watch: Send + Sync {
    /// 进入一个建链阶段。
    fn stage(&self, stage: &'static str);
    /// 确定或改变了去向，每次给出完整的路径。
    fn path(&self, path: Path);
}
