//! 从目标到去向：先问本地规则、用户订阅和推荐方案，再从策略组里选入口。实际连接与预览共用。

use super::{
    Clock, Decide, Refusal, Resolve, Subject,
    config::{Config, Entry, Listeners},
    groups::{Groups, Query},
    names::Names,
    recommended::Recommended,
    rules::{Choice, Rules, Table, is_id},
    subscriptions::Subscriptions,
};
use serde::Serialize;
use std::{collections::HashSet, rc::Rc};

pub struct Router {
    pub listeners: Listeners,
    pub groups: Rc<Groups>,
    pub rules: Rules,
    pub names: Names,
    subscriptions: Option<Subscriptions>,
    recommended: Option<Recommended>,
}

/// 对一个目标的判定。字段的次序就是输出的次序。
#[derive(Serialize)]
pub struct Verdict {
    pub action: &'static str,
    #[serde(flatten)]
    pub grounds: Grounds,
}

/// 判定的依据。中途拒绝时，已经确定的字段仍然保留。
#[derive(Default, Serialize)]
pub struct Grounds {
    /// 订阅的标识，或 `recommended`。来自本地规则时为空。
    #[serde(rename = "sourceID", skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    #[serde(rename = "ruleID", skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<String>,
    /// 首选入口，或 `direct`。
    #[serde(rename = "entryID", skip_serializing_if = "Option::is_none")]
    pub entry_id: Option<String>,
}

impl Router {
    pub fn new(config: &Config, clock: &Clock, resolve: Resolve) -> Decide<Self> {
        let mut ports = HashSet::new();
        for Entry { id, port, host } in &config.entries {
            let is_local = host.as_deref().is_none_or(|host| host == "127.0.0.1");
            if !is_id(id) || !is_local || *port == 0 || !ports.insert(*port) {
                return Err(Refusal("invalid"));
            }
        }
        let groups = Rc::new(Groups::new(config, clock.clone())?);
        let targets = groups.clone();
        Ok(Self {
            listeners: Listeners::new(config),
            rules: Rules::new(config, groups.clone())?,
            names: Names::new(config, clock, resolve)?,
            subscriptions: Subscriptions::open(config, move |target| targets.is_valid(target))?,
            recommended: Recommended::open(config, &groups)?,
            groups,
        })
    }

    /// 这条连接的去向：`direct`、`reject`、入口，或 `group:` 开头的策略组。
    pub async fn choose(&self, rules: &Table, subject: &Subject<'_>, grounds: &mut Grounds) -> Decide<String> {
        let mut choice = rules.choose(subject).await?;
        let mut reason = if choice.rule_id.is_some() { "rule" } else { "default" };
        if choice.rule_id.is_none()
            && let Some(subscriptions) = &self.subscriptions
            && let Some(found) = subscriptions.choose(subject).await?
        {
            grounds.source_id = Some(found.source_id);
            choice = Choice { destination: found.target, rule_id: Some(found.rule_id) };
            reason = "rule";
        }
        if choice.rule_id.is_none()
            && let Some(recommended) = &self.recommended
        {
            let found = recommended.choose(subject.host);
            grounds.source_id = Some("recommended".to_owned());
            choice = Choice { destination: found.target, rule_id: Some(found.rule_id) };
            reason = "recommended";
        }
        grounds.reason = Some(reason);
        grounds.rule_id = choice.rule_id;
        Ok(choice.destination)
    }

    /// 去向所指的入口中现在可以拨号的，首选在前。一个也没有时拒绝，绝不改为直连。`id` 在预览时为空。
    pub fn candidates(&self, destination: &str, id: Option<u64>) -> Decide<Vec<String>> {
        const UNAVAILABLE: Refusal = Refusal("no_entry");
        let active = self.listeners.active().ok_or(UNAVAILABLE)?;
        let query = Query { id, preview: id.is_none(), active: &active };
        let candidates = self.groups.candidates(destination, &query);
        if candidates.is_empty() { Err(UNAVAILABLE) } else { Ok(candidates) }
    }
}
