//! 启动前的完整校验。每个问题都指出对应的设置项，控制台据此定位。

use serde::Deserialize;
use serde_json::Value;
use std::{collections::HashMap, path::Path};
use wataru_base::{
    Fault, Result, Target,
    addr::{is_ip, parse_authority, parse_fixed_target, split_zone},
    config::{Env, load_token, read_file},
    listener::conflicts,
    profile::{Capture, CaptureMode, CloudflareRoute, Network, Route, RouteKind, RoutePolicy, UuRoute},
};
use wataru_client::Config;
use wataru_policy::{Policy, address::parse_range, database::read_database};
use wataru_tls::{check_identity, check_pem};
use wataru_transports::{cloudflare, uu};
use wataru_tunnel::packet::valid_mtu;

pub fn field(name: &'static str, message: impl Into<wataru_base::fault::Text>) -> Fault {
    Fault::new("ERR_CONFIG", message).with_field(name)
}

/// 控制台保存的配置，加上本次安装的组件位置。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchConfig {
    listen_host: String,
    listen_port: u16,
    server_name: String,
    token_file: String,
    ca_file: Option<String>,
    connect_timeout_ms: u64,
    heartbeat_timeout_ms: u64,
    stall_timeout_ms: u64,
    max_connections: u64,
    pub fixed_target: Option<String>,
    pub uu: Option<UuConfig>,
    pub cloudflare: Option<CloudflareRoute>,
    #[serde(rename = "selectedRouteID")]
    pub selected_route_id: Option<String>,
    #[serde(rename = "endpointID")]
    endpoint_id: Option<String>,
    route_policy: Value,
    #[serde(default)]
    route_policies: HashMap<String, Value>,
    routes: Vec<RouteConfig>,
    #[serde(default = "wataru_base::profile::default_policy")]
    policy: Value,
    capture: Value,
    dns_servers: Option<Vec<String>>,
    bypass: Option<Vec<String>>,
    #[serde(rename = "networkID")]
    network_id: Option<String>,
}

/// 内置 UU 要连接的设备，以及设备侧的出口端点。
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UuConfig {
    helper: Option<String>,
    state_dir: Option<String>,
    #[serde(rename = "deviceID")]
    pub device_id: String,
    pub exit_host: String,
    pub exit_port: u16,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RouteConfig {
    #[serde(default)]
    id: String,
    #[serde(rename = "endpointID", default)]
    endpoint_id: String,
    kind: String,
    dial_host: Option<String>,
    dial_port: Option<u16>,
    #[serde(flatten)]
    identity: Endpoint,
    uu: Option<UuConfig>,
    cloudflare: Option<CloudflareRoute>,
}

/// 出口身份所需的文件与名称。
#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Endpoint {
    #[serde(default)]
    server_name: String,
    #[serde(default)]
    token_file: String,
    ca_file: Option<String>,
}

impl Endpoint {
    fn ca_file(&self) -> Option<&str> {
        self.ca_file.as_deref().filter(|path| !path.is_empty())
    }

    /// 空路径与没有路径是同一份身份。
    fn matches(&self, other: &Self) -> bool {
        (&self.server_name, self.ca_file(), &self.token_file)
            == (&other.server_name, other.ca_file(), &other.token_file)
    }

    pub fn check(&self) -> Result<()> {
        load_token(Some(&self.token_file), &Env::default())
            .map_err(|_| field("tokenFile", "客户端凭据不可读或格式不正确，请重新选择。"))?;
        check_identity(&self.server_name).map_err(|fault| field("serverName", fault.to_string()))?;
        if let Some(path) = self.ca_file() {
            let checked = read_file(path).and_then(|pem| check_pem(&pem));
            checked.map_err(|_| field("caFile", "无法读取信任证书，请检查 PEM 文件。"))?;
        }
        Ok(())
    }
}

/// 通过校验的启动参数。
pub struct Prepared {
    pub args: Vec<String>,
    pub network: Network,
}

pub async fn preflight(config: &LaunchConfig, rules_file: &Path) -> Result<Prepared> {
    if config.fixed_target.as_deref() == Some("") {
        return Err(field("fixedTarget", "请填写固定 TCP 目标。"));
    }
    let args = config.arguments();
    let identity = config.identity();
    // 先报告身份文件的问题，它们能指到具体设置项；其余参数错误没有对应的设置项。
    identity.check()?;
    Config::load(args.clone(), &Env::default(), true)?;
    let network = config.network(identity, rules_file).await?;
    Ok(Prepared { args, network })
}

impl LaunchConfig {
    fn identity(&self) -> Endpoint {
        Endpoint {
            server_name: self.server_name.clone(),
            token_file: self.token_file.clone(),
            ca_file: self.ca_file.clone(),
        }
    }

    fn arguments(&self) -> Vec<String> {
        let mut args: Vec<String> = [
            ("--host", self.listen_host.clone()),
            ("--port", self.listen_port.to_string()),
            ("--server-name", self.server_name.clone()),
            ("--token-file", self.token_file.clone()),
            ("--connect-timeout", self.connect_timeout_ms.to_string()),
            ("--heartbeat-timeout", self.heartbeat_timeout_ms.to_string()),
            ("--stall-timeout", self.stall_timeout_ms.to_string()),
            ("--max-connections", self.max_connections.to_string()),
        ]
        .into_iter()
        .flat_map(|(flag, value)| [flag.to_owned(), value])
        .collect();
        for (flag, value) in [("--ca-file", &self.ca_file), ("--target", &self.fixed_target)] {
            if let Some(value) = value.as_ref().filter(|value| !value.is_empty()) {
                args.extend([flag.to_owned(), value.clone()]);
            }
        }
        args
    }

    /// 线路携带的身份必须与所属出口一致。组件只得到自己的配置，得不到内层身份文件。
    async fn network(&self, identity: Endpoint, rules_file: &Path) -> Result<Network> {
        let policy = Policy::new(&self.policy.clone().into(), &read_database(Some(rules_file))?)?;
        let route_policy =
            |value: &Value| RoutePolicy::deserialize(value).map_err(|_| field("routePolicy", "请选择线路策略。"));
        let route_policies = self.route_policies.iter();
        let route_policies = route_policies.map(|(name, value)| Ok((name.clone(), route_policy(value)?)));
        let fixed = self.fixed_target.is_some();
        let mut network = Network {
            routes: Vec::new(),
            endpoint_id: self.endpoint_id.clone().unwrap_or_default(),
            selected_route_id: self.selected_route_id.clone().unwrap_or_default(),
            route_policy: route_policy(&self.route_policy)?,
            route_policies: route_policies.collect::<Result<_>>()?,
            policy: self.policy.clone(),
            capture: capture(&self.capture, fixed)?,
            dns_servers: self.dns_servers.clone(),
            bypass: self.bypass.clone(),
            fixed,
            network_id: self.network_id.clone(),
        };
        if !self.dns_servers.iter().flatten().all(|address| is_ip(address)) {
            return Err(field("dnsServers", "请使用 DNS 服务器 IP。"));
        }
        if self.bypass.iter().flatten().any(|range| parse_range(range).is_err()) {
            return Err(field("bypass", "排除路由需要 IP 或 CIDR。"));
        }
        if network.capture.mode == CaptureMode::Tun {
            self.check_tun(&network, &policy)?;
        }
        let selected = self.routes.iter().position(|route| route.id == network.selected_route_id);
        let selected = selected.filter(|index| {
            let unique = self
                .routes
                .iter()
                .enumerate()
                .all(|(at, route)| self.routes[..at].iter().all(|earlier| earlier.id != route.id));
            unique && !network.endpoint_id.is_empty() && self.routes[*index].endpoint_id == network.endpoint_id
        });
        let selected = selected.ok_or_else(|| field("routes", "请核对所选出口和线路标识。"))?;
        let mut identities = HashMap::from([(network.endpoint_id.as_str(), &identity)]);
        let mut routes = Vec::new();
        // 选中的线路排在最前，同一 UU 账号目录只能运行一个时由它优先。
        let others = self.routes.iter().enumerate().filter(|(index, _)| *index != selected);
        for route in std::iter::once(&self.routes[selected]).chain(others.map(|(_, route)| route)) {
            let checked = self.check_route(route, &mut identities).await;
            routes.push(checked.map_err(|fault| fault.with_route(&route.id))?);
        }
        network.routes = routes;
        check_rules(&network)?;
        Ok(network)
    }

    /// 地址式 TUN 在接管前就要确定全部路由，先确认策略能够表达，且不会把外层流量送进隧道。
    fn check_tun(&self, network: &Network, policy: &Policy) -> Result<()> {
        let addresses: Vec<String> = self
            .routes
            .iter()
            .filter(|route| route.kind == "tcp")
            .filter_map(|route| route.dial_host.as_deref().filter(|host| is_ip(host)))
            .map(|host| split_zone(host).0.to_owned())
            .collect();
        if addresses.len() != self.routes.len() && !network.capture.dns_proxy {
            return Err(field(
                "capture",
                "TUN 外层线路需要引导解析，请明确启用独立 DNS 代理，避免隧道断线后无法重连。",
            ));
        }
        let bypass: Vec<String> = self.bypass.iter().flatten().cloned().chain(addresses).collect();
        let plan = policy.routes(&bypass, &network.tunnel_resolvers())?;
        if !plan.unsupported.is_empty() {
            let rules = self.policy["rules"].as_array().map(Vec::as_slice).unwrap_or_default().iter().enumerate();
            let positions: Vec<String> = rules
                .filter(|(_, rule)| plan.unsupported.iter().any(|id| rule["id"] == id.as_str()))
                .map(|(index, rule)| format!("{}（{}）", index + 1, rule["type"].as_str().unwrap_or_default()))
                .collect();
            let message = format!("地址式 TUN 无法表达这些规则，请改用透明代理：{}", positions.join("、"));
            return Err(field("policy", message));
        }
        if plan.included.is_empty() {
            return Err(field("policy", "没有需要通过 TUN 的目标，请选用手动直连或配置代理网段。"));
        }
        Ok(())
    }

    async fn check_route<'a>(
        &self,
        route: &'a RouteConfig,
        identities: &mut HashMap<&'a str, &'a Endpoint>,
    ) -> Result<Route> {
        let known = identities.get(route.endpoint_id.as_str());
        let consistent = known.is_none_or(|identity| identity.matches(&route.identity));
        if route.id.is_empty() || route.endpoint_id.is_empty() || !consistent {
            return Err(field("routes", "同一出口的线路必须使用同一份身份。"));
        }
        if known.is_none() {
            route.identity.check()?;
            identities.insert(&route.endpoint_id, &route.identity);
        }
        let mut checked = Route {
            id: route.id.clone(),
            endpoint_id: route.endpoint_id.clone(),
            kind: RouteKind::Tcp,
            server_name: Some(route.identity.server_name.clone()),
            ca_file: route.identity.ca_file.clone(),
            token_file: Some(route.identity.token_file.clone()),
            dial_host: None,
            dial_port: None,
            uu: None,
            cloudflare: None,
        };
        match (route.kind.as_str(), &route.uu, &route.cloudflare, &route.dial_host, route.dial_port) {
            ("uu", Some(uu), ..) => {
                checked.kind = RouteKind::Uu;
                checked.uu = Some(self.check_uu(uu).await?);
            }
            ("cloudflare", _, Some(cloudflare), ..) => {
                cloudflare::check(cloudflare).await?;
                checked.kind = RouteKind::Cloudflare;
                checked.cloudflare = Some(cloudflare.clone());
            }
            ("tcp", _, _, Some(host), Some(port)) if !host.is_empty() => {
                let target = Target::new(host, port);
                if parse_authority(&target.to_string(), None).is_none() {
                    return Err(field("dialHost", "转发地址或端口不合法。"));
                }
                if conflicts(&Target::new(&self.listen_host, self.listen_port), &target) {
                    return Err(field("dialPort", "转发端口与本地监听端口冲突。"));
                }
                (checked.dial_host, checked.dial_port) = (Some(target.host), Some(port));
            }
            _ => return Err(field("routes", "缺少线路所需的连接参数。")),
        }
        Ok(checked)
    }

    async fn check_uu(&self, config: &UuConfig) -> Result<UuRoute> {
        let UuConfig { helper, state_dir, device_id, exit_host, exit_port } = config;
        if device_id.trim().is_empty() {
            return Err(field("device", "请选择 UU 设备。"));
        }
        let target = Target::new(exit_host, *exit_port).to_string();
        parse_fixed_target(&target, "--target")
            .map_err(|_| field("exitHost", "出口端点不正确，请填写被控设备可访问的隧道服务主机和端口。"))?;
        let (helper, state_dir) = (helper.clone().unwrap_or_default(), state_dir.clone().unwrap_or_default());
        uu::check(&helper, &state_dir).await?;
        Ok(UuRoute { helper, state_dir, device_id: device_id.clone(), target, listen_port: self.listen_port })
    }
}

fn capture(value: &Value, fixed: bool) -> Result<Capture> {
    let refused = || field("capture", "固定 TCP 映射只支持手动入口。");
    let mode = CaptureMode::deserialize(&value["mode"]).map_err(|_| refused())?;
    let dns_proxy = value["dnsProxy"] == true;
    if fixed && (mode != CaptureMode::Manual || dns_proxy) {
        return Err(refused());
    }
    let mtu = value["mtu"].as_u64().filter(|mtu| valid_mtu(*mtu)).and_then(|mtu| u16::try_from(mtu).ok());
    if mode == CaptureMode::Tun && mtu.is_none() {
        return Err(field("mtu", "MTU 必须为 1280 至 9000。"));
    }
    Ok(Capture { mode, mtu, dns_proxy })
}

/// 规则指定的线路必须存在；锁定线路时只能指向所选线路。
fn check_rules(network: &Network) -> Result<()> {
    let rules = network.policy["rules"].as_array().map(Vec::as_slice).unwrap_or_default();
    for (index, rule) in rules.iter().enumerate() {
        let (route, endpoint) = (rule["routeID"].as_str(), rule["endpointID"].as_str());
        if rule["enabled"] == Value::Bool(false) || route.is_none() && endpoint.is_none() {
            continue;
        }
        let locked = network.route_policy == RoutePolicy::Locked;
        let candidates = network.routes.iter().take(if locked { 1 } else { usize::MAX });
        let found = candidates.into_iter().any(|candidate| {
            route.is_none_or(|id| candidate.id == id) && endpoint.is_none_or(|id| candidate.endpoint_id == id)
        });
        if !found {
            return Err(field("policy", format!("规则 {} 指定的线路不存在或与锁定线路冲突。", index + 1)));
        }
    }
    Ok(())
}
