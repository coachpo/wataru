//! TUN 会话的系统路由投影。
//!
//! 同时只有一个 IP 会话。系统扩展在装载路由之前取得第一份投影，之后通过一条订阅连接接收更新。
//! 线路、组件和物理 DNS 自身的地址必须排除在外，否则隧道会把自己的外层流量再送进隧道。

use crate::{desktop::Desktop, resolvers::system_resolvers};
use serde::Serialize;
use serde_json::json;
use std::{
    collections::BTreeSet,
    net::IpAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::oneshot, task::JoinSet};
use wataru_base::{
    Abort, Fault, Result,
    addr::{ip_text, is_ip, split_zone},
    clock::{Tick, within},
    resolve::Resolver,
};
use wataru_routing::Network;
use wataru_tunnel::{Tunnel, link::Observer};

/// 交给系统扩展安装的一份路由。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    mtu: u16,
    included_routes: Vec<String>,
    excluded_routes: Vec<String>,
    dns_servers: Vec<String>,
}

pub struct IpRoutes {
    network: Arc<Network>,
    desktop: Arc<Desktop>,
    names: OuterNames,
    stall: Duration,
    session: Mutex<Option<Session>>,
    /// 替换发送端即通知上一个订阅结束，登记和订阅之间没有空窗。
    subscriber: Mutex<Option<oneshot::Sender<()>>>,
}

/// 只共享系统查询名额，不缓存线路地址。上次投影放弃的系统查询可能还没有退出。
struct OuterNames {
    resolver: Resolver,
    budget: Duration,
}

#[derive(Clone)]
struct Session {
    peer: IpAddr,
    mtu: u16,
    tunnel: Observer,
}

impl IpRoutes {
    pub fn new(network: Arc<Network>, desktop: Arc<Desktop>, connect: Duration, stall: Duration) -> Arc<Self> {
        // 离线的备选线路可能一直解析不出来，只能占用建链预算的一部分。
        let names = OuterNames { resolver: Resolver::new(Duration::ZERO), budget: connect / 2 };
        Arc::new(Self { network, desktop, names, stall, session: Mutex::default(), subscriber: Mutex::default() })
    }

    /// 登记刚建立的 IP 会话并返回初始投影。传输连接已经建立、路由尚未安装，此时核对一次真实外层地址。
    pub async fn activate(&self, tunnel: &Tunnel, mtu: u16) -> Result<Plan> {
        self.desktop.refresh_outside().await?;
        let session = Session { peer: tunnel.peer().ip().to_canonical(), mtu, tunnel: tunnel.observer() };
        let plan = self.plan(&session).await?;
        if let Some(fault) = tunnel.failure() {
            return Err(fault);
        }
        if session.tunnel.is_closed() {
            return Err(Fault::new("ERR_TUNNEL_CLOSED", "IP 隧道已关闭"));
        }
        *self.session.lock().expect("IP 会话锁") = Some(session);
        Ok(plan)
    }

    async fn plan(&self, session: &Session) -> Result<Plan> {
        let profile = self.network.profile();
        let mut outside: BTreeSet<String> = profile.bypass.iter().flatten().cloned().collect();
        outside.insert(ip_text(session.peer));
        if profile.capture.dns_proxy {
            outside.extend(system_resolvers().into_iter().map(ip_text));
        }
        let mut names = BTreeSet::new();
        let hosts = profile.routes.iter().filter_map(|route| route.dial_host.clone());
        for host in self.network.outside().into_iter().chain(hosts) {
            if is_ip(&host) {
                outside.insert(split_zone(&host).0.to_owned());
            } else if !host.is_empty() {
                names.insert(host);
            }
        }
        outside.extend(self.names.addresses(names).await);
        let projection = self.network.routes(&outside.into_iter().collect::<Vec<_>>())?;
        if !projection.unsupported.is_empty() {
            return Err(Fault::new("ERR_POLICY", "当前策略无法投影为 IP 路由"));
        }
        Ok(Plan {
            mtu: session.mtu,
            included_routes: projection.included,
            excluded_routes: projection.excluded,
            dns_servers: self.network.resolvers().to_vec(),
        })
    }

    /// 持续推送路由更新，直到会话、订阅或扩展的连接结束。来不及推送的中间结果合并为最新一份。
    pub async fn watch(&self, extension: &Tunnel) -> Result<()> {
        let session = self.session.lock().expect("IP 会话锁").clone().filter(|session| !session.tunnel.is_closed());
        let session = session.ok_or_else(|| Fault::new("ERR_TUNNEL_CLOSED", "没有活动 IP 会话"))?;
        let (sender, replaced) = oneshot::channel();
        *self.subscriber.lock().expect("路由订阅锁") = Some(sender);
        let mut changes = self.network.changes();
        extension.write("{\"ok\":true}\n").await?;
        let updates = async {
            loop {
                changes.borrow_and_update();
                let plan = self.plan(&session).await?;
                if !changes.has_changed().unwrap_or_default() {
                    let mut line = serde_json::to_vec(&with_ok(&plan)).expect("路由都可序列化");
                    line.push(b'\n');
                    // 两次投影之间可能长期没有变化，不能等下一次写入才能察觉停读。
                    let send = async {
                        extension.write(line).await?;
                        extension.flush().await
                    };
                    if let Some(result) = within(self.stall, send).await {
                        result?;
                    } else {
                        let fault = Fault::timed_out("路由更新未被接收");
                        extension.destroy(fault.clone());
                        return Err(fault);
                    }
                    let _ = changes.changed().await;
                }
            }
        };
        tokio::select! {
            result = updates => result,
            () = session.tunnel.closed() => Ok(()),
            _ = replaced => Ok(()),
            // 扩展在订阅连接上不发送任何内容，结束或发送都表示不再需要。
            _ = extension.read() => Ok(()),
        }
    }
}

impl OuterNames {
    /// 离线线路的查询失败和超时不阻塞其他线路；期限过后不再启动排队中的查询。
    async fn addresses(&self, names: BTreeSet<String>) -> Vec<String> {
        let signal = Abort::new();
        let mut lookups = JoinSet::new();
        for name in names {
            let resolver = self.resolver.clone();
            let pending = signal.clone();
            lookups.spawn(async move { resolver.lookup(&name, false, &pending).await });
        }
        let mut found = Vec::new();
        let deadline = Tick::now() + self.budget;
        while !lookups.is_empty() {
            let Some(result) = within(deadline.saturating_since(Tick::now()), lookups.join_next()).await else {
                signal.abort(Fault::timed_out("外层地址解析超时"));
                break;
            };
            if let Some(Ok(Ok(addresses))) = result {
                found.extend(addresses.into_iter().map(|address| ip_text(address.ip())));
            }
        }
        found
    }
}

pub fn with_ok(plan: &Plan) -> serde_json::Value {
    let mut value = json!(plan);
    value["ok"] = true.into();
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::SocketAddr, sync::mpsc};

    /// 离线的备选线路一直解析不出来，不能拖住其他线路的排除项，迟到的结果也不再采用。
    #[tokio::test]
    async fn a_name_that_never_resolves_holds_nothing_back() {
        let (release, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let resolver = Resolver::with_lookup(Duration::ZERO, move |host, _| {
            let last = match host {
                "first.test" => 7,
                "second.test" => 8,
                "missing.test" => return Err(Fault::new("ENOTFOUND", "x")),
                _ => {
                    let _ = gate.lock().unwrap().recv();
                    44
                }
            };
            Ok(vec![SocketAddr::from(([192, 0, 2, last], 0))])
        });
        let names = ["first.test", "missing.test", "second.test", "stuck.test"].map(str::to_owned).into();
        let (started, budget) = (Tick::now(), Duration::from_millis(500));
        let mut found = OuterNames { resolver, budget }.addresses(names).await;
        assert!((budget..budget * 10).contains(&started.elapsed()), "{:?}", started.elapsed());
        found.sort();
        assert_eq!(found, ["192.0.2.7", "192.0.2.8"]);
        drop(release);
    }

    #[tokio::test]
    async fn new_projections_do_not_restart_blocked_queries() {
        let (release, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let (submitted, mut seen) = tokio::sync::mpsc::unbounded_channel();
        let resolver = Resolver::with_lookup(Duration::ZERO, move |name, _| {
            submitted.send(name.to_owned()).unwrap();
            let _ = gate.lock().unwrap().recv();
            Ok(Vec::new())
        });
        let names = OuterNames { resolver, budget: Duration::from_secs(10) };
        let first = (0..4).map(|id| format!("route-{id}.test")).collect();
        tokio::select! {
            _ = names.addresses(first) => panic!("系统查询尚未结束"),
            () = async { for _ in 0..4 { seen.recv().await.unwrap(); } } => {}
        }
        tokio::time::pause();
        assert!(names.addresses(["next.test".to_owned()].into()).await.is_empty());
        drop(names);
        drop(release);
        assert_eq!(seen.recv().await, None);
    }
}
