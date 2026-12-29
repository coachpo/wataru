//! 运行计划：哪些线路会用到，每次判定可以走哪些线路。

use crate::{Capture, CaptureMode, Configuration, DEFAULT_RESOLVERS, Endpoint, Route, RoutePolicy, Transport, invalid};
use serde_json::{Value, json};
use wataru_base::{
    Fault, Result,
    addr::{is_ip, split_zone},
};
use wataru_policy::{Database, Policy, PolicyProfile};

/// 规则要求的出口或线路在本次运行中无法满足。
pub const RULE: &str = "ERR_ROUTE_RULE";

/// 一份通过检查的配置和由它得出的安排。
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    configuration: Configuration,
    outlet: Outlet,
    /// 可能用到的线路，所选线路在最前，其余保持配置的次序。
    routes: Vec<Route>,
    /// 规则明确点名的线路，与 `routes` 一一对应。
    named: Vec<bool>,
    required: bool,
}

/// 没有规则指定去向的业务走哪里。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outlet {
    /// 本机直连。`Some` 是保留的远端选择，只供没有写明出口的强制代理规则使用。
    Direct(Option<Remote>),
    Remote(Remote),
}

/// 默认的远端出口，以及怎样到达它。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Remote {
    pub endpoint_id: String,
    pub route_id: String,
    pub policy: RoutePolicy,
}

/// 一次判定对出口和线路的要求。两项都为空表示默认代理出口。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Wanted<'a> {
    pub endpoint_id: Option<&'a str>,
    pub route_id: Option<&'a str>,
}

/// 从一份计划换到另一份要付出什么代价。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// 运行参数相同。
    None,
    /// 监听和已有连接都不受影响。
    Live,
    /// 必须重新监听，列出不能热切换的设置项。
    Restart(Vec<&'static str>),
}

/// 已启用、要求经过代理的一条规则。
struct Forced<'a> {
    /// 在完整列表里的序号，从 1 起。
    position: usize,
    wanted: Wanted<'a>,
}

fn forced(policy: &Value) -> impl Iterator<Item = Forced<'_>> {
    let rules = policy["rules"].as_array().map(Vec::as_slice).unwrap_or_default();
    let enabled = (1..).zip(rules).filter(|(_, rule)| rule["enabled"] != Value::Bool(false));
    enabled.filter(|(_, rule)| rule["action"] == "proxy").map(|(position, rule)| Forced {
        position,
        wanted: Wanted { endpoint_id: rule["endpointID"].as_str(), route_id: rule["routeID"].as_str() },
    })
}

impl Plan {
    /// 检查配置并得出安排。不读取身份文件，也不编译分流规则。
    pub fn new(configuration: Configuration) -> Result<Self> {
        configuration.check()?;
        let fixed = configuration.inbound.fixed_target.is_some();
        let remote = configuration.remote()?;
        let outlet = match (configuration.selection.direct, remote) {
            (true, _) if fixed => {
                return Err(invalid("selection", "固定 TCP 映射必须经过远端出口，不能使用本机直连。"));
            }
            (true, remote) => Outlet::Direct(remote),
            (false, Some(remote)) => Outlet::Remote(remote),
            (false, None) => return Err(invalid("selection", "请先选择出口，或改用本机直连。")),
        };
        let (routes, named) = configuration.arrange(&outlet, fixed)?;
        for route in &routes {
            route.check(&configuration.inbound)?;
        }
        let policy = configuration.policy.as_value();
        let required = match outlet {
            // 只有强制代理的规则才用得到线路。
            Outlet::Direct(_) => !routes.is_empty(),
            Outlet::Remote(_) => {
                fixed
                    || configuration.capture.mode == CaptureMode::Tun
                    || policy["mode"] != "direct"
                    || forced(policy).next().is_some()
            }
        };
        Ok(Self { configuration, outlet, routes, named, required })
    }

    pub fn configuration(&self) -> &Configuration {
        &self.configuration
    }

    pub fn outlet(&self) -> &Outlet {
        &self.outlet
    }

    /// 可能用到的线路，所选线路在最前。其余线路不启动组件，也不读取身份。
    pub fn routes(&self) -> &[Route] {
        &self.routes
    }

    /// 需要读取身份的出口。
    pub fn endpoints(&self) -> impl Iterator<Item = &Endpoint> {
        let used = |endpoint: &&Endpoint| self.routes.iter().any(|route| route.endpoint_id == endpoint.id);
        self.configuration.endpoints.iter().filter(used)
    }

    /// 是否有业务可能经过线路。纯直连的配置平时不启动传输组件，也不做健康检查。
    pub fn needs_routes(&self) -> bool {
        self.required
    }

    /// 默认出口是本机。
    pub fn is_direct(&self) -> bool {
        matches!(self.outlet, Outlet::Direct(_))
    }

    /// 默认代理出口。选择本机直连时是保留的远端选择。
    pub fn remote(&self) -> Option<&Remote> {
        match &self.outlet {
            Outlet::Remote(remote) => Some(remote),
            Outlet::Direct(remote) => remote.as_ref(),
        }
    }

    /// 默认出口所选的线路，用来标识正在使用的选择。本机直连时为空串，保留的远端选择不算。
    pub fn route_id(&self) -> &str {
        match &self.outlet {
            Outlet::Remote(remote) => &remote.route_id,
            Outlet::Direct(_) => "",
        }
    }

    /// 编译实际生效的分流规则，规则预览和运行共用。
    pub fn compile(&self, database: &Database) -> Result<Policy> {
        if self.configuration.inbound.fixed_target.is_some() {
            // 固定映射不做分流，保存着的规则有问题也不影响它。
            return Policy::new(&PolicyProfile::from(json!({"mode": "proxy"})), database);
        }
        let profile = &self.configuration.policy;
        if self.is_direct() { Policy::local(profile, database) } else { Policy::new(profile, database) }
    }

    /// 一次判定可以使用的线路，是 [`Plan::routes`] 中的下标。`category` 是当前的网络类别。
    ///
    /// 锁定只约束默认出口选哪条线路。规则写明的其他出口或线路按规则执行，不因锁定而改道，也不会反过来
    /// 放宽锁定。没有交集时报错，不会改用别的出口。
    pub fn eligible(&self, wanted: Wanted<'_>, category: &str) -> Result<Vec<usize>> {
        let refused = |message| Err(Fault::new(RULE, message));
        if let Some(id) = wanted.route_id {
            let Some(line) = self.routes.iter().position(|route| route.id == id) else {
                return refused("规则指定的线路不存在");
            };
            if wanted.endpoint_id.is_some_and(|endpoint| endpoint != self.routes[line].endpoint_id) {
                return refused("规则指定的线路不属于指定的出口");
            }
            return Ok(vec![line]);
        }
        let Some(endpoint) = wanted.endpoint_id.or(self.remote().map(|remote| remote.endpoint_id.as_str())) else {
            return refused("没有可用的远端出口");
        };
        let lines = (0..self.routes.len()).filter(|&line| self.routes[line].endpoint_id == endpoint);
        let lines: Vec<_> = lines.filter(|&line| self.allows(line, category)).collect();
        if lines.is_empty() { refused("规则指定的出口没有可用线路") } else { Ok(lines) }
    }

    /// 锁定是否允许没有点名的业务使用这条线路。
    fn allows(&self, line: usize, category: &str) -> bool {
        let route = &self.routes[line];
        self.remote().is_none_or(|remote| {
            route.endpoint_id != remote.endpoint_id
                || route.id == remote.route_id
                || self.route_policy(category) != Some(RoutePolicy::Locked)
        })
    }

    /// 当前网络下有没有业务可能使用这条线路，决定要不要对它做健康检查。
    pub fn uses(&self, line: usize, category: &str) -> bool {
        self.named[line] || self.allows(line, category)
    }

    /// 默认代理出口在当前网络下的线路策略。锁定优先于按网络类别的偏好。
    pub fn route_policy(&self, category: &str) -> Option<RoutePolicy> {
        let policy = self.remote()?.policy;
        if policy == RoutePolicy::Locked {
            return Some(policy);
        }
        Some(self.configuration.route_policies.get(category).copied().unwrap_or(policy))
    }

    /// 出口一侧使用的 DNS 服务器。
    pub fn resolvers(&self) -> Vec<String> {
        match &self.configuration.dns_servers[..] {
            [] => DEFAULT_RESOLVERS.map(str::to_owned).to_vec(),
            servers => servers.to_vec(),
        }
    }

    /// 随 TUN 安装到系统的 DNS 服务器。已有独立 DNS 代理，或没有业务需要经过隧道时不安装。
    pub fn tunnel_resolvers(&self) -> Vec<String> {
        let policy = self.configuration.policy.as_value();
        let direct = (self.is_direct() || policy["mode"] == "direct") && forced(policy).next().is_none();
        if self.configuration.capture.dns_proxy || direct { Vec::new() } else { self.resolvers() }
    }

    /// 地址式 TUN 在接管前就要确定全部路由，先确认策略能够表达，且不会把外层流量送进隧道。
    pub fn check_tunnel(&self, policy: &Policy) -> Result<()> {
        let capture = &self.configuration.capture;
        if capture.mode != CaptureMode::Tun {
            return Ok(());
        }
        let addresses: Vec<String> = self
            .routes
            .iter()
            .filter_map(|route| match &route.transport {
                Transport::Tcp { dial_host, .. } if is_ip(dial_host) => Some(split_zone(dial_host).0.to_owned()),
                _ => None,
            })
            .collect();
        if addresses.len() != self.routes.len() && !capture.dns_proxy {
            return Err(invalid(
                "capture",
                "TUN 外层线路需要引导解析，请明确启用独立 DNS 代理，避免隧道断线后无法重连。",
            ));
        }
        let bypass: Vec<String> = self.configuration.bypass.iter().cloned().chain(addresses).collect();
        let projection = policy.routes(&bypass, &self.tunnel_resolvers())?;
        if !projection.unsupported.is_empty() {
            let rules = self.configuration.policy.as_value()["rules"].as_array().map(Vec::as_slice).unwrap_or_default();
            let positions: Vec<String> = (1..)
                .zip(rules)
                .filter(|(_, rule)| projection.unsupported.iter().any(|id| rule["id"] == id.as_str()))
                .map(|(position, rule)| format!("{position}（{}）", rule["type"].as_str().unwrap_or_default()))
                .collect();
            let message = format!("地址式 TUN 无法表达这些规则，请改用透明代理：{}", positions.join("、"));
            return Err(invalid("policy", message));
        }
        if projection.included.is_empty() {
            return Err(invalid("policy", "没有需要通过 TUN 的目标，请选用手动直连或配置代理网段。"));
        }
        Ok(())
    }

    /// 换成 `next` 的代价。只比较影响运行的内容，名称的变化不算。
    pub fn change(&self, next: &Self) -> Change {
        let (old, new) = (&self.configuration, &next.configuration);
        let mut reasons = Vec::new();
        let mut keep = |field, same: bool| {
            if !same {
                reasons.push(field)
            }
        };
        keep("listenHost", old.inbound.listen_host == new.inbound.listen_host);
        keep("listenPort", old.inbound.listen_port == new.inbound.listen_port);
        keep("fixedTarget", old.inbound.fixed_target == new.inbound.fixed_target);
        keep("maxConnections", old.inbound.max_connections == new.inbound.max_connections);
        // 手动填写和系统代理都经过同一个监听，互换不影响它。扩展经本机桥接入，桥和监听一起建立。
        let extension = |capture: &Capture| capture.uses_extension().then(|| capture.clone());
        keep("capture", extension(&old.capture) == extension(&new.capture));
        // 接管之前已经按旧的规则和线路装好系统路由，只能重新接管。
        let same = self.runtime() == next.runtime();
        if new.capture.mode == CaptureMode::Tun && !same && !reasons.contains(&"capture") {
            reasons.push("capture");
        }
        match () {
            () if !reasons.is_empty() => Change::Restart(reasons),
            () if same => Change::None,
            () => Change::Live,
        }
    }

    /// 默认出口、到达它的线路和它的身份都相同。不同时，换用之前要先确认新的出口可用。
    pub fn same_exit(&self, next: &Self) -> bool {
        let lines = |plan: &Self| -> Vec<_> {
            let of_default =
                |route: &&Route| plan.remote().is_some_and(|remote| remote.endpoint_id == route.endpoint_id);
            plan.routes.iter().filter(of_default).map(|route| (route.id.clone(), route.transport.clone())).collect()
        };
        let identity = |plan: &Self| {
            let endpoint = plan.remote().and_then(|remote| plan.configuration.endpoint(&remote.endpoint_id));
            endpoint
                .map(|endpoint| (endpoint.server_name.clone(), endpoint.ca_file.clone(), endpoint.token_file.clone()))
        };
        self.outlet == next.outlet && lines(self) == lines(next) && identity(self) == identity(next)
    }

    /// 去掉只供展示的名称和用不到的内容。
    fn runtime(&self) -> impl PartialEq {
        let unnamed = |route: &Route| Route { name: String::new(), ..route.clone() };
        let endpoints: Vec<_> =
            self.endpoints().map(|endpoint| Endpoint { name: String::new(), ..endpoint.clone() }).collect();
        let Configuration { inbound, route_policies, policy, capture, dns_servers, bypass, .. } =
            self.configuration.clone();
        let routes: Vec<_> = self.routes.iter().map(unnamed).collect();
        (inbound, endpoints, routes, self.outlet.clone(), route_policies, policy, capture, (dns_servers, bypass))
    }
}

impl Configuration {
    /// 选择中的远端部分。只写明出口时，以它的第一条线路为准。
    fn remote(&self) -> Result<Option<Remote>> {
        let selection = &self.selection;
        let route = match (&selection.route_id, &selection.endpoint_id) {
            (Some(id), _) => self.routes.iter().find(|route| route.id == *id),
            (None, Some(_)) if selection.policy == RoutePolicy::Locked => {
                return Err(invalid("selection", "锁定线路时必须指明是哪一条。"));
            }
            (None, Some(id)) => self.routes.iter().find(|route| route.endpoint_id == *id),
            (None, None) => None,
        };
        Ok(route.map(|route| Remote {
            endpoint_id: route.endpoint_id.clone(),
            route_id: route.id.clone(),
            policy: selection.policy,
        }))
    }

    /// 会用到的线路，以及其中哪些是规则点名的。
    fn arrange(&self, outlet: &Outlet, fixed: bool) -> Result<(Vec<Route>, Vec<bool>)> {
        let remote = match outlet {
            Outlet::Remote(remote) | Outlet::Direct(Some(remote)) => Some(remote),
            Outlet::Direct(None) => None,
        };
        // 默认出口可以使用的线路。按网络类别锁定时，换一个网络就可能用到其余线路。
        let of_default = |route: &Route| {
            remote.is_some_and(|remote| {
                route.endpoint_id == remote.endpoint_id
                    && (remote.policy != RoutePolicy::Locked || route.id == remote.route_id)
            })
        };
        let mut used: Vec<bool> =
            self.routes.iter().map(|route| matches!(outlet, Outlet::Remote(_)) && of_default(route)).collect();
        let mut named = vec![false; self.routes.len()];
        let rules = if fixed { &Value::Null } else { self.policy.as_value() };
        for Forced { position, wanted } in forced(rules) {
            let conflict = |problem: &str| Err(invalid("policy", format!("规则 {position} {problem}")));
            if let Some(id) = wanted.route_id {
                let line = self.routes.iter().position(|route| route.id == id);
                let line = line.filter(|&line| {
                    wanted.endpoint_id.is_none_or(|endpoint| endpoint == self.routes[line].endpoint_id)
                });
                let Some(line) = line else {
                    return conflict("指定的线路不存在，或不属于指定的出口。");
                };
                (used[line], named[line]) = (true, true);
                continue;
            }
            let Some(endpoint) = wanted.endpoint_id.or(remote.map(|remote| remote.endpoint_id.as_str())) else {
                return conflict("要求经过代理，但没有可用的远端出口。请添加出口，或停用这条规则。");
            };
            let is_default = remote.is_some_and(|remote| remote.endpoint_id == endpoint);
            let mut found = false;
            for (line, route) in self.routes.iter().enumerate() {
                let fits = if is_default { of_default(route) } else { route.endpoint_id == endpoint };
                (used[line], found) = (used[line] || fits, found || fits);
            }
            if !found {
                return conflict("指定的出口不存在，或没有线路。");
            }
        }
        let first = remote.and_then(|remote| self.routes.iter().position(|route| route.id == remote.route_id));
        let first = first.filter(|&line| used[line]);
        let rest = (0..self.routes.len()).filter(|&line| used[line] && Some(line) != first);
        let order: Vec<_> = first.into_iter().chain(rest).collect();
        Ok(order.into_iter().map(|line| (self.routes[line].clone(), named[line])).unzip())
    }
}
