//! 推荐方案的选路部分，排在本地规则和用户订阅之后。

use super::{
    Refusal,
    config::{self, Config},
    groups::Groups,
};
use serde_json::json;
use std::{cell::RefCell, path::PathBuf};
use twinferry_policy::{Action, Database, Policy, Request, domains::SiteGroup};
use twinferry_rule_sources::recommended::{ADS, AI, APPLE_CN, DEVELOPMENT, MEDIA, Stamp, load, stamp};

/// 推荐方案的结论。来源标识固定为 `recommended`，规则标识以 `recommended:` 开头。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Match {
    pub rule_id: String,
    pub target: String,
}

impl Match {
    fn new(category: &str, target: &str) -> Self {
        Self { rule_id: format!("recommended:{category}"), target: target.to_owned() }
    }
}

pub struct Recommended {
    /// 靠前的优先，都先于地域分类。
    categories: Vec<Category>,
    proxy: String,
    path: PathBuf,
    current: RefCell<Current>,
}

/// 去向由预设决定的一类域名。
struct Category {
    id: &'static str,
    sites: SiteGroup,
    target: String,
}

impl Category {
    fn new(id: &'static str, sites: &[&str], target: &str) -> Self {
        Self { id, sites: SiteGroup::new(sites).expect("预设的域名格式正确"), target: target.to_owned() }
    }
}

/// 正在使用的地域分类，以及最近读过的快照文件版本。
struct Current {
    stamp: Stamp,
    policy: Policy,
}

impl Recommended {
    /// 没有启用时返回 `None`。
    pub fn open(config: &Config, groups: &Groups) -> Result<Option<Self>, Refusal> {
        let recommended = config.recommended.as_ref().filter(|recommended| recommended.enabled);
        let Some(config::Recommended { proxy, stable, path, block_ads, .. }) = recommended else { return Ok(None) };
        // 绑定失效时不能当作没有启用，那样会落到默认目标，而它可能是直连。
        let is_unbound = |target: &String| matches!(target.as_str(), "direct" | "reject") || !groups.is_valid(target);
        if is_unbound(proxy) || is_unbound(stable) {
            return Err(Refusal("invalid"));
        }
        // AI 与广告的域名有一部分属于 MEDIA 中的后缀，要排在它前面。
        let mut categories = vec![
            Category::new("stable", &AI, stable),
            Category::new("development", &DEVELOPMENT, proxy),
            Category::new("media", &MEDIA, proxy),
            Category::new("apple-cn", &APPLE_CN, "direct"),
        ];
        if *block_ads {
            categories.insert(0, Category::new("ads", &ADS, "reject"));
        }
        let unreadable = |_| Refusal("invalid");
        let stamp = stamp(path).map_err(unreadable)?;
        let policy = classify(&load(path).map_err(unreadable)?.database);
        let current = RefCell::new(Current { stamp, policy });
        Ok(Some(Self { categories, proxy: proxy.clone(), path: path.clone(), current }))
    }

    /// `host` 是规范化的域名，或地址的文本。
    pub fn choose(&self, host: &str) -> Match {
        self.refresh();
        if let Some(Category { id, target, .. }) = self.categories.iter().find(|category| category.sites.has(host)) {
            return Match::new(id, target);
        }
        let request = Request { host: Some(host), ..Request::default() };
        let decision = self.current.borrow().policy.decide(&request).expect("目标已经规范化");
        match decision.action {
            Action::Direct => Match::new("direct", "direct"),
            _ => Match::new("proxy", &self.proxy),
        }
    }

    /// 只在新连接上换用更新后的分类。读取中断、文件损坏或消失时继续使用上一份完整的索引：
    /// 不能把读取失败当作没有命中，那样会落到外层的默认目标。
    fn refresh(&self) {
        let mut current = self.current.borrow_mut();
        let Ok(next @ Stamp::File { .. }) = stamp(&self.path) else { return };
        if next == current.stamp {
            return;
        }
        current.stamp = next;
        if let Ok(snapshot) = load(&self.path) {
            current.policy = classify(&snapshot.database);
        }
    }
}

/// 内网和大陆直连，境外和未分类的都走代理。
fn classify(database: &Database) -> Policy {
    let profile = json!({ "mode": "smart", "unknownAction": "proxy" }).into();
    Policy::new(&profile, database).expect("固定的策略总能编译")
}
