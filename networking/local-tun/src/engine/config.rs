//! 控制台为一次接管写出的配置。不含身份、线路名称和订阅地址。

use serde::{Deserialize, Deserializer};
use serde_json::Value;
use std::{collections::HashSet, fs, num::NonZeroU32, path::PathBuf};

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Config {
    pub entries: Vec<Entry>,
    /// 启动前由控制台核实的监听进程。运行期间只能撤回，不能换成新的进程。
    #[serde(deserialize_with = "present")]
    pub worker_proof: Option<Vec<Worker>>,
    pub protect_forwarders: bool,
    pub default_entry: String,
    pub profile: Profile,
    pub groups: Vec<Group>,
    pub health_path: Option<PathBuf>,
    pub health: Option<Health>,
    pub active_path: Option<PathBuf>,
    pub profile_path: Option<PathBuf>,
    pub lease_path: Option<PathBuf>,
    pub dns_control_path: Option<PathBuf>,
    pub owner_helper: Option<PathBuf>,
    pub subscriptions_path: Option<PathBuf>,
    pub require_subscriptions: bool,
    pub recommended: Option<Recommended>,
    pub activity: bool,
    pub physical4: Option<NonZeroU32>,
    pub physical6: Option<NonZeroU32>,
    #[serde(rename = "physicalDNS")]
    pub physical_dns: Vec<String>,
    #[serde(rename = "fakeIP")]
    pub fake_ip: bool,
    pub domains: Vec<String>,
    pub networks: Vec<String>,
    pub exclude: Vec<String>,
    pub dns: Dns,
}

/// 写成 `null` 不等于没有填写：这一项决定是否核验监听进程，不能因此悄悄关闭。
fn present<'de, D: Deserializer<'de>>(value: D) -> Result<Option<Vec<Worker>>, D::Error> {
    Vec::deserialize(value).map(Some)
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Entry {
    pub id: String,
    pub port: u16,
    pub host: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Worker {
    pub id: String,
    pub pid: i32,
    pub opened_at_ms: i64,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Profile {
    pub mode: Option<String>,
    /// 本地覆盖规则。逐条校验，见 `rules`。
    pub rules: Vec<Value>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Group {
    pub id: String,
    pub mode: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    pub members: Vec<String>,
}

fn yes() -> bool {
    true
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Health {
    pub interval_seconds: Option<f64>,
    pub timeout_seconds: Option<f64>,
    pub tolerance_ms: Option<f64>,
    pub hold_seconds: Option<f64>,
    pub prefer_primary: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Recommended {
    pub enabled: bool,
    pub proxy: String,
    pub stable: String,
    pub path: PathBuf,
    pub block_ads: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Dns {
    /// 没有命中 `rules` 的域名使用的方式。
    pub mode: Upstream,
    pub upstreams: Vec<String>,
    pub rules: Vec<Branch>,
    /// 虚拟地址的有效秒数。
    pub ttl: u32,
    /// 每个地址族同时有效的虚拟地址数。
    pub pool_size: usize,
    /// 不分配虚拟地址的后缀。
    pub exclude: Vec<String>,
    /// 用户是否同意为地址类规则解析域名。
    pub match_addresses: bool,
}

impl Default for Dns {
    fn default() -> Self {
        Self {
            mode: Upstream::Local,
            upstreams: Vec::new(),
            rules: Vec::new(),
            ttl: 30,
            pool_size: 65_532,
            exclude: Vec::new(),
            match_addresses: false,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Branch {
    pub suffix: String,
    pub mode: Upstream,
}

/// 直连域名由谁解析。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Upstream {
    /// 物理网络自己的解析器。
    Local,
    /// 只在代理一侧解析，本机不查询。
    Proxy,
    /// 用户指定的解析器。
    Custom,
}

impl Upstream {
    pub fn name(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Proxy => "proxy",
            Self::Custom => "custom",
        }
    }
}

/// 本次接管登记的入口。
#[derive(Clone, Debug)]
pub struct Listeners {
    entries: Vec<Entry>,
    active_path: Option<PathBuf>,
}

impl Listeners {
    pub fn new(config: &Config) -> Self {
        Self { entries: config.entries.clone(), active_path: config.active_path.clone() }
    }

    pub fn id(&self, port: u16) -> Option<&str> {
        self.entries.iter().find(|entry| entry.port == port).map(|entry| &*entry.id)
    }

    pub fn port(&self, id: &str) -> Option<u16> {
        self.entries.iter().find(|entry| entry.id == id).map(|entry| entry.port)
    }

    /// 现在仍可拨号的入口。
    ///
    /// 运行清单只能撤回或恢复登记过的同一对入口和端口，不能添加入口，也不能改投新的端口。清单读不到或无效时没有结果。
    pub fn active(&self) -> Option<HashSet<String>> {
        let Some(path) = &self.active_path else {
            return Some(self.entries.iter().map(|entry| entry.id.clone()).collect());
        };
        let listed: Vec<Entry> = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
        let registered = listed.into_iter().filter(|entry| self.port(&entry.id) == Some(entry.port));
        Some(registered.map(|entry| entry.id).collect())
    }

    /// 是否仍可向这个端口拨号。
    pub fn allows(&self, port: u16) -> bool {
        self.id(port).is_some_and(|id| self.active().is_some_and(|active| active.contains(id)))
    }
}
