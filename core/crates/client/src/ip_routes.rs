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
use tokio::{
    sync::{oneshot, watch},
    task::JoinSet,
};
use wataru_base::{
    Abort, Fault, Result,
    abort::AbortOnDrop,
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
    active: Mutex<Option<Active>>,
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
    local: Observer,
}

struct Active {
    session: Session,
    /// 替换会话或发送端即通知上一个订阅结束。
    subscriber: Option<oneshot::Sender<()>>,
}

impl Session {
    fn active(&self) -> bool {
        self.tunnel.packet_active() && self.local.packet_active()
    }
}

/// 只在接管前使用。出口开始排空时即放弃采样、投影或尚未发完的确认，不能等 TLS 关闭。
pub async fn while_active<T>(tunnel: &Tunnel, work: impl Future<Output = Result<T>>) -> Result<T> {
    let observer = tunnel.observer();
    tokio::select! {
        biased;
        () = observer.packet_stopped() => Err(tunnel.failure().unwrap_or_else(closed)),
        result = work => result,
    }
}

fn closed() -> Fault {
    Fault::new("ERR_TUNNEL_CLOSED", "没有活动 IP 会话")
}

impl IpRoutes {
    pub fn new(network: Arc<Network>, desktop: Arc<Desktop>, connect: Duration, stall: Duration) -> Arc<Self> {
        // 离线的备选线路可能一直解析不出来，只能占用建链预算的一部分。
        let names = OuterNames { resolver: Resolver::new(Duration::ZERO), budget: connect / 2 };
        Arc::new(Self { network, desktop, names, stall, active: Mutex::default() })
    }

    /// 传输连接已经建立、路由尚未安装，此时核对一次真实外层地址。
    pub async fn prepare(&self, tunnel: &Tunnel, mtu: u16) -> Result<Plan> {
        let prepare = async {
            self.desktop.refresh_outside(tunnel).await?;
            self.plan(tunnel.peer().ip(), mtu, &mut self.network.changes()).await
        };
        while_active(tunnel, prepare).await
    }

    /// 仅在扩展的首份确认已完整写出后开放订阅。
    pub fn activate(&self, tunnel: &Tunnel, extension: &Tunnel, mtu: u16) {
        let session = Session { peer: tunnel.peer().ip(), mtu, tunnel: tunnel.observer(), local: extension.observer() };
        let mut active = self.active.lock().expect("IP 会话锁");
        if session.active() {
            *active = Some(Active { session, subscriber: None });
        }
    }

    /// 首份投影和订阅更新都不能交付解析期间失效的快照。换代立即重算，但不续期。
    async fn plan(&self, peer: IpAddr, mtu: u16, changes: &mut watch::Receiver<u64>) -> Result<Plan> {
        let deadline = Tick::now() + self.names.budget;
        loop {
            changes.borrow_and_update();
            tokio::select! {
                biased;
                _ = changes.changed() => {}
                plan = self.project(peer, mtu, deadline) => {
                    if !changes.has_changed().unwrap_or_default() {
                        return plan;
                    }
                }
            }
            if Tick::now() >= deadline {
                return Err(Fault::timed_out("路由投影持续变化"));
            }
        }
    }

    async fn project(&self, peer: IpAddr, mtu: u16, deadline: Tick) -> Result<Plan> {
        let profile = self.network.profile();
        let mut outside: BTreeSet<String> = profile.bypass.iter().flatten().cloned().collect();
        outside.insert(ip_text(peer.to_canonical()));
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
        outside.extend(self.names.addresses(names, deadline).await);
        let projection = self.network.routes(&outside.into_iter().collect::<Vec<_>>())?;
        if !projection.unsupported.is_empty() {
            return Err(Fault::new("ERR_POLICY", "当前策略无法投影为 IP 路由"));
        }
        Ok(Plan {
            mtu,
            included_routes: projection.included,
            excluded_routes: projection.excluded,
            dns_servers: self.network.resolvers().to_vec(),
        })
    }

    /// 持续推送路由更新，直到会话、订阅或扩展的连接结束。来不及推送的中间结果合并为最新一份。
    pub async fn watch(&self, extension: &Tunnel) -> Result<()> {
        let (sender, replaced) = oneshot::channel();
        let session = {
            let mut active = self.active.lock().expect("IP 会话锁");
            let active = active.as_mut().filter(|active| active.session.active()).ok_or_else(closed)?;
            active.subscriber = Some(sender);
            active.session.clone()
        };
        let updates = async {
            let mut changes = self.network.changes();
            extension.write("{\"ok\":true}\n").await?;
            loop {
                let plan = self.plan(session.peer, session.mtu, &mut changes).await?;
                let mut line = serde_json::to_vec(&with_ok(&plan)).expect("路由都可序列化");
                line.push(b'\n');
                if !session.active() {
                    return Ok(());
                }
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
        };
        let subscription = async {
            tokio::select! {
                biased;
                () = session.tunnel.packet_stopped() => {}
                () = session.local.packet_stopped() => {}
                result = updates => result?,
            }
            // 扩展看到订阅断开就会撤销数据通道。END 只停止投影，已有订阅要等本机
            // 数据通道排空；期限与故障收尾由报文转发统一负责。
            session.local.closed().await;
            Ok(())
        };
        tokio::select! {
            biased;
            _ = replaced => Ok(()),
            // 扩展在订阅连接上不发送任何内容，结束或发送都表示不再需要。
            _ = extension.read() => Ok(()),
            result = subscription => result,
        }
    }
}

impl OuterNames {
    /// 离线线路的查询失败和超时不阻塞其他线路；期限过后不再启动排队中的查询。
    async fn addresses(&self, names: BTreeSet<String>, deadline: Tick) -> Vec<String> {
        if names.is_empty() || Tick::now() >= deadline {
            return Vec::new();
        }
        let signal = Abort::new();
        let mut lookups = JoinSet::new();
        let cancel = AbortOnDrop::new(signal.clone(), Fault::aborted("外层地址解析已撤销"));
        for name in names {
            let resolver = self.resolver.clone();
            let pending = signal.clone();
            lookups.spawn(async move { resolver.lookup(&name, false, &pending, Some(deadline)).await });
        }
        let mut found = Vec::new();
        while !lookups.is_empty() {
            let Some(result) = within(deadline.saturating_since(Tick::now()), lookups.join_next()).await else {
                signal.abort(Fault::timed_out("外层地址解析超时"));
                break;
            };
            if let Some(Ok(Ok(addresses))) = result {
                found.extend(addresses.into_iter().map(|address| ip_text(address.ip())));
            }
        }
        cancel.release();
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
    use crate::bridge::support::{against_raw, channel};
    use serde_json::Value;
    use std::{net::SocketAddr, sync::mpsc};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use wataru_base::{
        Target,
        config::{Common, Token},
        dial::Dial,
        ipc,
        profile::RouteStatus,
    };
    use wataru_routing::Options;
    use wataru_tls::{ClientTls, Protocol, ServerTls, TlsDial, TlsStream, Trust};
    use wataru_tunnel::{
        frame::END_FRAME,
        link::{Framing, Lifetime},
        open::Identity,
    };

    const LIMIT: Duration = Duration::from_secs(30);

    fn status(outside: &[&str]) -> RouteStatus {
        serde_json::from_value(json!({
            "id": "tcp", "endpointID": "exit", "kind": "tcp", "componentGeneration": 1,
            "state": "ready", "outside": outside,
        }))
        .unwrap()
    }

    /// 真实回环 TLS 与监管通道；由测试决定外层采样和查询何时返回。
    async fn pending(resolver: Resolver) -> (Arc<IpRoutes>, Tunnel, TlsStream, ipc::Sender, ipc::Receiver) {
        let host = "127.0.0.1";
        let listener = tokio::net::TcpListener::bind((host, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = ServerTls::new(
            include_bytes!("../../../test/fixtures/tls-server.pem"),
            include_bytes!("../../../test/fixtures/tls-server-key.pem"),
        )
        .unwrap();
        let tls = ClientTls::new(&Trust::from_pem(include_bytes!("../../../test/fixtures/tls-ca.pem")));
        let dial = Dial {
            target: &Target::new(host, address.port()),
            resolver: &Resolver::new(Duration::ZERO),
            timeout: LIMIT,
            avoid: None,
            signal: &Abort::new(),
        };
        let connecting = TlsDial { dial, name: "localhost", tls: &tls, packet: true };
        let accepting = async { server.accept(listener.accept().await.unwrap().0).await.unwrap().0 };
        let (client, peer) = tokio::join!(connecting.connect(), accepting);
        let lifetime = Lifetime { own: LIMIT, peer: LIMIT };
        let tunnel = Tunnel::start(client.unwrap(), &[], Framing::Frames, lifetime).unwrap();
        let profile = json!({
            "routes": [{"id": "tcp", "endpointID": "exit", "kind": "tcp", "dialHost": host, "dialPort": address.port()}],
            "endpointID": "exit", "selectedRouteID": "tcp", "routePolicy": "locked",
            "policy": {"mode": "proxy"}, "capture": {"mode": "tun"},
        });
        let common =
            Common { host: host.into(), port: 0, connect: LIMIT, heartbeat: LIMIT, stall: LIMIT, max_connections: 0 };
        let identity = Identity { name: "localhost".into(), tls, token: Token::new([1; 32]) };
        let options = Options { common, identity: Some(identity), rules_file: None, notify: None };
        let network = Network::new(serde_json::from_value(profile).unwrap(), Vec::new(), options).unwrap();
        let ((reply, requests), fd) = ipc::pair().unwrap();
        let (sender, messages) = ipc::adopt(fd).unwrap();
        let desktop = Desktop::new(sender);
        tokio::spawn(desktop.clone().listen(messages, Some(network.clone()), address, false));
        let mut routes = IpRoutes::new(network, desktop, LIMIT, LIMIT);
        Arc::get_mut(&mut routes).unwrap().names.resolver = resolver;
        (routes, tunnel, peer, reply, requests)
    }

    async fn session(resolver: Resolver) -> (Arc<IpRoutes>, Tunnel, TlsStream) {
        let (routes, tunnel, peer, reply, mut requests) = pending(resolver).await;
        let address = tunnel.peer();
        tokio::spawn(async move {
            let request = requests.recv::<Value>().await.unwrap();
            assert_eq!(request["peer"], json!(address));
            let states = [status(&["192.0.2.1", "outer.test"])];
            reply.send(&json!({"type": "outside", "id": request["id"], "states": states}));
        });
        (routes, tunnel, peer)
    }

    #[tokio::test]
    async fn ip_end_invalidates_outside_before_activation_is_polled_again() {
        let (routes, tunnel, mut peer, reply, mut requests) = pending(Resolver::new(Duration::ZERO)).await;
        let activation = routes.prepare(&tunnel, 1280);
        tokio::pin!(activation);
        let request = tokio::select! {
            _ = &mut activation => panic!("尚未收到采样"),
            request = requests.recv::<Value>() => request.unwrap(),
        };
        let before = routes.network.outside();
        peer.write_all(&END_FRAME).await.unwrap();
        peer.flush().await.unwrap();
        within(LIMIT, tunnel.ended()).await.unwrap();
        let states = [status(&["192.0.2.1"])];
        reply.send(&json!({"type": "outside", "id": request["id"], "states": states}));
        reply.send(&json!({"type": "sample", "id": "barrier"}));
        assert_eq!(requests.recv::<Value>().await.unwrap()["id"], "barrier");
        assert_eq!(routes.network.outside(), before, "已结束会话的采样仍被采用");
        assert_eq!(activation.await.err().unwrap().code(), "ERR_TUNNEL_CLOSED");
    }

    #[tokio::test]
    async fn ip_end_beats_a_ready_projection_during_lookup() {
        let (started, mut queries) = tokio::sync::mpsc::unbounded_channel();
        let (release, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let resolver = Resolver::with_lookup(Duration::ZERO, move |_, _| {
            let _ = started.send(());
            let _ = gate.lock().unwrap().recv();
            Ok(Vec::new())
        });
        let (routes, tunnel, mut peer) = session(resolver).await;
        let activation = routes.prepare(&tunnel, 1280);
        tokio::pin!(activation);
        tokio::select! {
            _ = &mut activation => panic!("外层地址尚未确认"),
            signal = queries.recv() => signal.unwrap(),
        }
        peer.write_all(&END_FRAME).await.unwrap();
        peer.flush().await.unwrap();
        within(LIMIT, tunnel.ended()).await.unwrap();
        // 下次轮询同时看到 END 和一份不需要解析的更新，旧查询仍未返回。
        routes.network.update(vec![status(&["192.0.2.9"])]);
        let result = within(Duration::ZERO, activation).await.expect("仍在等待外层地址");
        assert_eq!(result.err().expect("向已结束的会话交付了路由").code(), "ERR_TUNNEL_CLOSED");
        drop(release);
    }

    async fn bridge_channel() -> (Tunnel, TlsStream) {
        let (provider, tls) = channel(Protocol::Bridge).await;
        let extension = Tunnel::start(tls, &[], Framing::Raw, Lifetime { own: LIMIT, peer: LIMIT }).unwrap();
        (extension, provider)
    }

    #[tokio::test]
    async fn ip_end_stops_projections_and_new_subscriptions_before_tls_close() {
        for remote in [true, false] {
            let resolver = Resolver::with_lookup(Duration::ZERO, |_, _| Ok(Vec::new()));
            let (routes, tunnel, mut peer) = session(resolver).await;
            let plan = routes.prepare(&tunnel, 1280).await.unwrap();
            let (local, mut data) = bridge_channel().await;
            routes.activate(&tunnel, &local, plan.mtu);
            let (extension, provider) = bridge_channel().await;
            let mut reader = BufReader::new(provider);
            let mut subscription = std::pin::pin!(routes.watch(&extension));
            let initial = async {
                for expected in [json!({"ok": true}), with_ok(&plan)] {
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), expected);
                }
            };
            tokio::select! {
                _ = &mut subscription => panic!("未收到首份路由"),
                result = within(LIMIT, initial) => result.unwrap(),
            }
            if remote {
                peer.write_all(&END_FRAME).await.unwrap();
                peer.flush().await.unwrap();
                within(LIMIT, tunnel.ended()).await.unwrap();
            } else {
                tunnel.finish();
            }
            assert!(!tunnel.observer().is_closed());
            routes.network.update(vec![status(&["192.0.2.9"])]);
            assert!(within(Duration::ZERO, &mut subscription).await.is_none(), "本机排空前已断开订阅");
            let refused = within(Duration::ZERO, routes.watch(&extension)).await.expect("排空期间仍允许订阅");
            assert_eq!(refused.unwrap_err().code(), "ERR_TUNNEL_CLOSED");
            local.finish();
            data.shutdown().await.unwrap();
            within(LIMIT, local.closed()).await.unwrap().unwrap();
            assert!(!tunnel.observer().is_closed());
            within(Duration::ZERO, subscription).await.expect("本机排空后仍在订阅").unwrap();
            extension.finish();
            let mut updates = Vec::new();
            within(LIMIT, reader.read_to_end(&mut updates)).await.unwrap().unwrap();
            assert!(updates.is_empty(), "排空期间仍交付了路由: {updates:?}");
        }
    }

    #[tokio::test]
    async fn a_replaced_or_abandoned_subscription_does_not_wait_for_ip_drain() {
        for replace in [true, false] {
            let (routes, tunnel, _peer, _, _) = pending(Resolver::new(Duration::ZERO)).await;
            let (local, _data) = bridge_channel().await;
            routes.activate(&tunnel, &local, 1280);
            let (extension, mut provider) = bridge_channel().await;
            let mut subscription = std::pin::pin!(routes.watch(&extension));
            assert!(within(Duration::ZERO, &mut subscription).await.is_none());
            tunnel.finish();
            assert!(within(Duration::ZERO, &mut subscription).await.is_none());
            if replace {
                let (next, _peer) = against_raw(Protocol::Packet, LIMIT).await;
                let (next_local, _data) = bridge_channel().await;
                routes.activate(&next, &next_local, 1280);
            } else {
                provider.shutdown().await.unwrap();
                within(LIMIT, extension.ended()).await.unwrap();
            }
            assert!(!local.observer().is_closed());
            within(Duration::ZERO, subscription).await.expect("订阅撤销仍在等待 IP 排空").unwrap();
        }
    }

    #[tokio::test]
    async fn activation_discards_a_network_snapshot_superseded_during_lookup() {
        let (started, mut queries) = tokio::sync::mpsc::unbounded_channel();
        let (release, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let resolver = Resolver::with_lookup(Duration::ZERO, move |_, _| {
            let gate = gate.lock().unwrap();
            let _ = started.send(());
            let last = if gate.recv().is_ok() { 2 } else { 4 };
            Ok(vec![SocketAddr::from(([192, 0, 2, last], 0))])
        });
        let (routes, tunnel, _peer) = session(resolver).await;
        let activation = routes.prepare(&tunnel, 1280);
        tokio::pin!(activation);
        tokio::select! {
            _ = &mut activation => panic!("外层地址尚未确认"),
            signal = queries.recv() => signal.unwrap(),
        }
        routes.network.network_changed(None);
        release.send(()).unwrap();
        drop(release);
        let plan = activation.await.unwrap();
        assert!(plan.excluded_routes.contains(&"192.0.2.1/32".to_owned()));
        assert!(!plan.excluded_routes.contains(&"192.0.2.2/32".to_owned()));
        assert!(plan.excluded_routes.contains(&"192.0.2.4/32".to_owned()));
    }

    #[tokio::test]
    async fn updating_during_activation_does_not_restart_the_lookup_budget() {
        let (started, mut queries) = tokio::sync::mpsc::unbounded_channel();
        let (release, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let resolver = Resolver::with_lookup(Duration::ZERO, move |_, _| {
            let _ = started.send(());
            let _ = gate.lock().unwrap().recv();
            Ok(Vec::new())
        });
        let (routes, tunnel, _peer) = session(resolver).await;
        let activation = routes.prepare(&tunnel, 1280);
        tokio::pin!(activation);
        tokio::select! {
            _ = &mut activation => panic!("外层地址尚未确认"),
            signal = queries.recv() => signal.unwrap(),
        }
        tokio::time::pause();
        let began = Tick::now();
        tokio::time::advance(LIMIT / 3).await;
        routes.network.update(vec![status(&["192.0.2.8", "another.test"])]);
        let plan = activation.await.unwrap();
        assert!(!plan.excluded_routes.contains(&"192.0.2.1/32".to_owned()));
        assert!(plan.excluded_routes.contains(&"192.0.2.8/32".to_owned()));
        assert!(began.elapsed() <= LIMIT / 2 + Duration::from_millis(1), "{:?}", began.elapsed());
        drop(release);
    }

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
        let mut found = OuterNames { resolver, budget }.addresses(names, started + budget).await;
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
            _ = names.addresses(first, Tick::now() + names.budget) => panic!("系统查询尚未结束"),
            () = async { for _ in 0..4 { seen.recv().await.unwrap(); } } => {}
        }
        tokio::time::pause();
        assert!(names.addresses(["next.test".to_owned()].into(), Tick::now() + names.budget).await.is_empty());
        drop(names);
        drop(release);
        assert_eq!(seen.recv().await, None);
    }
}
