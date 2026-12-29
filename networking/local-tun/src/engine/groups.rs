//! 策略组：为每条新连接在本机入口之间选择。
//!
//! 时间和延迟的单位都是毫秒，未知的延迟按无穷大排在最后。成员都不可用时没有候选，由调用方拒绝连接，
//! 绝不改为直连。

use super::{
    Clock, Refusal,
    config::{self, Config},
};
use serde_json::Value;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    fs,
    path::PathBuf,
};

/// 采样过了这么久，就借一条新连接复验。
const REFRESH: f64 = 30_000.0;
/// 借出一条连接之后，等这么久才再借下一条。
const TRIAL: f64 = 5_000.0;
/// 连续失败的冷却从 1 秒起逐次加倍，到此为止。
const MAX_BACKOFF: f64 = 30_000.0;
/// 取中位数的采样数，用来过滤个别很慢的目标。
const SAMPLES: usize = 5;

/// 一次选择的条件。
pub struct Query<'a> {
    /// 连接的请求号，预览时为空。
    pub id: Option<u64>,
    pub preview: bool,
    /// 当前仍可拨号的入口。
    pub active: &'a HashSet<String>,
}

/// 一次拨号的结果。
pub struct Report<'a> {
    pub id: Option<u64>,
    pub ok: bool,
    pub latency_ms: f64,
    /// 当初选择的目标，入口或 `group:` 开头的策略组。
    pub target: &'a str,
}

/// 一次接管内各入口共用健康状态；各组的偏好与轮转位置彼此独立。
pub struct Groups {
    clock: Clock,
    probes: Option<Probes>,
    state: RefCell<State>,
}

struct State {
    entries: Vec<Entry>,
    /// 以 `group:` 开头的目标为键。
    groups: HashMap<String, Group>,
}

/// 一个本机入口的健康状态。
struct Entry {
    id: String,
    samples: VecDeque<f64>,
    delay: f64,
    /// 从这时起可以借新连接采样。
    probe_at: f64,
    /// 冷却到这时为止。
    retry_at: f64,
    failures: i32,
    /// 已采纳的最大请求号。
    last_report: Option<u64>,
    probe: Option<Probe>,
    /// 启用主动探测时，监听最近一次拒绝连接的系统时间。
    refused_at: Option<i64>,
}

struct Group {
    mode: Mode,
    enabled: bool,
    /// 已登记的成员在 `State::entries` 中的位置，保持配置的次序。
    members: Vec<usize>,
    /// 下一条连接从哪个成员开始轮转。
    cursor: usize,
    /// 首选可用就不更换。
    sticky: bool,
    preferred: Option<usize>,
    /// 选定首选的时间。
    since: f64,
    /// 最近一次选择的请求号。
    request: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Auto,
    Fallback,
    Balance,
    Stable,
}

/// 控制台写出的主动探测结果，以及采用它的条件。
struct Probes {
    file: PathBuf,
    max_age: f64,
    tolerance: f64,
    hold: f64,
}

/// 对一个入口的一次探测。
struct Probe {
    sequence: i64,
    checked_at: i64,
    available: bool,
}

impl Groups {
    pub fn new(config: &Config, clock: Clock) -> Result<Self, Refusal> {
        const INVALID: Refusal = Refusal("invalid");
        let settings = config.health.clone().unwrap_or_default();
        let probes = config.health_path.clone().map(|file| Probes {
            file,
            // 快成员的完成时间可能比整轮发布早一个超时；下一轮也需等待最慢成员。
            max_age: 1000.0
                * (settings.interval_seconds.unwrap_or(60.0) + 2.0 * settings.timeout_seconds.unwrap_or(10.0) + 3.0),
            tolerance: settings.tolerance_ms.unwrap_or(100.0),
            hold: 1000.0 * settings.hold_seconds.unwrap_or(60.0),
        });
        let mut entries: Vec<Entry> = Vec::new();
        for config::Entry { id, .. } in &config.entries {
            if !is_entry(id) || find(&entries, id).is_some() {
                return Err(INVALID);
            }
            entries.push(Entry::new(id));
        }
        let mut groups = HashMap::new();
        for config::Group { id, mode, enabled, members } in &config.groups {
            let mode = match mode.as_str() {
                "auto" => Mode::Auto,
                "fallback" => Mode::Fallback,
                "balance" => Mode::Balance,
                "stable" => Mode::Stable,
                _ => return Err(INVALID),
            };
            let distinct: HashSet<_> = members.iter().filter(|member| is_entry(member)).collect();
            if !is_entry(id) || members.is_empty() || distinct.len() != members.len() {
                return Err(INVALID);
            }
            let group = Group {
                mode,
                enabled: *enabled,
                // 控制台只发布本次实际引用的入口。没有运行成员的组只是不能选用，不能妨碍其他规则生效。
                members: members.iter().filter_map(|member| find(&entries, member)).collect(),
                cursor: 0,
                sticky: mode == Mode::Stable || mode == Mode::Fallback && settings.prefer_primary == Some(false),
                preferred: None,
                since: 0.0,
                request: None,
            };
            if groups.insert(format!("group:{id}"), group).is_some() {
                return Err(INVALID);
            }
        }
        Ok(Self { clock, probes, state: RefCell::new(State { entries, groups }) })
    }

    /// 目标是否可用：直连、拒绝、已登记的入口，或启用且有成员的策略组。
    pub fn is_valid(&self, target: &str) -> bool {
        let State { entries, groups } = &*self.state.borrow();
        matches!(target, "direct" | "reject")
            || find(entries, target).is_some()
            || groups.get(target).is_some_and(|group| group.enabled && !group.members.is_empty())
    }

    /// 按优先次序排列的候选入口。只有连不上本机入口时才可以尝试下一个。
    pub fn candidates(&self, target: &str, query: &Query<'_>) -> Vec<String> {
        let State { entries, groups } = &mut *self.state.borrow_mut();
        // 指定的入口不因刚失败而改投别处，能否拨通由拨号的结果决定。
        if target == "direct" || find(entries, target).is_some() && query.active.contains(target) {
            return vec![target.to_owned()];
        }
        let Some(group) = groups.get_mut(target).filter(|group| group.enabled) else { return Vec::new() };
        let time = (self.clock.now)();
        let ready = self.probes.as_ref().map(|probes| probes.read(entries, &self.clock));
        let is_usable = |member: &usize| {
            let entry = &entries[*member];
            query.active.contains(&entry.id)
                && entry.retry_at <= time
                && ready.as_ref().is_none_or(|ready| ready.contains(member))
        };
        let (last, first) = group.members.split_at(group.cursor);
        let mut order: Vec<_> = first.iter().chain(last).copied().filter(is_usable).collect();
        if order.is_empty() {
            return Vec::new();
        }
        if group.mode == Mode::Auto {
            group.rank(entries, &mut order, time, query.preview, self.probes.as_ref());
        }
        if group.sticky {
            if let Some(preferred) = group.preferred {
                promote(&mut order, preferred);
            }
            if !query.preview {
                group.prefer(order[0], time);
            }
        }
        if !query.preview {
            group.request = query.id;
            if group.mode == Mode::Balance {
                let current = group.members.iter().position(|member| *member == order[0]).expect("候选都是成员");
                group.cursor = (current + 1) % group.members.len();
            }
        }
        order.into_iter().map(|member| entries[member].id.clone()).collect()
    }

    pub fn report(&self, entry: &str, report: &Report<'_>) {
        let State { entries, groups } = &mut *self.state.borrow_mut();
        let Some(member) = find(entries, entry) else { return };
        let entry = &mut entries[member];
        // 请求号在一次接管内递增；慢连接的迟到结果不能推翻更新的可用性证据。
        if report.id.is_some() {
            if report.id <= entry.last_report {
                return;
            }
            entry.last_report = report.id;
        }
        let time = (self.clock.now)();
        // 首选入口监听失效后，实际交接的可能是同组备用入口。避免下一次业务到来时
        // 冷却已经结束而稳定组没有记住这次成功的落点。
        if report.ok
            && let Some(group) = groups.get_mut(report.target)
            && report.id == group.request
            && (group.sticky || self.probes.is_some() && group.mode == Mode::Auto)
        {
            group.prefer(member, time);
        }
        if report.ok {
            entry.recovered();
            // 启用主动探测后，延迟只取自探测：业务的耗时取决于各自的目标，不能相互比较。
            if self.probes.is_none() {
                entry.sample(report.latency_ms, time);
            }
        } else {
            entry.failed(time, self.probes.as_ref().map(|_| (self.clock.wall)()));
        }
    }
}

/// 能否作为入口或策略组自身的标识。保留的动作和策略组不能充当成员，因此组不会嵌套，也不会选出直连。
fn is_entry(id: &str) -> bool {
    !id.trim().is_empty() && id != "direct" && id != "reject" && !id.starts_with("group:")
}

fn find(entries: &[Entry], id: &str) -> Option<usize> {
    entries.iter().position(|entry| entry.id == id)
}

/// 把 `member` 移到最前，其余保持次序。
fn promote(order: &mut [usize], member: usize) {
    if let Some(current) = order.iter().position(|known| *known == member) {
        order[..=current].rotate_right(1);
    }
}

impl Entry {
    fn new(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            samples: VecDeque::new(),
            delay: f64::INFINITY,
            probe_at: 0.0,
            retry_at: 0.0,
            failures: 0,
            last_report: None,
            probe: None,
            refused_at: None,
        }
    }

    /// `refused_at` 仅在启用主动探测时提供，用来分辨之后的探测是否早于这次失败。
    fn failed(&mut self, time: f64, refused_at: Option<i64>) {
        // 同一轮并发失败只占一个退避窗口。
        if self.retry_at > time {
            return;
        }
        self.samples.clear();
        if refused_at.is_some() {
            self.refused_at = refused_at;
        } else {
            self.delay = f64::INFINITY;
        }
        self.retry_at = time + (1000.0 * 2f64.powi(self.failures)).min(MAX_BACKOFF);
        self.failures += 1;
        self.probe_at = self.retry_at;
    }

    fn recovered(&mut self) {
        self.retry_at = 0.0;
        self.failures = 0;
    }

    fn sample(&mut self, latency: f64, time: f64) {
        self.probe_at = time + REFRESH;
        if self.samples.len() == SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(latency);
        let mut sorted = Vec::from_iter(self.samples.iter().copied());
        sorted.sort_by(f64::total_cmp);
        self.delay = f64::midpoint(sorted[(sorted.len() - 1) / 2], sorted[sorted.len() / 2]);
    }

    /// 采纳序号更新的探测。
    fn probed(&mut self, probe: Probe, latency: Option<f64>) {
        if let Some(latency) = latency {
            self.delay = latency;
            // 早于监听故障的探测不能证明它已经恢复。
            if self.refused_at.is_some_and(|refused_at| probe.checked_at > refused_at) {
                self.recovered();
                self.refused_at = None;
            }
        } else if !probe.available {
            self.delay = f64::INFINITY;
        }
        self.probe = Some(probe);
    }
}

impl Group {
    fn prefer(&mut self, member: usize, time: f64) {
        if self.preferred != Some(member) {
            self.preferred = Some(member);
            self.since = time;
        }
    }

    /// 自动选择：把可用的成员按延迟排列，首选与最快的差距在容差之内时不更换。
    fn rank(&mut self, entries: &mut [Entry], order: &mut [usize], time: f64, preview: bool, probes: Option<&Probes>) {
        // 未启用主动探测时仅借新连接补采样，不额外拨号；慢目标的离群值由近期中位数过滤。
        let due = order.iter().copied().filter(|member| probes.is_none() && entries[*member].probe_at <= time);
        let trial = due.min_by(|a, b| entries[*a].probe_at.total_cmp(&entries[*b].probe_at));

        order.sort_by(|a, b| entries[*a].delay.total_cmp(&entries[*b].delay));
        let fastest = entries[order[0]].delay;
        let tolerance = probes.map_or((fastest * 0.1).max(5.0), |probes| probes.tolerance);
        let holding = probes.is_some_and(|probes| time - self.since < probes.hold);
        let incumbent = self.preferred.filter(|member| order.contains(member));
        let incumbent = incumbent.filter(|member| holding || entries[*member].delay <= fastest + tolerance);
        let best = incumbent.unwrap_or(order[0]);
        promote(order, best);
        if !preview {
            self.prefer(best, time);
        }
        if let Some(trial) = trial {
            promote(order, trial);
            if !preview {
                entries[trial].probe_at = time + TRIAL;
            }
        }
    }
}

impl Probes {
    /// 采纳文件里的新结果，返回当前可用的入口。
    ///
    /// 连续失败与恢复由真正发起 URL 测试的一侧按轮次判定。业务可能长时间静默，不能按读取次数累加，
    /// 也不能在探测结果缺失时退回到仅凭端口推断可用性。
    fn read(&self, entries: &mut [Entry], clock: &Clock) -> HashSet<usize> {
        let mut ready = HashSet::new();
        let samples = fs::read(&self.file).ok().and_then(|text| serde_json::from_slice(&text).ok());
        let Some(Value::Array(samples)) = samples else { return ready };
        let now = (clock.wall)();
        let is_fresh = |checked_at: i64| checked_at <= now && (now - checked_at) as f64 <= self.max_age;
        for sample in &samples {
            let Some(member) = sample["id"].as_str().and_then(|id| find(entries, id)) else { continue };
            let Some((probe, latency)) = Probe::parse(sample).filter(|(probe, _)| is_fresh(probe.checked_at)) else {
                continue;
            };
            let entry = &mut entries[member];
            let known = entry.probe.as_ref();
            if known.is_some_and(|known| probe.sequence < known.sequence || probe.checked_at < known.checked_at) {
                continue;
            }
            // 序号相同就是同一次结果，换一个时间戳不能延长它的有效期。
            if known.is_none_or(|known| probe.sequence > known.sequence) {
                entry.probed(probe, latency);
            }
            if entry.probe.as_ref().is_some_and(|known| known.available && is_fresh(known.checked_at)) {
                ready.insert(member);
            }
        }
        ready
    }
}

impl Probe {
    /// 一次探测和它成功时的延迟。字段不完整时没有结果。
    fn parse(sample: &Value) -> Option<(Self, Option<f64>)> {
        // JSON 里的数是双精度，只接受它能精确表示的整数。
        let integer = |field: &str| {
            let number = sample[field].as_f64()?;
            (number.fract() == 0.0 && number.abs() <= 9_007_199_254_740_991.0).then_some(number as i64)
        };
        let sequence = integer("seq").filter(|sequence| *sequence >= 1)?;
        let checked_at = integer("checkedAtMs")?;
        let available = sample["available"].as_bool()?;
        let latency = if sample["ok"].as_bool()? {
            Some(sample["latencyMs"].as_f64().filter(|latency| *latency >= 0.0)?)
        } else {
            None
        };
        Some((Self { sequence, checked_at, available }, latency))
    }
}
