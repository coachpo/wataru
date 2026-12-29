//! 不读文件、不访问网络就能发现的配置问题。
//!
//! 引用关系检查整份配置，线路参数只检查真正会用到的：闲置线路没有填完不妨碍启动。

use crate::{CaptureMode, Configuration, Inbound, Route, Transport, invalid};
use std::collections::HashSet;
use wataru_base::{
    Fault, Result, Target,
    addr::{is_ip, parse_authority, parse_fixed_target},
    config::{MAX_TIMEOUT_MS, valid_mtu},
    listener::conflicts,
};
use wataru_policy::address::parse_range;

impl Configuration {
    /// 结构、引用和取值。身份文件由使用者读取时再检查。
    pub(crate) fn check(&self) -> Result<()> {
        self.inbound.check()?;
        self.check_references()?;
        self.check_capture()?;
        if !self.dns_servers.iter().all(|address| is_ip(address)) {
            return Err(invalid("dnsServers", "请使用 DNS 服务器 IP。"));
        }
        // 其他接入方式不安装系统路由，保留的排除项不影响它们。
        if self.capture.mode == CaptureMode::Tun && self.bypass.iter().any(|range| parse_range(range).is_err()) {
            return Err(invalid("bypass", "排除路由需要 IP 或 CIDR。"));
        }
        Ok(())
    }

    fn check_references(&self) -> Result<()> {
        let mut endpoints = HashSet::new();
        if !self.endpoints.iter().all(|endpoint| !endpoint.id.is_empty() && endpoints.insert(endpoint.id.as_str())) {
            return Err(invalid("endpoints", "出口标识缺失或重复。"));
        }
        let mut routes = HashSet::new();
        for route in &self.routes {
            if route.id.is_empty() || !routes.insert(route.id.as_str()) {
                return Err(invalid("routes", "线路标识缺失或重复。"));
            }
            if !endpoints.contains(route.endpoint_id.as_str()) {
                return Err(invalid("routes", "线路所属的出口不存在。").with_route(&route.id));
            }
        }
        // 保留的远端选择即使暂时不用也必须有效，否则切回时才发现无处可去。
        let selection = &self.selection;
        if let Some(id) = &selection.route_id {
            let route = self.routes.iter().find(|route| route.id == *id);
            let route = route.ok_or_else(|| invalid("selection", "所选线路不存在，请重新选择。"))?;
            if selection.endpoint_id.as_ref().is_some_and(|endpoint| *endpoint != route.endpoint_id) {
                return Err(invalid("selection", "所选线路不属于所选出口，请重新选择。"));
            }
        } else if let Some(id) = &selection.endpoint_id
            && !self.routes.iter().any(|route| route.endpoint_id == *id)
        {
            return Err(invalid("selection", "所选出口没有可用的线路，请先添加线路。"));
        }
        Ok(())
    }

    fn check_capture(&self) -> Result<()> {
        let capture = &self.capture;
        if self.inbound.fixed_target.is_some() && (capture.mode != CaptureMode::Manual || capture.dns_proxy) {
            return Err(invalid("capture", "固定 TCP 映射只支持手动入口。"));
        }
        if capture.mode == CaptureMode::Tun && !capture.mtu.is_some_and(|mtu| valid_mtu(mtu.into())) {
            return Err(invalid("mtu", "MTU 必须为 1280 至 9000。"));
        }
        Ok(())
    }
}

impl Inbound {
    fn check(&self) -> Result<()> {
        // 空串在系统接口里表示全部地址，没有写明的地址不能扩大监听范围。
        if self.listen_host.is_empty() {
            return Err(invalid("listenHost", "监听地址不能为空。"));
        }
        let limits = [
            ("connectSeconds", self.connect_timeout_ms),
            ("heartbeatSeconds", self.heartbeat_timeout_ms),
            ("stallSeconds", self.stall_timeout_ms),
        ];
        if let Some((field, _)) = limits.into_iter().find(|(_, limit)| !(1..=MAX_TIMEOUT_MS).contains(limit)) {
            return Err(invalid(field, "期限必须在 1 毫秒到 2147483647 毫秒之间。"));
        }
        self.target().map(drop)
    }

    /// 固定 TCP 映射的目标。它由出口解析和拨号，不参与分流。
    pub fn target(&self) -> Result<Option<Target>> {
        match self.fixed_target.as_deref() {
            None => Ok(None),
            Some("") => Err(invalid("fixedTarget", "请填写固定 TCP 目标。")),
            Some(text) => parse_fixed_target(text, "固定 TCP 目标")
                .map(Some)
                .map_err(|_| invalid("fixedTarget", "请填写主机:端口或 [IPv6]:端口，端口为 1 至 65535。")),
        }
    }
}

impl Route {
    /// 连接参数是否完整，以及它会不会指回本地监听。
    pub(crate) fn check(&self, inbound: &Inbound) -> Result<()> {
        let problem = match &self.transport {
            Transport::Tcp { dial_host, dial_port } => {
                let target = Target::new(dial_host, *dial_port);
                if dial_host.is_empty() || *dial_port == 0 || parse_authority(&target.to_string(), None).is_none() {
                    Some(invalid("dialHost", "转发地址或端口不合法。"))
                } else if conflicts(&Target::new(&inbound.listen_host, inbound.listen_port), &target) {
                    Some(invalid("dialPort", "转发端口与本地监听端口冲突。"))
                } else {
                    None
                }
            }
            Transport::Uu { uu } if uu.device_id.trim().is_empty() => Some(invalid("device", "请选择 UU 设备。")),
            Transport::Uu { uu } => {
                let target = Target::new(&uu.exit_host, uu.exit_port).to_string();
                let refused =
                    |_: Fault| invalid("exitHost", "出口端点不正确，请填写被控设备可访问的隧道服务主机和端口。");
                parse_fixed_target(&target, "出口端点").map_err(refused).err()
            }
            Transport::Cloudflare { cloudflare } => {
                (!is_tunnel_name(&cloudflare.hostname)).then(|| invalid("hostname", "请填写 Tunnel 的完整域名。"))
            }
        };
        problem.map_or(Ok(()), |fault| Err(fault.with_route(&self.id)))
    }
}

/// 完整的 ASCII 主机名，不含协议、端口和路径。
fn is_tunnel_name(name: &str) -> bool {
    let label = |part: &str| {
        (1..=63).contains(&part.len())
            && part.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            && !part.starts_with('-')
            && !part.ends_with('-')
    };
    name.len() <= 253 && name.contains('.') && !is_ip(name) && name.split('.').all(label)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tunnel_names_are_complete_host_names() {
        for name in ["exit.example.com", "a.b", "xn--fsqu00a.example"] {
            assert!(is_tunnel_name(name), "{name}");
        }
        for name in
            ["", "localhost", "192.0.2.1", "exit.example.com:443", "https://exit.example.com", "-a.test", "a..b"]
        {
            assert!(!is_tunnel_name(name), "{name}");
        }
    }
}
