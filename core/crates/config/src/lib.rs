//! 可移植的业务配置，以及由它得出的运行计划。
//!
//! [`Configuration`] 只描述入口、出口、线路、选择、分流和 DNS，可以在设备之间搬运：不含凭据内容、登录
//! 会话、组件位置和运行状态。[`Plan`] 决定哪些线路和身份真正会用到，启动、热切换和规则预览都以它为准，
//! 宿主不要另行推断。
//!
//! 没有写明的内容一律报错，不当作允许直连。

mod check;
mod plan;
mod status;

pub use plan::{Change, Outlet, Plan, RULE, Remote, Wanted};
pub use status::{RouteState, RouteStatus, UuStatus};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, time::Duration};
use wataru_base::{
    Fault, Result,
    config::{CONNECT, Common, HEARTBEAT, MAX_CONNECTIONS, STALL},
};
use wataru_policy::PolicyProfile;

/// 当前的格式版本。
pub const VERSION: u32 = 2;
/// 固定代理入口的默认端口。
pub const DEFAULT_PORT: u16 = 57724;
/// 没有指定时，出口一侧使用的 DNS 服务器。
pub const DEFAULT_RESOLVERS: [&str; 2] = ["1.1.1.1", "2606:4700:4700::1111"];

/// 没有给出网络标识时使用的值。
pub const DEFAULT_NETWORK: &str = "default";

/// 网络标识所属的类别，也就是其中 `/` 之前的部分。
pub fn category(network: &str) -> &str {
    network.split('/').next().unwrap_or_default()
}

/// 配置问题，`field` 是对应的设置项。
pub(crate) fn invalid(field: &'static str, message: impl Into<wataru_base::fault::Text>) -> Fault {
    Fault::new("ERR_CONFIG", message).with_field(field)
}

/// 一份业务配置。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Configuration {
    pub version: u32,
    #[serde(default)]
    pub inbound: Inbound,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub endpoints: Vec<Endpoint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<Route>,
    /// 省略时等于没有选择，不能启动。
    #[serde(default)]
    pub selection: Selection,
    /// 按网络类别覆盖自动选路的偏好，键为网络标识中 `/` 之前的部分。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub route_policies: BTreeMap<String, RoutePolicy>,
    #[serde(default)]
    pub policy: PolicyProfile,
    #[serde(default)]
    pub capture: Capture,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dns_servers: Vec<String>,
    /// 必须留在远端 IP 隧道之外的地址。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bypass: Vec<String>,
}

/// 本地业务入口。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Inbound {
    pub listen_host: String,
    /// 0 表示由系统分配。
    pub listen_port: u16,
    /// 固定 TCP 映射的出口侧目标。省略时提供 SOCKS5、HTTP 和 CONNECT 代理。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fixed_target: Option<String>,
    pub connect_timeout_ms: u64,
    pub heartbeat_timeout_ms: u64,
    pub stall_timeout_ms: u64,
    /// 0 表示不限制。
    pub max_connections: u64,
}

impl Default for Inbound {
    fn default() -> Self {
        let millis = |limit: Duration| limit.as_millis() as u64;
        Self {
            listen_host: "127.0.0.1".into(),
            listen_port: DEFAULT_PORT,
            fixed_target: None,
            connect_timeout_ms: millis(CONNECT),
            heartbeat_timeout_ms: millis(HEARTBEAT),
            stall_timeout_ms: millis(STALL),
            max_connections: MAX_CONNECTIONS as u64,
        }
    }
}

impl Inbound {
    pub fn common(&self) -> Common {
        Common {
            host: self.listen_host.clone(),
            port: self.listen_port,
            connect: Duration::from_millis(self.connect_timeout_ms),
            heartbeat: Duration::from_millis(self.heartbeat_timeout_ms),
            stall: Duration::from_millis(self.stall_timeout_ms),
            max_connections: usize::try_from(self.max_connections).unwrap_or(usize::MAX),
        }
    }
}

/// 一个远端出口：独立的服务器身份、信任和客户端凭据。凭据只以文件引用出现。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Endpoint {
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// 证书中应有的 DNS 名或 IP，与拨号地址无关。
    #[serde(default)]
    pub server_name: String,
    /// 私有 CA。省略时使用随程序发布的公共根证书。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<String>,
    #[serde(default)]
    pub token_file: String,
}

/// 到达某个出口的一条线路。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Route {
    pub id: String,
    #[serde(rename = "endpointID")]
    pub endpoint_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(flatten)]
    pub transport: Transport,
}

/// 线路的承载方式。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Transport {
    /// 直接拨号到出口或已有的端口映射。
    #[serde(rename_all = "camelCase")]
    Tcp {
        dial_host: String,
        dial_port: u16,
    },
    Uu {
        uu: UuTarget,
    },
    Cloudflare {
        cloudflare: Tunnel,
    },
}

/// UU 被控设备，以及从那台设备访问出口的端点。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UuTarget {
    #[serde(rename = "deviceID")]
    pub device_id: String,
    pub exit_host: String,
    pub exit_port: u16,
}

/// 已发布 TCP 服务的 Cloudflare Tunnel 主机名。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tunnel {
    pub hostname: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RouteKind {
    Uu,
    Cloudflare,
    Tcp,
}

impl Route {
    pub fn kind(&self) -> RouteKind {
        match self.transport {
            Transport::Tcp { .. } => RouteKind::Tcp,
            Transport::Uu { .. } => RouteKind::Uu,
            Transport::Cloudflare { .. } => RouteKind::Cloudflare,
        }
    }

    /// 连接这条线路本身要用到的主机。UU 的外层地址由组件报告。
    pub fn host(&self) -> Option<&str> {
        match &self.transport {
            Transport::Tcp { dial_host, .. } => Some(dial_host),
            Transport::Cloudflare { cloudflare } => Some(&cloudflare.hostname),
            Transport::Uu { .. } => None,
        }
    }
}

/// 默认业务走哪里。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Selection {
    /// 默认出口是本机：没有命中用户规则的业务全部直连。其余字段保留上一次的远端选择，供切回，也供强制
    /// 代理的规则使用。
    pub direct: bool,
    #[serde(rename = "endpointID", skip_serializing_if = "Option::is_none")]
    pub endpoint_id: Option<String>,
    /// `policy` 为 `locked` 时只用这一条，否则只在难分先后时优先。
    #[serde(rename = "routeID", skip_serializing_if = "Option::is_none")]
    pub route_id: Option<String>,
    pub policy: RoutePolicy,
}

impl Default for Selection {
    fn default() -> Self {
        Self { direct: false, endpoint_id: None, route_id: None, policy: RoutePolicy::Automatic }
    }
}

/// 在同一出口的线路之间怎样选择。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RoutePolicy {
    Automatic,
    #[serde(rename = "preferUU")]
    PreferUu,
    PreferCloudflare,
    /// 只用所选线路，不可用时失败。
    Locked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CaptureMode {
    Manual,
    System,
    Transparent,
    Tun,
}

/// 业务怎样进入内核。它不改变业务的去向。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Capture {
    pub mode: CaptureMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtu: Option<u16>,
    #[serde(default)]
    pub dns_proxy: bool,
}

impl Default for Capture {
    fn default() -> Self {
        Self { mode: CaptureMode::Manual, mtu: None, dns_proxy: false }
    }
}

impl Capture {
    /// 是否由系统扩展接入，需要本机桥。
    pub fn uses_extension(&self) -> bool {
        self.dns_proxy || matches!(self.mode, CaptureMode::Transparent | CaptureMode::Tun)
    }
}

impl Configuration {
    /// 本机直连：没有任何远端出口，监听固定的代理入口。
    pub fn local() -> Self {
        Self {
            version: VERSION,
            inbound: Inbound::default(),
            endpoints: Vec::new(),
            routes: Vec::new(),
            selection: Selection { direct: true, ..Selection::default() },
            route_policies: BTreeMap::new(),
            policy: PolicyProfile::default(),
            capture: Capture::default(),
            dns_servers: Vec::new(),
            bypass: Vec::new(),
        }
    }

    /// 读取一份配置。先核对版本：更新的格式可能含有本版本不认识的限制，不能忽略后继续使用。
    pub fn parse(value: Value) -> Result<Self> {
        match value["version"].as_u64() {
            Some(version) if version == u64::from(VERSION) => {}
            Some(version) => {
                let message = format!("不支持的配置版本 {version}，当前版本为 {VERSION}");
                return Err(Fault::new("ERR_CONFIG_VERSION", message));
            }
            None => return Err(Fault::new("ERR_CONFIG_VERSION", "配置没有标明格式版本")),
        }
        Self::deserialize(value).map_err(|error| Fault::new("ERR_CONFIG", format!("配置无法识别：{error}")))
    }

    /// 只涉及一条线路的同一份配置，用来单独检查它：不因规则用到别的出口而读取它们的身份。
    pub fn focused(&self, route_id: &str) -> Self {
        let selection = Selection {
            direct: false,
            endpoint_id: None,
            route_id: Some(route_id.into()),
            policy: RoutePolicy::Locked,
        };
        let inbound = Inbound { fixed_target: None, ..self.inbound.clone() };
        let policy = PolicyProfile::from(serde_json::json!({"mode": "proxy"}));
        let (capture, route_policies) = (Capture::default(), BTreeMap::new());
        Self { inbound, selection, policy, capture, route_policies, ..self.clone() }
    }

    /// 按标识查找出口。
    pub fn endpoint(&self, id: &str) -> Option<&Endpoint> {
        self.endpoints.iter().find(|endpoint| endpoint.id == id)
    }
}
