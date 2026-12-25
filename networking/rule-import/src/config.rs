use crate::{
    MAX_RULES, mrs,
    rules::{self, Rule, symbol},
    yaml::{self, Node, at},
};
use serde::Serialize;
use std::collections::BTreeSet;

const MAX_NAMES: usize = 256;
const MAX_PROVIDERS: usize = 32;

#[derive(Default, Serialize)]
pub struct Imported {
    rules: Vec<Rule>,
    providers: Vec<Provider>,
    policies: Vec<String>,
    groups: Vec<Group>,
}

#[derive(Serialize)]
struct Group {
    name: String,
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Serialize)]
struct Provider {
    name: String,
    format: String,
    behavior: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    interval: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rules: Option<Vec<Rule>>,
}

fn check_format(format: &str, behavior: &str) -> Result<(), &'static str> {
    match (format, behavior) {
        ("yaml" | "text" | "mrs", "domain" | "ipcidr") | ("yaml" | "text", "classical") => Ok(()),
        ("mrs", _) => Err("MRS 仅支持 domain 或 ipcidr"),
        _ => Err("不支持的规则集合格式或行为"),
    }
}

fn sequence(node: &Node, behavior: &str, budget: &mut usize) -> Result<Vec<Rule>, String> {
    let list = node.list()?;
    if list.is_empty() || list.len() > *budget {
        return Err(at(node.line, "规则列表为空或规则总数超过 100000 条"));
    }
    *budget -= list.len();
    list.iter()
        .map(|item| rules::parse(item.text()?, item.line, behavior))
        .collect()
}

fn provider(name: &str, node: &Node, budget: &mut usize) -> Result<Provider, String> {
    let fields = node.fields()?;
    let name = symbol(name, node.line)?;
    let kind = node.require("type")?.text()?;
    let behavior = node.require("behavior")?.text()?;
    let format = fields
        .get("format")
        .map(Node::text)
        .transpose()?
        .unwrap_or("yaml");
    check_format(format, behavior).map_err(|why| at(node.line, why))?;
    let interval = fields
        .get("interval")
        .map(|n| {
            n.text()?
                .parse::<u32>()
                .map_err(|_| at(n.line, "更新间隔应为非负整数秒"))
        })
        .transpose()?;
    for (field, value) in fields {
        match (kind, field.as_str()) {
            (_, "type" | "format" | "behavior" | "interval")
            | ("inline", "payload")
            | ("http", "url")
            | ("http" | "file", "path") => (),
            (_, "size-limit") if value.text()? == "0" => (),
            _ => {
                return Err(at(
                    value.line,
                    "不支持该规则集参数，请检查类型、下载选项与附加字段",
                ));
            }
        }
    }

    // Only the GUI can authorize an exact nested URL or pick a local file.
    // Never pass paths, request headers, proxy references or credentials through.
    let mut result = Provider {
        name,
        behavior: behavior.to_owned(),
        format: format.to_owned(),
        interval,
        rules: None,
        url: None,
    };
    match kind {
        "inline" => {
            if format == "mrs" {
                return Err(at(node.line, "内联规则集不使用 MRS"));
            }
            result.rules = Some(sequence(node.require("payload")?, behavior, budget)?);
        }
        "file" => (),
        "http" => {
            let item = node.require("url")?;
            let url = item.text()?;
            let host = url
                .strip_prefix("https://")
                .and_then(|tail| tail.split(['/', '?']).next());
            if url.len() > 4096
                || url.contains(['#', '\\'])
                || url.contains(char::is_whitespace)
                || host.is_none_or(|h| h.is_empty() || h.contains('@'))
            {
                return Err(at(item.line, "规则集需要无登录信息的 HTTPS 地址"));
            }
            result.url = Some(url.to_owned());
        }
        _ => return Err(at(node.line, "不支持的规则集来源类型")),
    }
    Ok(result)
}

fn groups(node: &Node) -> Result<Vec<Group>, String> {
    let list = node.list()?;
    if list.len() > MAX_NAMES {
        return Err(at(node.line, "策略组超过 256 个"));
    }
    let mut seen = BTreeSet::new();
    list.iter()
        .map(|item| {
            let name = rules::target(item.require("name")?.text()?, item.line)?;
            if matches!(name.as_str(), "DIRECT" | "REJECT") || !seen.insert(name.clone()) {
                return Err(at(item.line, "策略组名称重复或占用保留动作"));
            }
            let kind = item.require("type")?.text()?;
            if !matches!(
                kind,
                "select" | "url-test" | "fallback" | "load-balance" | "relay"
            ) {
                return Err(at(item.line, "不支持的策略组类型"));
            }
            Ok(Group {
                name,
                kind: kind.to_owned(),
            })
        })
        .collect()
}

fn config(root: &Node) -> Result<Imported, String> {
    let fields = root.fields()?;
    if let Some(item) = fields.get("payload") {
        return Err(at(item.line, "独立 payload 需明确选择规则集行为"));
    }
    let mut budget = MAX_RULES;
    let rules = sequence(root.require("rules")?, "config", &mut budget)?;
    let mut providers = Vec::new();
    let mut policies = Vec::new();
    let mut symbols = BTreeSet::new();
    let mut referenced = BTreeSet::new();
    let declared = fields.get("rule-providers").map(Node::fields).transpose()?;
    for rule in &rules {
        if let Some(name) = &rule.policy
            && symbols.insert(name)
        {
            if symbols.len() > MAX_NAMES {
                return Err(at(rule.line, "目标策略超过 256 个"));
            }
            policies.push(name.clone());
        }
        if rule.kind == "RULE-SET" && referenced.insert(&rule.value) {
            if referenced.len() > MAX_PROVIDERS {
                return Err(at(rule.line, "引用的规则集合超过 32 个"));
            }
            let node = declared
                .and_then(|items| items.get(&rule.value))
                .ok_or_else(|| at(rule.line, "引用了未定义的规则集合"))?;
            providers.push(provider(&rule.value, node, &mut budget)?);
        }
    }
    let groups = fields
        .get("proxy-groups")
        .map(groups)
        .transpose()?
        .unwrap_or_default();
    Ok(Imported {
        rules,
        providers,
        policies,
        groups,
    })
}

pub fn import(format: &str, behavior: &str, data: &[u8]) -> Result<Imported, String> {
    if format != "yaml" || behavior != "config" {
        check_format(format, behavior)?;
    }
    let mut result = Imported::default();
    if format == "mrs" {
        for (index, value) in mrs::decode(data, behavior)?.iter().enumerate() {
            result.rules.push(rules::parse(value, index + 1, behavior)?);
        }
    } else {
        let text = std::str::from_utf8(data).map_err(|_| "规则文件需要 UTF-8 编码")?;
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        if format == "yaml" {
            let root = yaml::parse(text)?;
            if behavior == "config" {
                return config(&root);
            }
            if root.fields()?.contains_key("rules") {
                return Err(at(root.line, "完整配置请选择 rules 模式"));
            }
            let mut budget = MAX_RULES;
            result.rules = sequence(root.require("payload")?, behavior, &mut budget)?;
        } else {
            for (index, line) in text.lines().enumerate() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
                    continue;
                }
                if result.rules.len() == MAX_RULES {
                    return Err(at(index + 1, "规则总数超过 100000 条"));
                }
                result.rules.push(rules::parse(line, index + 1, behavior)?);
            }
        }
    }
    if result.rules.is_empty() {
        return Err("规则集合为空".into());
    }
    Ok(result)
}
