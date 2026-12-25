use crate::yaml::at;
use serde::Serialize;
use std::net::IpAddr;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Rule {
    #[serde(rename = "type")]
    pub kind: String,
    pub value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy: Option<String>,
    no_resolve: bool,
    pub line: usize,
}

/// These are the only untrusted labels the host needs to offer in mapping menus.
pub fn symbol(name: &str, line: usize) -> Result<String, String> {
    if name.is_empty()
        || name.len() > 128
        || name.trim() != name
        || name.contains([',', '?', '#', '=', '\\'])
        || name.contains("://")
        || name.chars().any(|c| {
            c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
    {
        return Err(at(line, "策略或规则集名称为空、过长或含不安全字符"));
    }
    Ok(name.to_owned())
}

pub fn target(name: &str, line: usize) -> Result<String, String> {
    // These are control-flow or delivery semantics, not user-named proxies.
    match name {
        "REJECT-DROP" | "PASS" | "PASS-RULE" | "COMPATIBLE" => {
            Err(at(line, "该内置动作无法映射到本地策略"))
        }
        _ => symbol(name, line),
    }
}

fn cidr(value: &str) -> bool {
    let Some((addr, bits)) = value.split_once('/') else {
        return false;
    };
    if bits.starts_with('0') && bits.len() > 1 || !bits.bytes().all(|c| c.is_ascii_digit()) {
        return false;
    }
    match (addr.parse::<IpAddr>(), bits.parse::<u8>()) {
        (Ok(IpAddr::V4(_)), Ok(prefix)) => prefix <= 32,
        (Ok(IpAddr::V6(_)), Ok(prefix)) => prefix <= 128,
        _ => false,
    }
}

fn port(value: &str) -> Option<u16> {
    if value.len() > 5 || !value.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    value.parse().ok().filter(|&p| p > 0)
}

fn ports(value: &str) -> bool {
    value.split('/').all(|segment| {
        if let Some((lo, hi)) = segment.split_once('-') {
            matches!((port(lo),port(hi)), (Some(a), Some(b)) if a <= b)
        } else {
            port(segment).is_some()
        }
    })
}

/// A domain provider uses Clash labels, not the character globs of DOMAIN-WILDCARD.
fn domain(value: &str, provider: bool) -> bool {
    let name = if provider {
        value
            .strip_prefix("+.")
            .or_else(|| value.strip_prefix('.'))
            .unwrap_or(value)
    } else {
        value
    };
    !name.is_empty()
        && name.len() <= 253
        && name.split('.').all(|label| {
            provider && label == "*"
                || !label.is_empty()
                    && label.len() <= 63
                    && label
                        .chars()
                        .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
        })
}

pub fn parse(input: &str, line: usize, behavior: &str) -> Result<Rule, String> {
    let input = input.trim();
    if input.is_empty() || input.len() > 1024 || input.chars().any(char::is_control) {
        return Err(at(line, "规则为空、过长或包含控制字符"));
    }
    let top = behavior == "config";
    let mut parts = input.split(',').map(str::trim);
    let kind = match behavior {
        "domain" => "DOMAIN-SET".to_owned(),
        "ipcidr" => "IP-CIDR".to_owned(),
        _ => parts.next().unwrap_or_default().to_ascii_uppercase(),
    };
    let value = match behavior {
        "domain" | "ipcidr" => {
            parts.next();
            if parts.next().is_some() {
                return Err(at(line, "域名或网段集合每条只能包含一个匹配值"));
            }
            input
        }
        _ if kind == "MATCH" && top => "",
        _ => parts.next().ok_or_else(|| at(line, "缺少匹配值"))?,
    };
    if value.len() > 512 || (value.is_empty() && kind != "MATCH") {
        return Err(at(line, "匹配值为空或超过 512 字节"));
    }
    let valid = match kind.as_str() {
        "DOMAIN" | "DOMAIN-SUFFIX" => domain(value, false),
        "DOMAIN-SET" if behavior == "domain" => domain(value, true),
        "DOMAIN-KEYWORD" | "DOMAIN-WILDCARD" => {
            !value.contains(['/', ':', '#', '@']) && !value.contains(char::is_whitespace)
        }
        "IP-CIDR" | "IP-CIDR6" => cidr(value),
        "GEOIP" | "GEOSITE" => !value.contains(char::is_whitespace),
        "DST-PORT" | "SRC-PORT" => ports(value),
        "PROCESS-NAME" | "PROCESS-NAME-WILDCARD" => !value.contains(['/', '\\']),
        "NETWORK" => value.eq_ignore_ascii_case("tcp") || value.eq_ignore_ascii_case("udp"),
        "MATCH" if top => true,
        "RULE-SET" if top => {
            symbol(value, line)?;
            true
        }
        "MATCH" | "RULE-SET" | "SUB-RULE" => {
            return Err(at(line, "规则集合不支持 MATCH、RULE-SET 或 SUB-RULE"));
        }
        _ => return Err(at(line, "不支持该规则类型，请检查数据源")),
    };
    if !valid {
        return Err(at(line, "匹配值格式错误"));
    }
    let policy = if top {
        Some(target(parts.next().unwrap_or_default(), line)?)
    } else {
        None
    };
    let no_resolve = match parts.next() {
        None => false,
        Some("no-resolve")
            if matches!(kind.as_str(), "IP-CIDR" | "IP-CIDR6" | "GEOIP" | "RULE-SET") =>
        {
            true
        }
        _ => return Err(at(line, "不支持该修饰符或额外的目标策略")),
    };
    if parts.next().is_some() {
        return Err(at(line, "规则包含多余参数"));
    }
    Ok(Rule {
        kind,
        value: value.to_owned(),
        policy,
        no_resolve,
        line,
    })
}
