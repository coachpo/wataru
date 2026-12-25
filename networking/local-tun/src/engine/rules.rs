//! 本地覆盖规则：编译、热更新与按序匹配。

use super::{
    Decide, Refusal, Subject,
    config::{Config, Profile},
    files::Stamp,
    groups::Groups,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    fs, io,
    ops::RangeInclusive,
    path::{Path, PathBuf},
    rc::Rc,
};
use twinferry_policy::{Database, Policy, PolicyProfile, Request, address::format_ip};

const INVALID: Refusal = Refusal("invalid");

/// 命中的规则，或默认动作。
pub struct Choice {
    /// `direct`、`reject`、入口，或 `group:` 开头的策略组。
    pub destination: String,
    /// 没有命中任何规则时为空。
    pub rule_id: Option<String>,
}

/// 一个版本的完整规则表。
pub struct Table {
    rules: Vec<Rule>,
    default_entry: String,
    /// 用户是否同意为地址类规则解析域名。
    match_addresses: bool,
}

struct Rule {
    id: String,
    destination: String,
    test: Test,
}

enum Test {
    Process(String),
    Bundle(String),
    Port(RangeInclusive<u16>),
    Keyword(String),
    /// 精确域名和后缀。
    Name(Policy),
    GeoSite(Policy),
    /// 单个地址、网段和 GeoIP。
    Address(Policy),
}

impl Table {
    fn compile(profile: &Profile, default_entry: &str, match_addresses: bool, groups: &Groups) -> Decide<Self> {
        if profile.mode.as_deref().is_some_and(|mode| mode != "proxy") {
            return Err(Refusal("unsupported"));
        }
        if !groups.is_valid(default_entry) {
            return Err(INVALID);
        }
        let mut seen = HashSet::new();
        let mut rules = Vec::new();
        for rule in &profile.rules {
            let id = rule["id"].as_str().filter(|id| is_id(id) && seen.insert(*id)).ok_or(INVALID)?;
            match rule["enabled"] {
                Value::Null | Value::Bool(true) => {}
                Value::Bool(false) => continue,
                _ => return Err(INVALID),
            }
            let destination = match (rule["action"].as_str(), &rule["endpointID"]) {
                (Some("proxy"), Value::Null) => default_entry,
                (Some("proxy"), Value::String(entry)) => entry,
                (Some(action @ ("direct" | "reject")), Value::Null) => action,
                _ => return Err(INVALID),
            };
            // 代理规则只能指向入口或策略组，不能借缺省或指定的入口变成直连。
            let is_proxied = rule["action"] == "proxy";
            if is_proxied && matches!(destination, "direct" | "reject")
                || !groups.is_valid(destination)
                || !rule["routeID"].is_null()
            {
                return Err(INVALID);
            }
            rules.push(Rule { id: id.to_owned(), destination: destination.to_owned(), test: Test::new(rule)? });
        }
        Ok(Self { rules, default_entry: default_entry.to_owned(), match_addresses })
    }

    pub async fn choose(&self, subject: &Subject<'_>) -> Decide<Choice> {
        for rule in &self.rules {
            if rule.test.matches(subject, self.match_addresses).await? {
                return Ok(Choice { destination: rule.destination.clone(), rule_id: Some(rule.id.clone()) });
            }
        }
        Ok(Choice { destination: self.default_entry.clone(), rule_id: None })
    }

    /// 能否把这个域名的真实地址直接交给系统。
    ///
    /// 此时还没有应用、业务端口或解析后的地址。未能排除更高优先级的规则时不许可，也不按地址猜测以后连接的域名。
    pub fn allows_direct_dns(&self, host: &str) -> bool {
        for rule in &self.rules {
            let (is_match, is_exact) = match &rule.test {
                Test::Name(policy) => (is_hit(policy, host), true),
                Test::GeoSite(policy) => (is_hit(policy, host), false),
                Test::Keyword(word) => (Ok(host.contains(word)), false),
                Test::Process(_) | Test::Bundle(_) | Test::Port(_) | Test::Address(_) => return false,
            };
            match is_match {
                Ok(false) => {}
                Ok(true) => return is_exact && rule.destination == "direct",
                Err(_) => return false,
            }
        }
        false
    }
}

impl Test {
    fn new(rule: &Value) -> Decide<Self> {
        let value = rule["value"].as_str().filter(|value| !value.trim().is_empty() && !value.contains('\0'));
        let value = value.ok_or(INVALID)?;
        Ok(match rule["type"].as_str() {
            Some("process") => Self::Process(value.to_owned()),
            Some("bundle") => Self::Bundle(value.to_owned()),
            Some("port") => Self::Port(ports(value).ok_or(INVALID)?),
            Some("keyword") => Self::Keyword(value.to_lowercase()),
            Some("domain" | "suffix") => Self::Name(policy(rule)?),
            Some("geosite") => Self::GeoSite(policy(rule)?),
            Some("ip" | "cidr" | "geoip") => Self::Address(policy(rule)?),
            _ => return Err(Refusal("unsupported")),
        })
    }

    async fn matches(&self, subject: &Subject<'_>, match_addresses: bool) -> Decide<bool> {
        // 查不到来源不等于没有命中：后面的规则或默认动作可能会放行它。
        let known =
            |field: &Option<String>| field.clone().filter(|name| !name.is_empty()).ok_or(Refusal("owner_unknown"));
        Ok(match self {
            Self::Process(name) => known(&subject.owner().await.process)? == *name,
            Self::Bundle(bundle) => known(&subject.owner().await.bundle)? == *bundle,
            Self::Port(ports) => ports.contains(&subject.port),
            Self::Keyword(word) => subject.address.is_none() && subject.host.contains(word),
            // 只为这一条取地址：后面的规则仍按原域名判定，代理也不会拿到解析结果。
            Self::Address(policy) if match_addresses && subject.address.is_none() => {
                is_hit(policy, &format_ip(subject.resolve().await?))?
            }
            Self::Name(policy) | Self::GeoSite(policy) | Self::Address(policy) => is_hit(policy, subject.host)?,
        })
    }
}

/// 名称规范化、双栈范围和离线分类与入口自己的分流规则相同。逐条编译，命中的次序只由规则表决定。
pub(super) fn policy(rule: &Value) -> Decide<Policy> {
    let mut rule = rule.clone();
    // 入口的规则没有拒绝这一动作。这里只借用匹配条件，去向另行记录。
    rule["action"] = "proxy".into();
    let profile = PolicyProfile::from(json!({ "mode": "proxy", "rules": [rule] }));
    Policy::new(&profile, &Database::bundled()).map_err(|_| INVALID)
}

pub(super) fn is_hit(policy: &Policy, host: &str) -> Decide<bool> {
    let decision = policy.decide(&Request { host: Some(host), ..Request::default() }).map_err(|_| INVALID)?;
    Ok(decision.rule_id.is_some())
}

/// 单个端口，或以 `-` 相连的范围。
pub(super) fn ports(text: &str) -> Option<RangeInclusive<u16>> {
    let port = |text: &str| {
        let is_number = matches!(text.len(), 1..=5) && text.bytes().all(|byte| byte.is_ascii_digit());
        text.parse::<u16>().ok().filter(|port| is_number && *port > 0)
    };
    let (first, last) = text.split_once('-').unwrap_or((text, text));
    let range = port(first)?..=port(last)?;
    (!range.is_empty()).then_some(range)
}

/// 入口和规则的标识。它们会出现在事件里。
pub fn is_id(text: &str) -> bool {
    matches!(text.len(), 1..=128) && text.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
}

/// 当前的规则表和它的热更新来源。
pub struct Rules {
    groups: Rc<Groups>,
    default_entry: String,
    match_addresses: bool,
    file: Option<PathBuf>,
    observed: Cell<Option<Observed>>,
    current: RefCell<Rc<Table>>,
}

/// 上次查看热更新文件时的状态。同一状态只处理一次，无效的版本也不反复读取。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Observed {
    Missing,
    Unreadable,
    File(Stamp),
}

impl Rules {
    pub fn new(config: &Config, groups: Rc<Groups>) -> Decide<Self> {
        let match_addresses = config.dns.match_addresses;
        let table = Table::compile(&config.profile, &config.default_entry, match_addresses, &groups)?;
        Ok(Self {
            groups,
            default_entry: config.default_entry.clone(),
            match_addresses,
            file: config.profile_path.clone(),
            observed: Cell::new(None),
            current: RefCell::new(Rc::new(table)),
        })
    }

    /// 当前版本。判定开始时取出一次，正在等待归属或解析的连接不受之后的更新影响。
    pub fn current(&self) -> Rc<Table> {
        self.current.borrow().clone()
    }

    /// 查看热更新文件。采用了新版本时为 `true`，内容无效、继续使用原来的版本时为 `false`，没有变化时没有结果。
    pub fn refresh(&self) -> Option<bool> {
        let file = self.file.as_deref()?;
        let metadata = fs::symlink_metadata(file);
        let observed = match &metadata {
            Ok(metadata) => Observed::File(Stamp::of(metadata)),
            Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
                Observed::Missing
            }
            Err(_) => Observed::Unreadable,
        };
        // 第一次发布之前没有文件，这不是错误。
        if self.observed.get().unwrap_or(Observed::Missing) == observed {
            return None;
        }
        self.observed.set(Some(observed));
        let is_file = metadata.is_ok_and(|metadata| metadata.is_file());
        let table = is_file.then(|| self.load(file)).flatten();
        let is_adopted = table.is_some();
        if let Some(table) = table {
            self.current.replace(Rc::new(table));
        }
        Some(is_adopted)
    }

    fn load(&self, file: &Path) -> Option<Table> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Update {
            mode: String,
            rules: Vec<Value>,
        }
        let Update { mode, rules } = serde_json::from_slice(&fs::read(file).ok()?).ok()?;
        let profile = Profile { mode: Some(mode), rules };
        Table::compile(&profile, &self.default_entry, self.match_addresses, &self.groups).ok()
    }
}
