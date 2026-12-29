//! 分流决策与 IP 路由投影。

use crate::{
    address::{Range, cidrs, coalesce, contains, overlaps, parse_ip, parse_range, subtract},
    archive::Region,
    database::Database,
    domains::{matches_suffix, normalize},
    rule::{Action, AddressTest, Decision, NameTest, Rule, Target, Test},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::sync::LazyLock;
use wataru_base::{Fault, Result};

/// 始终直连，优先于所有用户规则。
static SYSTEM: LazyLock<Vec<Range>> =
    LazyLock::new(|| ranges(&["0.0.0.0", "127.0.0.0/8", "224.0.0.0/4", "255.255.255.255", "::", "::1", "ff00::/8"]));
static LAN: LazyLock<Vec<Range>> = LazyLock::new(|| {
    ranges(&[
        "10.0.0.0/8",
        "100.64.0.0/10",
        "169.254.0.0/16",
        "172.16.0.0/12",
        "192.168.0.0/16",
        "fc00::/7",
        "fe80::/10",
    ])
});

fn ranges(texts: &[&str]) -> Vec<Range> {
    coalesce(texts.iter().map(|text| parse_range(text).expect("内置网段格式正确")).collect())
}

/// 用户保存的分流策略，原样保留收到的 JSON，缺少的字段取默认值。
///
/// 反序列化不校验内容。错误统一由 [`Policy::new`] 报告，才能带上规则序号和 `ERR_POLICY`。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PolicyProfile(Value);

impl Default for PolicyProfile {
    /// 智能分流，没有用户规则。
    fn default() -> Self {
        Self(Value::Object(Map::new()))
    }
}

impl From<Value> for PolicyProfile {
    fn from(profile: Value) -> Self {
        Self(profile)
    }
}

impl PolicyProfile {
    /// 收到的原文。
    pub fn as_value(&self) -> &Value {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Smart,
    Proxy,
    Auto,
    Custom,
    Direct,
}

/// 一次业务请求的目标。固定映射、线路拨号和引导解析不是业务请求，不能拿来判定。
#[derive(Clone, Copy, Debug, Default)]
pub struct Request<'a> {
    /// 域名或 IP，IPv6 可以带方括号和 zone。
    pub host: Option<&'a str>,
    /// 与 `host` 取自同一次请求的地址；`host` 本身是 IP 时忽略。
    pub ip: Option<&'a str>,
    /// 系统提供的应用签名标识。
    pub app: Option<&'a str>,
    /// 由本产品的组件自身发起。
    pub component: bool,
}

/// 按地址规则接管流量的系统路由，互不重叠，按地址升序。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Projection {
    pub included: Vec<String>,
    pub excluded: Vec<String>,
    /// 无法表示为 IP 路由的规则标识：不按地址匹配、指定了出口或线路，或者要求拒绝。
    pub unsupported: Vec<String>,
}

/// 编译后的决策表。不查 DNS，也不从共享的 IP 反推域名。
#[derive(Debug)]
pub struct Policy {
    mode: Mode,
    /// 优先于用户规则的固定条目。
    reserved: [(Test, Decision); 2],
    rules: Vec<Rule>,
    /// 用户规则都没有命中时依次尝试的分类。
    defaults: Vec<(Test, Decision)>,
    fallback: Decision,
    conflicts: Vec<String>,
    database: Database,
}

impl Policy {
    /// 校验并编译策略。失败时 `code` 为 `ERR_POLICY`，`field` 为 `policy`。
    pub fn new(profile: &PolicyProfile, database: &Database) -> Result<Self> {
        Self::compile(profile, database, false).map_err(|fault| fault.or_code("ERR_POLICY").with_field("policy"))
    }

    /// 默认出口是本机时的策略：用户规则照常生效，没有命中的目标全部直连，不看分流模式。
    pub fn local(profile: &PolicyProfile, database: &Database) -> Result<Self> {
        Self::compile(profile, database, true).map_err(|fault| fault.or_code("ERR_POLICY").with_field("policy"))
    }

    fn compile(profile: &PolicyProfile, database: &Database, local: bool) -> Result<Self> {
        let invalid = || Fault::plain("分流模式、默认动作或规则集合无效");
        let profile = profile.0.as_object().ok_or_else(invalid)?;
        let mode = match profile.get("mode").map(Value::as_str) {
            None | Some(Some("smart")) => Mode::Smart,
            Some(Some("proxy")) => Mode::Proxy,
            Some(Some("auto")) => Mode::Auto,
            Some(Some("custom")) => Mode::Custom,
            Some(Some("direct")) => Mode::Direct,
            _ => return Err(invalid()),
        };
        let action = |field: &str, default| match profile.get(field).map(Value::as_str) {
            None => Ok(default),
            Some(Some("direct")) => Ok(Action::Direct),
            Some(Some("proxy")) => Ok(Action::Proxy),
            Some(Some("auto")) => Ok(Action::Auto),
            Some(Some("reject")) => Ok(Action::Reject),
            _ => Err(invalid()),
        };
        let default_action = action("defaultAction", Action::Proxy)?;
        let unknown_action = action("unknownAction", Action::Auto)?;
        let rules = match profile.get("rules") {
            None => &[],
            Some(Value::Array(rules)) => &rules[..],
            Some(_) => return Err(invalid()),
        };
        let rules = Rule::compile(rules)?;
        // 以上仍按原来的模式检查，切到本机直连不能掩盖一份无效的策略。
        let mode = if local { Mode::Direct } else { mode };

        let name = |test, action, reason| (Test::Name(test), Decision::new(action, reason));
        let address = |test, action, reason| (Test::Address(test), Decision::new(action, reason));
        let mut defaults = Vec::new();
        if mode != Mode::Proxy {
            defaults.push(address(AddressTest::Ranges(LAN.clone()), Action::Direct, "局域网或私有地址"));
            defaults.push(name(NameTest::Local, Action::Direct, "内网名称"));
        }
        // 域名分类先于地址分类：网站常由另一地区的 CDN 提供服务。
        if mode == Mode::Smart {
            defaults.push(name(NameTest::GeoSite(Region::Cn), Action::Direct, "GeoSite · 中国大陆"));
            defaults.push(name(NameTest::GeoSite(Region::Foreign), Action::Proxy, "GeoSite · 境外"));
            defaults.push(address(AddressTest::GeoIp(Region::Cn), Action::Direct, "GeoIP · 中国大陆"));
            defaults.push(address(AddressTest::GeoIp(Region::Foreign), Action::Proxy, "GeoIP · 境外"));
        }
        let fallback = match mode {
            Mode::Smart => Decision::new(unknown_action, "未分类目标"),
            Mode::Custom => Decision::new(default_action, "自定义默认动作"),
            Mode::Direct if local => Decision::new(Action::Direct, "默认出口 · 本机直连"),
            Mode::Direct => Decision::new(Action::Direct, "全局直连"),
            Mode::Proxy => Decision::new(Action::Proxy, "全局代理"),
            Mode::Auto => Decision::new(Action::Auto, "自动代理"),
        };
        Ok(Self {
            mode,
            reserved: [
                address(AddressTest::Ranges(SYSTEM.clone()), Action::Direct, "本机回环或系统保留地址"),
                name(NameTest::Suffix("localhost".to_owned()), Action::Direct, "本机名称"),
            ],
            conflicts: find_conflicts(&rules, database),
            rules,
            defaults,
            fallback,
            database: database.clone(),
        })
    }

    /// 判定一个目标，采用第一条命中的条目。目标无效时 `code` 为 `ERR_POLICY_TARGET`。
    pub fn decide(&self, request: &Request<'_>) -> Result<Decision> {
        if request.component {
            return Ok(Decision::new(Action::Direct, "Wataru 组件自身通信"));
        }
        let target = identify(request).map_err(|fault| fault.or_code("ERR_POLICY_TARGET"))?;
        if target.name.as_deref() == Some(".") {
            return Ok(Decision::new(Action::Direct, "根域查询"));
        }
        let hit = self.entries().find(|(test, _)| test.matches(&target, &self.database));
        Ok(hit.map_or(&self.fallback, |(_, decision)| decision).clone())
    }

    /// 有序决策表。逐流判定和路由投影共用它，两者的优先级不会各走各的。
    fn entries(&self) -> impl DoubleEndedIterator<Item = (&Test, &Decision)> {
        fn split((test, decision): &(Test, Decision)) -> (&Test, &Decision) {
            (test, decision)
        }
        let rules = self.rules.iter().map(|rule| (&rule.test, &rule.decision));
        self.reserved.iter().map(split).chain(rules).chain(self.defaults.iter().map(split))
    }

    /// 在接管前把地址规则投影成系统路由。`bypass` 是必须留在隧道外的地址，`tunnel_dns` 必须经隧道访问。
    ///
    /// IP 包没有可以重拨的建链阶段，`auto` 按进入隧道处理。
    pub fn routes(&self, bypass: &[String], tunnel_dns: &[String]) -> Result<Projection> {
        let outside = coalesce(bypass.iter().map(|text| parse_range(text)).collect::<Result<_>>()?);
        let resolvers = tunnel_dns.iter().map(|text| {
            let ip =
                parse_ip(text).filter(|ip| !text.contains('%') && !contains(&SYSTEM, *ip) && !contains(&outside, *ip));
            ip.map(Range::single).ok_or_else(|| {
                let message = format!("隧道 DNS 需要有效的独立 IP，不能使用系统保留地址或排除地址：{text}");
                Fault::new("ERR_POLICY_DNS_ROUTE", message).with_field("dnsServers")
            })
        });
        let resolvers = coalesce(resolvers.collect::<Result<_>>()?);
        self.check_infrastructure(&outside, &resolvers)?;

        if self.fallback.action == Action::Reject {
            return Err(Fault::new("ERR_POLICY", "系统路由无法表达“拒绝未匹配的目标”").with_field("policy"));
        }
        let capture = self.fallback.action != Action::Direct;
        let entries = self.entries().rev().map(|(test, decision)| (test, decision.action));
        let [outside, resolvers] = [outside, resolvers].map(|ranges| Test::Address(AddressTest::Ranges(ranges)));
        // 从低优先级往高叠加，得到与默认去向相反的全部地址。
        let mut exceptions: Vec<Range> = Vec::new();
        for (test, action) in entries.chain([(&resolvers, Action::Proxy), (&outside, Action::Direct)]) {
            let Test::Address(test) = test else { continue };
            if (action != Action::Direct) != capture {
                exceptions.extend(test.ranges(&self.database));
                exceptions = coalesce(exceptions);
            } else if !exceptions.is_empty() {
                // 没有例外时不取区间，避免解压用不到的分组。
                exceptions = subtract(&exceptions, test.ranges(&self.database));
            }
        }
        let prefixes = cidrs(&exceptions);
        let unsupported = self.rules.iter().filter(|Rule { test, decision, .. }| {
            !matches!(test, Test::Address(_))
                || decision.endpoint_id.is_some()
                || decision.route_id.is_some()
                || decision.action == Action::Reject
        });
        let unsupported = unsupported.filter_map(|rule| rule.decision.rule_id.clone()).collect();
        if !capture {
            return Ok(Projection { included: prefixes, excluded: Vec::new(), unsupported });
        }
        // 整个地址族都排除时，不下发相互矛盾的两条默认路由。
        let (whole, excluded): (Vec<_>, Vec<_>) =
            prefixes.into_iter().partition(|prefix| prefix == "0.0.0.0/0" || prefix == "::/0");
        let included = ["0.0.0.0/0", "::/0"].map(str::to_owned).into_iter().filter(|prefix| !whole.contains(prefix));
        Ok(Projection { included: included.collect(), excluded, unsupported })
    }

    /// 用户的强制规则不能覆盖防环排除项和隧道 DNS。
    ///
    /// 只检查尚未被更高优先级规则认领的部分：先直连一个线路端点、再代理所在的整个网段可以表达；
    /// 次序反过来则必须报错，不能静默放行那个端点。默认分类不是强制规则，不参与检查。
    fn check_infrastructure(&self, outside: &[Range], resolvers: &[Range]) -> Result<()> {
        let mut bypass = subtract(outside, &SYSTEM);
        let mut dns = resolvers.to_vec();
        for Rule { test, decision: Decision { action, reason, .. }, .. } in &self.rules {
            let Test::Address(test) = test else { continue };
            if bypass.is_empty() && dns.is_empty() {
                break;
            }
            let ranges = test.ranges(&self.database);
            if *action == Action::Reject {
                // 投影会把它列为无法表达，这里不必再判断它与排除项的关系。
                continue;
            }
            if *action == Action::Proxy {
                if overlaps(&bypass, ranges) {
                    let message = format!("{reason}：强制代理范围与 TUN 防循环排除项冲突。");
                    return Err(Fault::new("ERR_POLICY_BYPASS_ROUTE", message).with_field("policy"));
                }
                dns = subtract(&dns, ranges);
            } else {
                if overlaps(&dns, ranges) {
                    let message = format!("{reason}：强制直连范围与隧道 DNS 地址冲突。");
                    return Err(Fault::new("ERR_POLICY_DNS_ROUTE", message).with_field("dnsServers"));
                }
                bypass = subtract(&bypass, ranges);
            }
        }
        Ok(())
    }

    /// 供用户调整次序的提示：规则之间的重叠，以及不会生效的代理规则。
    pub fn conflicts(&self) -> &[String] {
        &self.conflicts
    }

    /// 编译时使用的规则库版本。
    pub fn version(&self) -> &str {
        self.database.version()
    }

    /// 仅在全局直连且没有已启用的代理规则时为否，此时不必检查线路，也不需要隧道 DNS。
    pub fn may_proxy(&self) -> bool {
        self.mode != Mode::Direct || self.rules.iter().any(|rule| rule.decision.action == Action::Proxy)
    }
}

fn identify<'a>(request: &Request<'a>) -> Result<Target<'a>> {
    let (mut name, mut address) = (None, None);
    if let Some(host) = request.host {
        let host = host.strip_prefix('[').and_then(|host| host.strip_suffix(']')).unwrap_or(host);
        address = parse_ip(host);
        if address.is_none() {
            let ascii = normalize(host)?;
            // 数字主机名（例如 127.1）规范化之后是 IPv4。
            address = parse_ip(&ascii);
            name = address.is_none().then_some(ascii);
        }
    }
    if let (None, Some(ip)) = (address, request.ip) {
        address = Some(parse_ip(ip).ok_or_else(|| Fault::plain("目标 IP 格式错误"))?);
    }
    if address.is_none() && name.is_none() {
        return Err(Fault::plain("缺少目标域名或 IP"));
    }
    Ok(Target { name, address, app: request.app })
}

fn find_conflicts(rules: &[Rule], database: &Database) -> Vec<String> {
    let mut conflicts = Vec::new();
    for (index, rule) in rules.iter().enumerate() {
        let is_reserved = || match &rule.test {
            Test::Name(NameTest::Domain(name) | NameTest::Suffix(name)) => matches_suffix(name, "localhost"),
            Test::Address(test) => overlaps(&SYSTEM, test.ranges(database)),
            _ => false,
        };
        if rule.decision.action == Action::Proxy && is_reserved() {
            conflicts.push(format!("规则 {} 涉及系统保留地址；这些地址始终直连。", rule.position));
        }
        for first in &rules[..index] {
            if !first.test.intersects(&rule.test, database) {
                continue;
            }
            let (a, b) = (&first.decision, &rule.decision);
            let same = (a.action, &a.endpoint_id, &a.route_id) == (b.action, &b.endpoint_id, &b.route_id);
            let relation = if same { "匹配重叠" } else { "动作冲突" };
            conflicts
                .push(format!("规则 {0} 与 {1} {relation}；重叠部分采用规则 {0}。", first.position, rule.position));
        }
    }
    conflicts
}
