//! 自动模式下近期有效的去向。
//!
//! 结论只保留在进程内，不写盘，也不从一个域名推广到它与别的域名共用的 IP。

use serde::Serialize;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, SystemTime},
};
use twinferry_base::{
    Result, Target,
    addr::{canonical_host, is_ip},
    clock::iso,
};
use twinferry_policy::{Action, domains::normalize_host};

const TTL: Duration = Duration::from_secs(5 * 60);
const MAX_ENTRIES: usize = 1024;

/// 一条结论适用的目标。除展示用的 `host` 外，各项都相同才是同一个目标。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Subject {
    /// 应用给出的写法，原样展示。
    host: String,
    port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    app: Option<String>,
    #[serde(rename = "networkID")]
    network: String,
    protocol: &'static str,
    /// 比较用的写法：末尾的点、大小写和 IDNA 形式不同的域名是同一个目标。
    #[serde(skip)]
    name: String,
}

impl Subject {
    pub fn new(network: String, app: Option<String>, protocol: &'static str, target: &Target) -> Result<Self> {
        let name = canonical(&target.host)?;
        Ok(Self { host: target.host.clone(), port: target.port, app, network, protocol, name })
    }

    fn is(&self, other: &Self) -> bool {
        (self.port, self.protocol, &self.name, &self.app, &self.network)
            == (other.port, other.protocol, &other.name, &other.app, &other.network)
    }
}

fn canonical(host: &str) -> Result<String> {
    if is_ip(host) { Ok(canonical_host(host)) } else { normalize_host(host) }
}

/// 一条仍然有效的结论，字段名与控制台的列表一致。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Conclusion {
    #[serde(flatten)]
    subject: Subject,
    action: Action,
    #[serde(rename = "expiresAt", serialize_with = "timestamp")]
    until: SystemTime,
}

fn timestamp<S: serde::Serializer>(at: &SystemTime, output: S) -> Result<S::Ok, S::Error> {
    output.serialize_str(&iso(*at))
}

#[derive(Default)]
struct Table {
    /// 每次清空加一。此前开始的建链即使成功也不再写入。
    revision: u64,
    /// 按写入先后排列，满额时淘汰最早的一条。
    entries: VecDeque<Conclusion>,
}

impl Table {
    fn read(&mut self, subject: &Subject, now: SystemTime) -> Option<Action> {
        self.expire(now);
        self.entries.iter().find(|entry| entry.subject.is(subject)).map(|entry| entry.action)
    }

    /// 再次成功的目标重新计时，并移到最后。
    fn remember(&mut self, revision: u64, subject: Subject, action: Action, now: SystemTime) {
        if revision != self.revision {
            return;
        }
        self.entries.retain(|entry| !entry.subject.is(&subject));
        if self.entries.len() >= MAX_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back(Conclusion { subject, action, until: now + TTL });
    }

    fn proxies(&mut self, name: &str, app: Option<&str>, network: &str, now: SystemTime) -> bool {
        self.expire(now);
        self.entries.iter().any(|Conclusion { subject, action, .. }| {
            *action == Action::Proxy
                && (subject.name.as_str(), subject.app.as_deref(), subject.network.as_str()) == (name, app, network)
        })
    }

    /// 墙上时间可能被调回，到期时间不一定随写入先后递增。
    fn expire(&mut self, now: SystemTime) {
        self.entries.retain(|entry| entry.until > now);
    }
}

/// 学习表。克隆共享同一份内容。
#[derive(Clone, Default)]
pub(crate) struct Learning(Arc<Mutex<Table>>);

impl Learning {
    fn table(&self) -> MutexGuard<'_, Table> {
        self.0.lock().expect("学习表锁")
    }

    pub fn revision(&self) -> u64 {
        self.table().revision
    }

    pub fn read(&self, subject: &Subject) -> Option<Action> {
        self.table().read(subject, SystemTime::now())
    }

    /// DNS 查询不带业务端口。只要同一应用在当前网络有该域名的代理结论，就不把查询额外暴露给本机。
    pub fn proxies(&self, host: &str, app: Option<&str>, network: &str) -> Result<bool> {
        Ok(self.table().proxies(&canonical(host)?, app, network, SystemTime::now()))
    }

    pub fn list(&self) -> Vec<Conclusion> {
        let mut table = self.table();
        table.expire(SystemTime::now());
        table.entries.iter().cloned().collect()
    }

    pub fn clear(&self) {
        let mut table = self.table();
        table.revision += 1;
        table.entries.clear();
    }

    /// 待交接的结论。`revision` 是建链开始时的值。
    pub fn learned(&self, revision: u64, subject: Subject, action: Action) -> Learned {
        Learned(Some(Lesson { learning: self.clone(), revision, subject, action }))
    }
}

/// 真正交接业务后才记住本次建链的结论，直接丢弃则不留下记录。
#[derive(Default)]
pub struct Learned(Option<Lesson>);

struct Lesson {
    learning: Learning,
    revision: u64,
    subject: Subject,
    action: Action,
}

impl Learned {
    /// 建链期间切换过网络、重载过规则或清空过记录时不写入。
    pub fn commit(self) {
        if let Some(Lesson { learning, revision, subject, action }) = self.0 {
            learning.table().remember(revision, subject, action, SystemTime::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const START: SystemTime = SystemTime::UNIX_EPOCH;

    fn subject(host: &str) -> Subject {
        Subject::new("wifi".into(), Some("org.one".into()), "tcp", &Target::new(host, 443)).unwrap()
    }

    #[test]
    fn conclusions_are_scoped_and_expire() {
        let mut table = Table::default();
        let target = subject("Test.example.");
        table.remember(0, target.clone(), Action::Proxy, START);
        assert_eq!(table.read(&subject("test.example"), START), Some(Action::Proxy));
        for other in [
            Subject { app: Some("org.two".into()), ..target.clone() },
            Subject { app: None, ..target.clone() },
            Subject { port: 80, ..target.clone() },
            Subject { protocol: "udp", ..target.clone() },
            Subject { network: "wired".into(), ..target.clone() },
            subject("sub.test.example"),
        ] {
            assert_eq!(table.read(&other, START), None, "{other:?}");
        }
        let last = START + TTL - Duration::from_millis(1);
        assert_eq!(table.read(&target, last), Some(Action::Proxy));
        assert_eq!(table.read(&target, START + TTL), None);
        assert!(table.entries.is_empty());
    }

    #[test]
    fn a_repeated_success_renews_the_conclusion() {
        let mut table = Table::default();
        let later = START + TTL / 2;
        table.remember(0, subject("a.test"), Action::Proxy, START);
        table.remember(0, subject("A.test."), Action::Direct, later);
        assert_eq!(table.entries.len(), 1);
        assert_eq!(table.read(&subject("a.test"), START + TTL), Some(Action::Direct));
        assert_eq!(table.read(&subject("a.test"), later + TTL), None);
    }

    #[test]
    fn the_oldest_write_is_dropped_first() {
        let mut table = Table::default();
        for index in 0..MAX_ENTRIES {
            table.remember(0, subject(&format!("h{index}.test")), Action::Direct, START);
        }
        // 重写过的条目不再是最早的。
        table.remember(0, subject("h0.test"), Action::Direct, START);
        table.remember(0, subject("new.test"), Action::Direct, START);
        assert_eq!(table.entries.len(), MAX_ENTRIES);
        for (host, known) in [("h0.test", true), ("h1.test", false), ("h2.test", true), ("new.test", true)] {
            assert_eq!(table.read(&subject(host), START).is_some(), known, "{host}");
        }
    }

    #[test]
    fn dns_names_match_equivalent_spellings_of_the_same_app_and_network() {
        for (host, question) in [("Example.TEST.", "example.test"), ("例子.TEST.", "xn--fsqu00a.test")] {
            let mut table = Table::default();
            table.remember(0, subject(host), Action::Proxy, START);
            assert!(table.proxies(question, Some("org.one"), "wifi", START));
            assert!(!table.proxies(question, Some("org.two"), "wifi", START));
            assert!(!table.proxies(question, None, "wifi", START));
            assert!(!table.proxies(question, Some("org.one"), "other", START));
            assert!(!table.proxies(question, Some("org.one"), "wifi", START + TTL));
            table.remember(0, subject(question), Action::Direct, START);
            assert!(!table.proxies(question, Some("org.one"), "wifi", START));
        }
    }

    #[test]
    fn nothing_is_written_after_a_reset() {
        let learning = Learning::default();
        let stale = learning.learned(learning.revision(), subject("a.test"), Action::Proxy);
        learning.clear();
        stale.commit();
        assert!(learning.list().is_empty());
        learning.learned(learning.revision(), subject("a.test"), Action::Proxy).commit();
        assert_eq!(learning.list().len(), 1);
    }

    #[test]
    fn listed_conclusions_keep_the_wire_shape() {
        let entry = Conclusion { subject: subject("Test.example."), action: Action::Proxy, until: START };
        assert_eq!(
            json!(entry),
            json!({
                "host": "Test.example.", "port": 443, "app": "org.one", "networkID": "wifi", "protocol": "tcp",
                "action": "proxy", "expiresAt": "1970-01-01T00:00:00.000Z",
            })
        );
        let anonymous = Subject { app: None, ..subject("a.test") };
        assert!(json!(anonymous).get("app").is_none());
    }
}
