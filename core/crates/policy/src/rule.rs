//! 匹配条件、决策，以及用户规则的校验。

use crate::{
    address::{Range, contains, overlaps, parse_range},
    archive::Region,
    database::Database,
    domains::{domain, is_blank, matches_suffix},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{borrow::Cow, collections::HashSet, net::IpAddr};
use wataru_base::{Fault, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Direct,
    Proxy,
    /// 先试直连，建链失败再走代理。只对可以重拨的流式连接有意义，用户规则不会给出这个动作。
    Auto,
    /// 不访问目标。
    Reject,
}

/// 对一个目标的判定。`reason` 直接显示给用户。
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
pub struct Decision {
    pub action: Action,
    pub reason: String,
    #[serde(rename = "ruleID", skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<String>,
    #[serde(rename = "endpointID", skip_serializing_if = "Option::is_none")]
    pub endpoint_id: Option<String>,
    #[serde(rename = "routeID", skip_serializing_if = "Option::is_none")]
    pub route_id: Option<String>,
}

impl Decision {
    /// 不来自用户规则的决策。
    pub fn new(action: Action, reason: impl Into<String>) -> Self {
        Self { action, reason: reason.into(), rule_id: None, endpoint_id: None, route_id: None }
    }
}

/// 识别后的目标。名称和地址可以同时存在，此时域名规则与地址规则都能命中。
pub(crate) struct Target<'a> {
    pub name: Option<Cow<'a, str>>,
    pub address: Option<IpAddr>,
    pub app: Option<&'a str>,
}

/// 决策表中一项的匹配条件。三类条件之间不比较：应用与域名、域名与地址是否指向同一目标，建链前无从判断。
#[derive(Debug)]
pub(crate) enum Test {
    /// 逐字比较，区分大小写。
    App(String),
    Name(NameTest),
    Address(AddressTest),
}

#[derive(Debug)]
pub(crate) enum NameTest {
    Domain(String),
    Suffix(String),
    GeoSite(Region),
    /// 单标签名和约定的内网后缀。
    Local,
}

#[derive(Debug)]
pub(crate) enum AddressTest {
    Ranges(Vec<Range>),
    GeoIp(Region),
}

impl Test {
    fn new(kind: &str, value: &str) -> Result<Self> {
        let region = || Region::parse(value).ok_or_else(|| Fault::plain(format!("未知的 {kind} 分类：{value}")));
        Ok(match kind {
            "app" => Self::App(value.to_owned()),
            "domain" => Self::Name(NameTest::Domain(domain(value)?.into_owned())),
            "suffix" => Self::Name(NameTest::Suffix(domain(value.strip_prefix('.').unwrap_or(value))?.into_owned())),
            "ip" | "cidr" if (kind == "cidr") != value.contains('/') => {
                return Err(Fault::plain("请区分单个 IP 和 CIDR 网段"));
            }
            "ip" | "cidr" => Self::Address(AddressTest::Ranges(vec![parse_range(value)?])),
            "geosite" => Self::Name(NameTest::GeoSite(region()?)),
            "geoip" => Self::Address(AddressTest::GeoIp(region()?)),
            _ => return Err(Fault::plain("未知的规则类型")),
        })
    }

    pub fn matches(&self, target: &Target<'_>, database: &Database) -> bool {
        match self {
            Self::App(app) => target.app == Some(app),
            Self::Name(test) => target.name.as_deref().is_some_and(|name| test.matches(name, database)),
            Self::Address(test) => target.address.is_some_and(|ip| contains(test.ranges(database), ip)),
        }
    }

    /// 是否存在同时满足两者的目标。
    pub fn intersects(&self, other: &Self, database: &Database) -> bool {
        match (self, other) {
            (Self::App(a), Self::App(b)) => a == b,
            (Self::Name(a), Self::Name(b)) => a.intersects(b, database),
            (Self::Address(a), Self::Address(b)) => overlaps(a.ranges(database), b.ranges(database)),
            _ => false,
        }
    }
}

impl NameTest {
    fn matches(&self, name: &str, database: &Database) -> bool {
        match self {
            Self::Domain(domain) => name == domain,
            Self::Suffix(suffix) => matches_suffix(name, suffix),
            Self::GeoSite(region) => database.sites(*region).has(name),
            Self::Local => {
                !name.contains('.')
                    || ["local", "lan", "internal", "home.arpa"].iter().any(|suffix| matches_suffix(name, suffix))
            }
        }
    }

    fn intersects(&self, other: &Self, database: &Database) -> bool {
        match (self, other) {
            (Self::Domain(name), test) | (test, Self::Domain(name)) => test.matches(name, database),
            (Self::Suffix(a), Self::Suffix(b)) => matches_suffix(a, b) || matches_suffix(b, a),
            (Self::Suffix(suffix), Self::GeoSite(region)) | (Self::GeoSite(region), Self::Suffix(suffix)) => {
                database.sites(*region).intersects_suffix(suffix)
            }
            (Self::GeoSite(a), Self::GeoSite(b)) => a == b || database.sites(*a).intersects(database.sites(*b)),
            // 内置条目不参与用户规则之间的重叠提示。
            (Self::Local, _) | (_, Self::Local) => false,
        }
    }
}

impl AddressTest {
    pub fn ranges<'a>(&'a self, database: &'a Database) -> &'a [Range] {
        match self {
            Self::Ranges(ranges) => ranges,
            Self::GeoIp(region) => database.ranges(*region),
        }
    }
}

/// 一条已启用的用户规则。
#[derive(Debug)]
pub(crate) struct Rule {
    /// 在完整列表里的序号，从 1 起，停用的规则也占位。
    pub position: usize,
    /// 命中时采用的决策，`rule_id` 必有值。
    pub decision: Decision,
    pub test: Test,
}

impl Rule {
    /// 校验全部规则，包括停用的；只返回已启用的，保持次序。
    pub fn compile(rules: &[Value]) -> Result<Vec<Self>> {
        let mut seen = HashSet::new();
        let mut enabled = Vec::new();
        for (position, rule) in (1..).zip(rules) {
            let rule = Self::new(position, rule, &mut seen);
            enabled.extend(rule.map_err(|fault| Fault::plain(format!("规则 {position}：{fault}")))?);
        }
        Ok(enabled)
    }

    /// 停用的规则返回 `None`。
    fn new<'a>(position: usize, rule: &'a Value, seen: &mut HashSet<&'a str>) -> Result<Option<Self>> {
        let text = |field: &str| rule[field].as_str().filter(|text| !is_blank(text));
        let id = text("id").filter(|id| seen.insert(id)).ok_or_else(|| Fault::plain("规则 ID 缺失或重复"))?;
        let enabled = match rule.get("enabled") {
            None => true,
            Some(Value::Bool(enabled)) => *enabled,
            Some(_) => return Err(Fault::plain("启用状态无效")),
        };
        let action = match rule["action"].as_str() {
            Some("proxy") => Action::Proxy,
            Some("direct") => Action::Direct,
            Some("reject") => Action::Reject,
            _ => return Err(Fault::plain("需要指定直连、代理或拒绝")),
        };
        let selection = |field: &str| match &rule[field] {
            Value::Null => Ok(None),
            _ if action == Action::Direct => Err(Fault::plain("直连规则不能指定出口或线路")),
            _ if action == Action::Reject => Err(Fault::plain("拒绝规则不能指定出口或线路")),
            _ => text(field).map(|id| Some(id.to_owned())).ok_or_else(|| Fault::plain("出口或线路标识无效")),
        };
        let (endpoint_id, route_id) = (selection("endpointID")?, selection("routeID")?);
        let value = text("value").ok_or_else(|| Fault::plain("缺少匹配值"))?;
        let kind = rule["type"].as_str().unwrap_or_default();
        let test = Test::new(kind, value)?;
        let reason = format!("用户规则 {position} · {kind} {value}");
        let decision = Decision { action, reason, rule_id: Some(id.to_owned()), endpoint_id, route_id };
        Ok(enabled.then_some(Self { position, decision, test }))
    }
}
