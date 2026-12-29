//! 订阅规则的编译与匹配。
//!
//! 一张表按书写的次序判定，最先命中的生效，不是范围最小的那条，也与行号无关。相邻的域名和网段合并成索引，
//! 几十万条规则也只需查几次表。

use super::{
    Decide, Refusal, Subject,
    rules::{is_hit, policy, ports},
};
use serde_json::json;
use std::{collections::HashMap, iter, net::IpAddr, ops::RangeInclusive, rc::Rc, sync::LazyLock};
use wataru_policy::{
    Policy,
    address::{Range, coalesce, contains, format_ip, parse_range},
    domains::{domain, normalize_host},
};

/// 规则无效的说明，直接显示在界面上。只指出位置，不含规则的内容。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invalid {
    pub message: &'static str,
    /// 所在来源的标识。
    pub source: Option<String>,
    pub line: Option<u64>,
}

impl Invalid {
    pub fn new(message: &'static str) -> Self {
        Self { message, source: None, line: None }
    }

    pub fn at(message: &'static str, line: u64) -> Self {
        Self { line: Some(line), ..Self::new(message) }
    }
}

/// 一条规则，字段的类型和长度已经核对过。
#[derive(Clone, Copy)]
pub struct Rule<'a> {
    pub kind: &'a str,
    pub value: &'a str,
    /// 规则集里的条目没有策略，为空。
    pub policy: &'a str,
    pub no_resolve: bool,
    pub line: u64,
}

/// 依次判定的一组条件，以加入的次序标识。
#[derive(Default)]
pub struct Table {
    segments: Vec<Segment>,
    count: usize,
    /// 判定时可能为域名查询地址。
    resolves: bool,
}

/// `resolve` 表示判定前需要目标的地址，目标是域名时先解析。
pub enum Condition {
    Name { name: Box<str>, suffix: bool },
    Block { range: Range, resolve: bool },
    Test { test: Test, resolve: bool },
    Set { set: Rc<Table>, no_resolve: bool },
}

enum Segment {
    Index(Index),
    Test { rank: usize, test: Test, resolve: bool },
    Set { rank: usize, set: Rc<Table>, no_resolve: bool },
}

/// 不能合并成索引的条件。文字都已转为小写。
pub enum Test {
    Keyword(String),
    Wildcard(Pattern),
    GeoSite(&'static Policy),
    GeoIp(&'static Policy),
    Sites(Sites),
    Networks(Vec<Range>),
    Port(Vec<RangeInclusive<u16>>),
    SourcePort(Vec<RangeInclusive<u16>>),
    Process(String),
    ProcessWildcard(Pattern),
    Constant(bool),
}

impl Table {
    /// 编译一份规则集。规则集只回答是否命中，动作由引用它的规则决定。
    pub fn of_set(behavior: Option<&str>, rules: &[Rule<'_>]) -> Result<Self, Invalid> {
        if behavior != Some("classical") && rules.iter().any(|rule| rule.no_resolve) {
            return Err(Invalid::new("集合内的解析选项无效"));
        }
        let mut table = Self::default();
        match behavior {
            Some("domain") => table.push(Condition::Test { test: Test::Sites(Sites::new(rules)?), resolve: false }),
            Some("ipcidr") => {
                let ranges = rules.iter().map(parse_block).collect::<Result<_, _>>()?;
                table.push(Condition::Test { test: Test::Networks(coalesce(ranges)), resolve: true });
            }
            Some("classical") => {
                for rule in rules {
                    table.push(Condition::plain(rule)?);
                }
            }
            _ => return Err(Invalid::new("规则集行为无效")),
        }
        Ok(table)
    }

    pub fn push(&mut self, condition: Condition) {
        self.resolves |= condition.resolves();
        let rank = self.count;
        self.count += 1;
        match condition {
            Condition::Name { name, suffix } => self.index(false).add_name(name, suffix, rank),
            Condition::Block { range, resolve } => self.index(resolve).add_block(&range, rank),
            Condition::Test { test, resolve } => self.segments.push(Segment::Test { rank, test, resolve }),
            Condition::Set { set, no_resolve } => self.segments.push(Segment::Set { rank, set, no_resolve }),
        }
    }

    /// 末尾可以并入新条件的索引。
    ///
    /// 首条需要解析的网段另起一段，在它之前命中的连接才不会多做一次解析。解析之后地址已经得知，
    /// 后面相邻的域名和网段都可以并入同一段。
    fn index(&mut self, resolve: bool) -> &mut Index {
        if !matches!(self.segments.last(), Some(Segment::Index(index)) if index.resolve || !resolve) {
            self.segments.push(Segment::Index(Index { resolve, ..Index::default() }));
        }
        let Some(Segment::Index(index)) = self.segments.last_mut() else { unreachable!("末尾已经是索引") };
        index
    }

    /// 最先命中的条件。归属和地址只在轮到需要它们的条件时才查询。
    pub async fn find(&self, subject: &Subject<'_>) -> Decide<Option<usize>> {
        let name = subject.address.is_none().then_some(subject.host);
        let address = subject.known_address()?;
        let facts = &mut Facts { subject, name, address, process: None, checked: HashMap::new() };
        facts.first(self, true).await
    }
}

impl Condition {
    /// `sets` 是同一来源里已经编译的规则集。
    pub fn new(rule: &Rule<'_>, sets: &HashMap<&str, Rc<Table>>) -> Result<Self, Invalid> {
        if rule.kind != "RULE-SET" {
            return Self::plain(rule);
        }
        let set = sets.get(rule.value).ok_or_else(|| Invalid::at("未找到已确认的规则集", rule.line))?;
        Ok(Self::Set { set: set.clone(), no_resolve: rule.no_resolve })
    }

    /// 除 `RULE-SET` 外的单项条件。分类库、域名规范化和双栈网段都沿用本地策略。
    fn plain(rule: &Rule<'_>) -> Result<Self, Invalid> {
        let Rule { kind, value, no_resolve, line, .. } = *rule;
        let invalid = |message| Err(Invalid::at(message, line));
        if no_resolve && !matches!(kind, "IP-CIDR" | "IP-CIDR6" | "GEOIP") {
            return invalid("该条件不能使用 no-resolve");
        }
        let test = match kind {
            "DOMAIN" | "DOMAIN-SUFFIX" => {
                let Ok(name) = domain(value) else { return invalid("规则域名无效") };
                return Ok(Self::Name { name: name.into(), suffix: kind == "DOMAIN-SUFFIX" });
            }
            "IP-CIDR" | "IP-CIDR6" => return Ok(Self::Block { range: parse_block(rule)?, resolve: !no_resolve }),
            "DOMAIN-KEYWORD" => Test::Keyword(value.to_lowercase()),
            "DOMAIN-WILDCARD" => Test::Wildcard(Pattern::new(value)),
            "GEOSITE" => Test::GeoSite(category(rule)?),
            "GEOIP" => Test::GeoIp(category(rule)?),
            "DST-PORT" => Test::Port(parse_ports(rule)?),
            "SRC-PORT" => Test::SourcePort(parse_ports(rule)?),
            "PROCESS-NAME" => Test::Process(value.to_lowercase()),
            "PROCESS-NAME-WILDCARD" => Test::ProcessWildcard(Pattern::new(value)),
            // 本层只接收 TCP 建链请求，UDP 和系统 DNS 不经此路径。
            "NETWORK" if value.eq_ignore_ascii_case("tcp") => Test::Constant(true),
            "NETWORK" if value.eq_ignore_ascii_case("udp") => Test::Constant(false),
            "NETWORK" => return invalid("网络协议无效"),
            "MATCH" if value.is_empty() => Test::Constant(true),
            "MATCH" => return invalid("MATCH 不接受条件"),
            _ => return invalid("不支持的订阅规则类型或嵌套集合"),
        };
        let resolve = matches!(test, Test::GeoIp(_)) && !no_resolve;
        Ok(Self::Test { test, resolve })
    }

    /// 判定时是否可能为域名查询地址。
    pub fn resolves(&self) -> bool {
        match self {
            Self::Name { .. } => false,
            Self::Block { resolve, .. } | Self::Test { resolve, .. } => *resolve,
            Self::Set { set, no_resolve } => set.resolves && !no_resolve,
        }
    }
}

fn parse_block(rule: &Rule<'_>) -> Result<Range, Invalid> {
    let message = if !matches!(rule.kind, "IP-CIDR" | "IP-CIDR6") {
        "地址集合包含非 IP 规则"
    } else if !rule.value.contains('/') {
        "网段缺少前缀长度"
    } else if let Ok(range) = parse_range(rule.value) {
        return Ok(range);
    } else {
        "地址或前缀无效"
    };
    Err(Invalid::at(message, rule.line))
}

/// 以 `/` 分隔的端口或范围。
fn parse_ports(rule: &Rule<'_>) -> Result<Vec<RangeInclusive<u16>>, Invalid> {
    let ranges = rule.value.split('/').map(ports).collect::<Option<_>>();
    ranges.ok_or_else(|| Invalid::at("端口范围无效", rule.line))
}

/// 随包规则库里的一个分类。
fn category(rule: &Rule<'_>) -> Result<&'static Policy, Invalid> {
    static CATEGORIES: LazyLock<[(&str, &str, Policy); 4]> = LazyLock::new(|| {
        [("GEOSITE", "cn"), ("GEOSITE", "foreign"), ("GEOIP", "cn"), ("GEOIP", "foreign")].map(|(kind, region)| {
            let rule = json!({ "id": region, "type": kind.to_ascii_lowercase(), "value": region });
            (kind, region, policy(&rule).expect("随包规则库含有全部分类"))
        })
    });
    let mut categories = CATEGORIES.iter();
    let found = categories.find(|(kind, region, _)| *kind == rule.kind && region.eq_ignore_ascii_case(rule.value));
    found.map(|(.., policy)| policy).ok_or_else(|| Invalid::at("本机规则库缺少所需的 GeoIP 或 GeoSite 分类", rule.line))
}

/// 名称自身，以及逐级去掉最左边标签后的上级域名。
fn tails(name: &str) -> impl Iterator<Item = &str> {
    iter::successors(Some(name), |name| name.split_once('.').map(|(_, parent)| parent))
}

/// 相邻的域名和网段条件，值是各条的次序。同一键只留最先出现的一条，其余永远不会生效。
#[derive(Default)]
struct Index {
    resolve: bool,
    names: HashMap<Box<str>, usize>,
    suffixes: HashMap<Box<str>, usize>,
    /// 先按地址族和掩码分组，组内以网络地址为键。
    blocks: HashMap<(bool, u128), HashMap<u128, usize>>,
}

impl Index {
    fn add_name(&mut self, name: Box<str>, suffix: bool, rank: usize) {
        let names = if suffix { &mut self.suffixes } else { &mut self.names };
        names.entry(name).or_insert(rank);
    }

    fn add_block(&mut self, range: &Range, rank: usize) {
        let ((family, first), (_, last)) = (bits(range.first), bits(range.last));
        self.blocks.entry((family, !(first ^ last))).or_default().entry(first).or_insert(rank);
    }

    /// 最先出现的命中。同一次判定中名称和地址已经确定，它就是逐条判定会选中的那一条。
    fn find(&self, name: Option<&str>, address: Option<IpAddr>) -> Option<usize> {
        let exact = name.and_then(|name| self.names.get(name));
        let suffixes = name.into_iter().flat_map(tails).filter_map(|tail| self.suffixes.get(tail));
        let blocks = address.map(bits).into_iter().flat_map(|(family, address)| {
            let groups = self.blocks.iter().filter(move |((known, _), _)| *known == family);
            groups.filter_map(move |((_, mask), networks)| networks.get(&(address & mask)))
        });
        suffixes.chain(exact).chain(blocks).min().copied()
    }
}

/// 是否为 IPv4，以及地址的数值。
fn bits(address: IpAddr) -> (bool, u128) {
    match address {
        IpAddr::V4(address) => (true, address.to_bits().into()),
        IpAddr::V6(address) => (false, address.to_bits()),
    }
}

/// `*` 代表任意一段文字，可以跨越标签；`?` 代表一个字符。
pub struct Pattern(Vec<char>);

impl Pattern {
    fn new(text: &str) -> Self {
        Self(text.to_lowercase().chars().collect())
    }

    /// `text` 须为小写。失配时回到最近一个 `*`，让它多吞一个字符再试，不会指数级回溯。
    fn matches(&self, text: &str) -> bool {
        let text: Vec<char> = text.chars().collect();
        let (mut at, mut next, mut retry) = (0, 0, None);
        while next < text.len() {
            match self.0.get(at) {
                Some('*') => {
                    at += 1;
                    retry = Some((at, next));
                }
                Some(expected) if *expected == '?' || *expected == text[next] => {
                    at += 1;
                    next += 1;
                }
                _ => {
                    let Some((after, start)) = retry else { return false };
                    (at, next) = (after, start + 1);
                    retry = Some((after, next));
                }
            }
        }
        self.0[at..].iter().all(|rest| *rest == '*')
    }
}

/// `domain` 类规则集。条目里的 `*` 恰好代表一级标签，与 `DOMAIN-WILDCARD` 的按字符匹配不同。
#[derive(Default)]
pub struct Sites {
    names: HashMap<Box<str>, Scope>,
    /// 含 `*` 的条目，从最右边的标签开始逐级展开。
    patterns: Node,
}

#[derive(Default)]
struct Node {
    scope: Scope,
    children: HashMap<Box<str>, Node>,
}

/// 条目匹配名称自身，还是匹配它的下级。
#[derive(Clone, Copy, Default)]
struct Scope {
    own: bool,
    below: bool,
}

impl Scope {
    fn covers(self, own: bool) -> bool {
        if own { self.own } else { self.below }
    }
}

impl Sites {
    fn new(rules: &[Rule<'_>]) -> Result<Self, Invalid> {
        let mut sites = Self::default();
        for Rule { kind, value, line, .. } in rules {
            let invalid = || Invalid::at("域名集合条目无效", *line);
            if *kind != "DOMAIN-SET" || value.ends_with('.') {
                return Err(invalid());
            }
            let (name, own, below) = if let Some(name) = value.strip_prefix("+.") {
                (name, true, true)
            } else if let Some(name) = value.strip_prefix('.') {
                (name, false, true)
            } else {
                (*value, true, false)
            };
            let scope = if name.contains('*') {
                let mut node = &mut sites.patterns;
                for label in normalize_host(name).map_err(|_| invalid())?.rsplit('.') {
                    if label != "*" && label.contains('*') {
                        return Err(Invalid::at("集合的星号须占据完整的一级域名", *line));
                    }
                    node = node.children.entry(label.into()).or_default();
                }
                &mut node.scope
            } else {
                sites.names.entry(domain(name).map_err(|_| invalid())?.into()).or_default()
            };
            scope.own |= own;
            scope.below |= below;
        }
        Ok(sites)
    }

    fn has(&self, name: &str) -> bool {
        let mut tails = tails(name).enumerate();
        tails.any(|(level, tail)| self.names.get(tail).is_some_and(|scope| scope.covers(level == 0)))
            || self.patterns.has(name)
    }
}

impl Node {
    /// `name` 是还没有比较的左边部分。
    fn has(&self, name: &str) -> bool {
        let (rest, label) = name.rsplit_once('.').map_or((None, name), |(rest, label)| (Some(rest), label));
        let mut children = [label, "*"].into_iter().filter_map(|label| self.children.get(label));
        children.any(|child| child.scope.covers(rest.is_none()) || rest.is_some_and(|rest| child.has(rest)))
    }
}

/// 一次判定中已经得知的事实。
struct Facts<'a> {
    subject: &'a Subject<'a>,
    /// 目标是域名时的名称。
    name: Option<&'a str>,
    /// 目标地址。目标是域名时，要等某个条件需要才解析。
    address: Option<IpAddr>,
    /// 来源进程名，已转为小写。
    process: Option<String>,
    /// 各规则集的结论，同一规则集可能被引用多次。
    checked: HashMap<(*const Table, Sight), bool>,
}

/// 判定规则集时地址的可见性。其他条件解析出的地址能供之后标有 no-resolve 的引用使用，
/// 所以可见性和解析权限都相同时才能复用结论。
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Sight {
    Known,
    Skipped,
    Queried,
}

impl Facts<'_> {
    /// 表中最先命中的条件。`may_resolve` 为否时，需要地址的条件只看已经得知的地址。
    async fn first(&mut self, table: &Table, may_resolve: bool) -> Decide<Option<usize>> {
        for segment in &table.segments {
            let needs_address = match segment {
                Segment::Index(Index { resolve, .. }) | Segment::Test { resolve, .. } => *resolve,
                Segment::Set { .. } => false,
            };
            if needs_address && may_resolve && self.address.is_none() {
                self.address = Some(self.subject.resolve().await?);
            }
            let hit = match segment {
                Segment::Index(index) => index.find(self.name, self.address),
                Segment::Test { rank, test, .. } => self.meets(test).await?.then_some(*rank),
                Segment::Set { rank, set, no_resolve } => self.belongs(set, *no_resolve).await?.then_some(*rank),
            };
            if hit.is_some() {
                return Ok(hit);
            }
        }
        Ok(None)
    }

    /// 是否命中一份规则集。
    async fn belongs(&mut self, set: &Rc<Table>, no_resolve: bool) -> Decide<bool> {
        let sight = match self.address {
            Some(_) => Sight::Known,
            None if no_resolve => Sight::Skipped,
            None => Sight::Queried,
        };
        let key = (Rc::as_ptr(set), sight);
        if let Some(found) = self.checked.get(&key) {
            return Ok(*found);
        }
        let found = Box::pin(self.first(set, !no_resolve)).await?.is_some();
        self.checked.insert(key, found);
        Ok(found)
    }

    async fn meets(&mut self, test: &Test) -> Decide<bool> {
        let (name, address) = (self.name, self.address);
        let port_in = |ranges: &[RangeInclusive<u16>], port: Option<u16>| {
            let port = port.filter(|port| *port > 0).ok_or(Refusal("source_unknown"))?;
            Ok(ranges.iter().any(|range| range.contains(&port)))
        };
        Ok(match test {
            Test::Keyword(word) => name.is_some_and(|name| name.contains(word)),
            Test::Wildcard(pattern) => name.is_some_and(|name| pattern.matches(name)),
            Test::GeoSite(category) => name.is_some_and(|name| is_hit(category, name) == Ok(true)),
            Test::GeoIp(category) => address.is_some_and(|address| is_hit(category, &format_ip(address)) == Ok(true)),
            Test::Sites(sites) => name.is_some_and(|name| sites.has(name)),
            Test::Networks(ranges) => address.is_some_and(|address| contains(ranges, address)),
            Test::Port(ranges) => port_in(ranges, Some(self.subject.port))?,
            Test::SourcePort(ranges) => port_in(ranges, self.subject.source_port)?,
            Test::Process(name) => self.process().await? == name,
            Test::ProcessWildcard(pattern) => pattern.matches(self.process().await?),
            Test::Constant(met) => *met,
        })
    }

    /// 来源进程名。查不到时拒绝，不能当成没有命中而继续看后面的规则。
    async fn process(&mut self) -> Decide<&str> {
        if self.process.is_none() {
            let owner = self.subject.owner().await;
            let process = owner.process.as_deref().filter(|process| !process.is_empty());
            self.process = Some(process.ok_or(Refusal("owner_unknown"))?.to_lowercase());
        }
        Ok(self.process.as_deref().expect("刚刚取得"))
    }
}
