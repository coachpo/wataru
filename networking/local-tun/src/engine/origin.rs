//! 连接来源的展示。
//!
//! 只为控制台当次的连接列表生成，不能复用诊断日志，也不透传进程查询的原文。

use super::{Owner, decider::Connection};
use serde_json::{Value, json};
use std::net::IpAddr;

/// 一条连接的目标和落点，等来源查到之后一起报告。
pub struct Origin {
    pub connection: Connection,
    /// 还原出的域名，或者目标地址。
    pub host: String,
    pub group: Option<String>,
    /// 目标由谁解析。
    pub dns_method: &'static str,
    /// 直连时实际拨号的地址。
    pub resolved: Option<IpAddr>,
}

impl Origin {
    pub fn event(&self, owner: &Owner) -> Value {
        let Connection { id, source, target } = self.connection;
        let mut event = json!({
            "event": "origin", "id": id, "host": self.host, "port": target.port(), "ip": target.ip(),
            "dnsMethod": self.dns_method, "sourceIP": source.ip(), "sourcePort": source.port(),
        });
        let mut set = |field: &str, value: Option<Value>| {
            if let Some(value) = value {
                event[field] = value;
            }
        };
        set("resolvedIP", self.resolved.map(|address| json!(address)));
        set("groupID", self.group.as_deref().filter(|group| is_group(group)).map(Value::from));
        let status = owner.origin_status.as_deref();
        set(
            "originStatus",
            status.filter(|status| matches!(*status, "socket" | "unknown" | "forwarder")).map(Value::from),
        );
        // 来源不明或属于转发器时，没有可以展示的应用。
        if let Some("unknown" | "forwarder") = status {
            return event;
        }
        let name = |text: &Option<String>| text.clone().filter(|text| is_name(text));
        let identifier = |text: &Option<String>| text.clone().filter(|text| is_identifier(text)).map(Value::from);
        let path = owner.process_path.clone().filter(|path| is_path(path));
        set("process", name(&owner.process).filter(|name| !name.trim().is_empty()).map(Value::from));
        set("bundle", identifier(&owner.bundle));
        set("signingID", identifier(&owner.signing_id));
        set("parentBundle", identifier(&owner.parent_bundle));
        set("pid", owner.pid.filter(|pid| *pid > 0).map(Value::from));
        set("processPath", path.map(Value::from));
        set("appName", name(&owner.app_name).map(Value::from));
        event
    }
}

fn is_group(target: &str) -> bool {
    let is_part = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-');
    target.strip_prefix("group:").is_some_and(|id| matches!(id.len(), 1..=128) && id.bytes().all(is_part))
}

/// 进程或应用的名称。含有路径分隔符的不是名称。
fn is_name(text: &str) -> bool {
    text.len() <= 255 && !text.contains(|c: char| matches!(c, '/' | '\\') || c.is_control())
}

fn is_identifier(text: &str) -> bool {
    matches!(text.len(), 1..=255) && text.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

fn is_path(text: &str) -> bool {
    text.starts_with('/') && text.len() <= 1024 && !text.contains(char::is_control)
}
