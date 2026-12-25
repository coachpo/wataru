//! 用户订阅的生效快照。
//!
//! 控制台把用户确认过的来源编译成一个文件，以原子替换发布。这里只读取它的内容，不访问来源里的地址和路径，
//! 也不执行其中的策略组定义或程序。

mod json;

use super::{
    Decide, Refusal, Subject,
    config::Config,
    matcher::{Condition, Invalid, Rule, Table},
};
use json::Json;
use rustix::fs::OFlags;
use serde_json::json;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    fs::{self, Metadata, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process,
    rc::Rc,
};

const MAX_BYTES: u64 = 48 * 1024 * 1024;

/// 命中的订阅规则。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Match {
    pub source_id: String,
    pub rule_id: String,
    pub target: String,
}

/// 当前生效的订阅。
pub struct Subscriptions {
    file: PathBuf,
    /// 用户启用了订阅，没有可用的规则就不能开始接管。
    required: bool,
    is_valid: Box<dyn Fn(&str) -> bool>,
    pub(super) state: RefCell<State>,
}

#[derive(Default)]
pub(super) struct State {
    active: Option<Rc<Compiled>>,
    /// 最近读过的文件版本，读取失败的也算。
    observed: Option<Stamp>,
    /// 最近一次更新失败的原因，成功后清除。
    pub(super) failure: Option<Invalid>,
}

impl Subscriptions {
    /// 没有配置订阅快照时返回 `None`。`is_valid` 核对策略映射的目标。
    pub fn open(config: &Config, is_valid: impl Fn(&str) -> bool + 'static) -> Result<Option<Self>, Refusal> {
        let Some(file) = config.subscriptions_path.clone() else { return Ok(None) };
        if !file.is_absolute() {
            return Err(Refusal("subscription_invalid"));
        }
        let required = config.require_subscriptions;
        let subscriptions = Self { file, required, is_valid: Box::new(is_valid), state: RefCell::default() };
        subscriptions.current()?;
        Ok(Some(subscriptions))
    }

    /// 一次判定只使用一个版本：等待归属或解析期间发布的更新，对之后的连接才生效。
    pub async fn choose(&self, subject: &Subject<'_>) -> Decide<Option<Match>> {
        let Some(rules) = self.current()? else { return Ok(None) };
        let hit = rules.table.find(subject).await?;
        Ok(hit.map(|rank| {
            let Decision { source, line, target } = &rules.decisions[rank];
            Match { source_id: source.to_string(), rule_id: line.to_string(), target: target.to_string() }
        }))
    }

    /// 核对文件是否已更新，返回生效的规则。新版本无效时保留上一份，从未有过有效版本才报错。
    fn current(&self) -> Decide<Option<Rc<Compiled>>> {
        let mut state = self.state.borrow_mut();
        if let Err(failure) = self.update(&mut state) {
            state.failure = Some(failure);
        }
        match &state.active {
            None if state.failure.is_some() => Err(Refusal("subscription_invalid")),
            active => Ok(active.clone()),
        }
    }

    fn update(&self, state: &mut State) -> Result<(), Invalid> {
        let stamp = match fs::symlink_metadata(&self.file) {
            Ok(metadata) => Stamp::of(&metadata),
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(Invalid::new("无法读取订阅快照")),
            // 还没有发布过订阅。
            Err(_) if state.observed.is_none() && !self.required => return Ok(()),
            Err(_) => return Err(Invalid::new("订阅快照缺失")),
        };
        if state.observed == Some(stamp) {
            return Ok(());
        }
        state.observed = Some(stamp);
        let data = read(&self.file, stamp)?;
        let snapshot = Json::parse(&data).ok_or(Invalid::new("无法读取订阅快照"))?;
        let rules = Compiled::new(&snapshot, &*self.is_valid)?;
        if self.required && state.active.is_none() && rules.decisions.is_empty() {
            return Err(Invalid::new("缺少启用的订阅"));
        }
        state.active = Some(Rc::new(rules));
        state.failure = None;
        Ok(())
    }
}

/// 文件的身份与内容版本。
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    modified: (i64, i64),
    changed: (i64, i64),
    size: u64,
}

impl Stamp {
    fn of(metadata: &Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            size: metadata.size(),
        }
    }
}

/// 读取身份为 `expected` 的普通文件，不跟随链接，也不在管道等特殊文件上等待。
fn read(file: &Path, expected: Stamp) -> Result<Vec<u8>, Invalid> {
    let unreadable = |_| Invalid::new("无法读取订阅快照");
    let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let source = OpenOptions::new().read(true).custom_flags(flags.bits() as i32).open(file).map_err(unreadable)?;
    let metadata = source.metadata().map_err(unreadable)?;
    if !metadata.is_file() || metadata.size() > MAX_BYTES || Stamp::of(&metadata) != expected {
        return Err(Invalid::new("订阅快照不可用或过大"));
    }
    let mut data = Vec::new();
    // 多要一个字节，文件变长时也能发现。
    (&source).take(expected.size + 1).read_to_end(&mut data).map_err(unreadable)?;
    if data.len() as u64 != expected.size || Stamp::of(&source.metadata().map_err(unreadable)?) != expected {
        return Err(Invalid::new("读取期间订阅已改变"));
    }
    Ok(data)
}

/// 一份快照编译成的规则。`decisions` 与表中的条件一一对应。
#[derive(Default)]
struct Compiled {
    table: Table,
    decisions: Vec<Decision>,
}

struct Decision {
    source: Rc<str>,
    line: u64,
    target: Rc<str>,
}

impl Compiled {
    fn new(snapshot: &Json<'_>, is_valid: &dyn Fn(&str) -> bool) -> Result<Self, Invalid> {
        let known = snapshot.has_only(&["version", "revision", "sources"])
            && snapshot.get("version").number() == Some(1.0)
            && snapshot.get("revision").text().is_some_and(is_uuid);
        let sources = snapshot.get("sources").list().filter(|sources| known && sources.len() <= 50);
        let mut compiled = Self::default();
        let mut budget = Budget::default();
        let mut ids = HashSet::new();
        for source in sources.ok_or(Invalid::new("订阅快照格式、版本或来源数量无效"))? {
            let id = source.get("id").text().filter(|id| is_uuid(id) && ids.insert(*id));
            let id = id.ok_or(Invalid::new("订阅标识无效或重复"))?;
            let added = compiled.add(id, source, &mut budget, is_valid);
            added.map_err(|invalid| Invalid { source: Some(id.to_owned()), ..invalid })?;
        }
        Ok(compiled)
    }

    fn add(
        &mut self,
        id: &str,
        source: &Json<'_>,
        budget: &mut Budget,
        is_valid: &dyn Fn(&str) -> bool,
    ) -> Result<(), Invalid> {
        let known = source.has_only(&["id", "allowResolve", "rules", "providers", "mapping"]);
        let providers = source.get("providers").list().filter(|providers| known && providers.len() <= 32);
        let (Some(allow_resolve), Some(providers), Some(mapping)) =
            (source.get("allowResolve").flag(), providers, source.get("mapping").object())
        else {
            return Err(Invalid::new("订阅快照中的来源字段无效"));
        };
        let mapping = mapping.iter().filter_map(|(policy, target)| Some((policy.text()?, target)));
        let mapping: HashMap<&str, _> = mapping.collect();
        let rules = budget.check(source.get("rules"), true)?;
        let mut sets = HashMap::new();
        for provider in providers {
            let known = provider.has_only(&["name", "behavior", "rules"]);
            let name = provider.get("name").label(128).filter(|name| known && !sets.contains_key(name));
            let name = name.ok_or(Invalid::new("规则集字段无效或名称重复"))?;
            let entries = budget.check(provider.get("rules"), false)?;
            sets.insert(name, Rc::new(Table::of_set(provider.get("behavior").text(), &entries)?));
        }

        let source: Rc<str> = id.into();
        let mut targets: HashMap<&str, Rc<str>> = HashMap::new();
        for rule in rules {
            let target = match targets.get(rule.policy) {
                Some(target) => target.clone(),
                None => {
                    let target: Rc<str> = find_target(&rule, &mapping, is_valid)?.into();
                    targets.insert(rule.policy, target.clone());
                    target
                }
            };
            let condition = Condition::new(&rule, &sets)?;
            if !allow_resolve && condition.resolves() {
                let message = "此地址规则可能触发物理 DNS 查询。请确认允许解析或改用 no-resolve。";
                return Err(Invalid::at(message, rule.line));
            }
            self.table.push(condition);
            self.decisions.push(Decision { source: source.clone(), line: rule.line, target });
        }
        if mapping.len() != targets.len() {
            return Err(Invalid::new("策略映射含多余的目标"));
        }
        Ok(())
    }
}

/// 规则的策略由用户映射到哪个本机目标。内置动作只能映射到自身：写明拒绝的连接不能改为直连或代理。
fn find_target<'a>(
    rule: &Rule<'_>,
    mapping: &HashMap<&str, &'a Json<'_>>,
    is_valid: &dyn Fn(&str) -> bool,
) -> Result<&'a str, Invalid> {
    let target = mapping.get(rule.policy).and_then(|target| target.label(128));
    let target = target.filter(|target| match rule.policy {
        "DIRECT" => *target == "direct",
        "REJECT" => *target == "reject",
        _ => true,
    });
    let target = target.ok_or(Invalid::at("缺少策略映射或内置动作被替换", rule.line))?;
    if is_valid(target) {
        Ok(target)
    } else {
        Err(Invalid::at("请重新关联本机入口或启用的策略组", rule.line))
    }
}

fn is_uuid(text: &str) -> bool {
    let is_expected = |(index, byte): (usize, u8)| match index {
        8 | 13 | 18 | 23 => byte == b'-',
        _ => byte.is_ascii_hexdigit(),
    };
    text.len() == 36 && text.bytes().enumerate().all(is_expected)
}

/// 整份快照还能容纳的规则和展开项。展开为逐标签索引、端口区间或字符匹配时，
/// 原始字节数不能代表内存与单次匹配的成本。
struct Budget {
    rules: usize,
    labels: usize,
    ports: usize,
    globs: usize,
}

impl Default for Budget {
    fn default() -> Self {
        Self { rules: 500_000, labels: 500_000, ports: 500_000, globs: 131_072 }
    }
}

impl Budget {
    /// 核对一组规则的字段。`main` 表示来源自身的规则，带有策略；规则集里的条目没有。
    fn check<'a>(&mut self, rules: &'a Json<'_>, main: bool) -> Result<Vec<Rule<'a>>, Invalid> {
        let rules = rules.list().filter(|rules| (1..=100_000).contains(&rules.len()));
        let rules = rules.ok_or(Invalid::new("规则数量超出支持范围"))?;
        if !spend(&mut self.rules, rules.len()) {
            return Err(Invalid::new("订阅的总规则数超过限制"));
        }
        rules.iter().map(|rule| self.check_rule(rule, main)).collect()
    }

    fn check_rule<'a>(&mut self, rule: &'a Json<'_>, main: bool) -> Result<Rule<'a>, Invalid> {
        // JSON 里的数是双精度，行号以它能精确表示的整数为限。
        let line = rule.get("line").number().filter(|line| line.fract() == 0.0);
        let line = line.filter(|line| (1.0..=9_007_199_254_740_991.0).contains(line));
        let line = line.ok_or(Invalid::new("规则行号无效"))? as u64;

        let names: &[&str] = &["type", "value", "noResolve", "line", "policy"];
        let known = rule.has_only(if main { names } else { &names[..4] });
        let kind = rule.get("type").label(32).filter(|_| known);
        let value = match rule.get("value").text() {
            Some("") if main && kind == Some("MATCH") => Some(""),
            _ => rule.get("value").label(512),
        };
        let policy = if main { rule.get("policy").label(128) } else { Some("") };
        let (Some(kind), Some(value), Some(policy), Some(no_resolve)) =
            (kind, value, policy, rule.get("noResolve").flag())
        else {
            return Err(Invalid::at("规则字段无效", line));
        };
        let is_within = match kind {
            "DOMAIN-SET" if value.contains('*') => spend(&mut self.labels, value.split('.').count()),
            "DST-PORT" | "SRC-PORT" => spend(&mut self.ports, value.split('/').count()),
            _ if kind.ends_with("-WILDCARD") => spend(&mut self.globs, value.encode_utf16().count()),
            _ => true,
        };
        if !is_within {
            return Err(Invalid::at("通配符或端口区间总量超限", line));
        }
        Ok(Rule { kind, value, policy, no_resolve, line })
    }
}

fn spend(left: &mut usize, cost: usize) -> bool {
    left.checked_sub(cost).map(|rest| *left = rest).is_some()
}

/// 校验控制台准备发布的 `{snapshot, targets}`。
fn validate(input: &[u8]) -> Result<(), Invalid> {
    let request = Json::parse(input).ok_or(Invalid::new("候选订阅数据无效"))?;
    let targets = request.get("targets").list();
    let targets = targets.and_then(|targets| targets.iter().map(|target| target.label(128)).collect::<Option<_>>());
    let targets: HashSet<&str> = targets.ok_or(Invalid::new("本机目标列表无效"))?;
    let is_valid = |target: &str| matches!(target, "direct" | "reject") || targets.contains(target);
    Compiled::new(request.get("snapshot"), &is_valid).map(drop)
}

/// 处理一个校验请求，返回输出的一行 JSON 和退出码。
pub(super) fn respond(input: impl Read) -> (String, i32) {
    const LIMIT: u64 = MAX_BYTES + 65536;
    let mut data = Vec::new();
    let result = match input.take(LIMIT + 1).read_to_end(&mut data) {
        Ok(size) if size as u64 > LIMIT => Err(Invalid::new("候选订阅快照过大")),
        Ok(_) => validate(&data),
        Err(_) => Err(Invalid::new("候选订阅数据无效")),
    };
    let mut report = json!({ "valid": result.is_ok() });
    if let Err(Invalid { message, source, line }) = &result {
        report["error"] = json!(message);
        if let Some(source) = source {
            report["sourceID"] = json!(source);
        }
        if let Some(line) = line {
            report["line"] = json!(line);
        }
    }
    (report.to_string(), result.is_err().into())
}

/// `twinferry-core subscription validate`：校验标准输入里的候选快照。
pub fn main() -> ! {
    let (report, code) = respond(io::stdin().lock());
    // 控制台不再等待结果时，写出失败也无从报告。
    let _ = writeln!(io::stdout(), "{report}");
    process::exit(code)
}
