//! 入口进程：读取配置、建立选路、监听并接入。

use crate::{
    bridge,
    checks::Check,
    config::{Config, HELP},
    connection::Local,
    desktop::Desktop,
    fixed, http,
    metrics::reject,
    open::{Egress, Entry},
    socks5,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashMap, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
use tokio::net::TcpStream;
use wataru_base::{
    Fault, Result, Target,
    addr::is_loopback_host,
    clock::within,
    config::{Common, Env, HANDSHAKE, read_file},
    fault::TIMED_OUT,
    ipc::{Receiver, inherited},
    listener::{SELF, address_text, conflicts, local_host},
    log::{exit, fail, guard_panics, log, on_skipped},
    profile::{self, Capture, CaptureMode, Route, RouteKind, RoutePolicy, RouteState, RouteStatus},
    resolve::{Resolver, literal},
    service::{Signals, Slot, Slots, listen, serve, startup},
    sock::{raise_file_limit, tune},
};
use wataru_routing::{Network, Options};
use wataru_tls::BridgeIdentity;
use wataru_tunnel::{Tcp, open::Exit};

/// 角色入口。
pub fn main(args: impl IntoIterator<Item = String>) -> ! {
    raise_file_limit();
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build();
    runtime.unwrap_or_else(|error| fail(error)).block_on(run(args.into_iter().collect()))
}

/// 监管者在入口启动后发来的运行配置。
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum Setup {
    #[serde(rename_all = "camelCase")]
    Network {
        profile: Box<profile::Network>,
        states: Vec<RouteStatus>,
        rules_file: Option<PathBuf>,
        bridge_port: Option<u16>,
        bridge_identity: Option<BridgeIdentity>,
    },
}

async fn run(args: Vec<String>) -> ! {
    let enabled = |name| std::env::var_os(name).is_some_and(|value| value == "1");
    let supervised = enabled("WATARU_SUPERVISED");
    let (sender, mut receiver) = inherited().and_then(Result::ok).unzip();
    let desktop = sender.clone().filter(|_| supervised && enabled("WATARU_DESKTOP")).map(Desktop::new);
    let managed = desktop.is_some() && enabled("WATARU_NETWORK");
    let config = match Config::load(args, &Env::process(), managed) {
        Ok(Some(config)) => config,
        Ok(None) => {
            print!("{HELP}");
            exit(0);
        }
        Err(fault) => give_up(desktop.as_deref(), fault).await,
    };
    guard_panics();
    if let Some(desktop) = desktop.clone() {
        on_skipped(move |count| desktop.logs_skipped(count));
    }
    let setup = if managed {
        // 监管者在交出配置之前断开，说明启动已被撤销。
        let Some(setup) = receiver.as_mut().expect("由监管者启动").recv().await else { exit(1) };
        Some(setup)
    } else {
        None
    };
    let starting = start(config, setup, desktop.as_ref());
    let Some(started) = startup(supervised, receiver.as_mut(), starting).await else { exit(0) };
    let Started { entry, listening, network, signals } = match started {
        Ok(started) => started,
        Err(fault) => give_up(desktop.as_deref(), fault).await,
    };
    if let Some(sender) = &sender {
        sender.send(&listening.announcement(&entry.common.host));
    }
    let reachable = local_address(listening.address);
    let messages = {
        let (desktop, fixed) = (desktop.clone(), entry.target.is_some());
        receiver.map(|receiver| async move {
            match desktop {
                Some(desktop) => desktop.listen(receiver, network, reachable, fixed).await,
                None => ignore(receiver).await,
            }
        })
    };
    let parent = messages.map(tokio::spawn).filter(|_| supervised);
    let slots = Slots::new(entry.common.max_connections);
    let dropped = |count| {
        if let Some(desktop) = &desktop {
            desktop.dropped(count);
        }
    };
    let accept = |stream: TcpStream, peer: SocketAddr, slot| {
        let check = desktop.as_ref().and_then(|desktop| desktop.checks.claim(peer, stream.local_addr().ok()?));
        tokio::spawn(handle(entry.clone(), stream, peer, check, slot));
    };
    let reason = tokio::select! {
        never = serve(&listening, &slots, dropped, accept) => match never {},
        reason = signals.stop_requested(parent.map(|parent| async { drop(parent.await) })) => reason,
    };
    log(format_args!("收到 {reason}，正在关闭…"));
    exit(0)
}

async fn give_up(desktop: Option<&Desktop>, fault: Fault) -> ! {
    if let Some(desktop) = desktop {
        desktop.startup_failed(&fault).await;
    }
    fail(fault)
}

async fn ignore(mut receiver: Receiver) {
    while receiver.recv::<Value>().await.is_some() {}
}

struct Started {
    entry: Arc<Entry>,
    listening: wataru_base::service::Listening,
    network: Option<Arc<Network>>,
    signals: Signals,
}

async fn start(config: Config, setup: Option<Setup>, desktop: Option<&Arc<Desktop>>) -> Result<Started> {
    let Config { common, server, server_text, target, policy_file, identity } = config;
    let mut bridging = None;
    let network = if let Some(Setup::Network { profile, states, rules_file, bridge_port, bridge_identity }) = setup {
        bridging = bridge_identity.map(|identity| (bridge_port.unwrap_or_default(), identity));
        let desktop = desktop.expect("由监管者启动").clone();
        let notify = move |route: &str, port| {
            desktop.send(&json!({"type": "connected", "routeID": route, "dialPort": port}));
        };
        let options = Options { common: common.clone(), identity: None, rules_file, notify: Some(Box::new(notify)) };
        Some(Network::new(*profile, states, options)?)
    } else if let Some(file) = policy_file {
        let server = server.as_ref().expect("未受管时必有拨号地址");
        let (profile, states) = manual_network(&read_file(&file)?, server, target.is_some())?;
        let options =
            Options { common: common.clone(), identity: Some(identity.clone()), rules_file: None, notify: None };
        Some(Network::new(profile, states, options)?)
    } else {
        None
    };
    if let (Some((port, identity)), Some(network), Some(desktop)) = (bridging, &network, desktop) {
        let bridge = bridge::start(&common, network.clone(), desktop.clone(), port, &identity).await?;
        desktop.send(&json!({"type": "bridge", "bridge": bridge}));
    }

    let listening = listen(&common.host, common.port).await?;
    let own = Target::new(address_text(&listening.address), listening.address.port());
    // 动态端口每次启动都可能不同，监听成功后才能检查是否指回自己。
    if let Some(network) = &network {
        network.bind(own.clone())?;
    }
    if let Some(server) = &server
        && (desktop.is_some() || target.is_some())
        && conflicts(&own, server)
    {
        return Err(Fault::new(SELF, "转发地址指向本地监听端口"));
    }
    let signals = Signals::watch();
    describe(&common, target.as_ref(), network.is_none().then_some(server_text.as_str()), own.port);
    let egress = match (&network, server) {
        (None, Some(server)) => {
            let avoid = (server.port == own.port).then_some(own);
            let resolver = Resolver::new(Duration::ZERO);
            Egress::Exit(Box::new(Exit {
                server,
                identity,
                resolver,
                avoid,
                connect: common.connect,
                heartbeat: common.heartbeat,
                stall: common.stall,
            }))
        }
        (Some(network), _) => Egress::Network(network.clone()),
        (None, None) => unreachable!("未受管时必有拨号地址"),
    };
    let metrics = desktop.map(|desktop| desktop.metrics.clone());
    let entry = Arc::new(Entry { common, egress, target, metrics });
    Ok(Started { entry, listening, network, signals })
}

/// 命令行指定分流规则时，等价于只有一条已锁定 TCP 线路的配置。
fn manual_network(policy: &[u8], server: &Target, fixed: bool) -> Result<(profile::Network, Vec<RouteStatus>)> {
    let policy = serde_json::from_slice(policy).map_err(|error| Fault::plain(error.to_string()))?;
    let (id, endpoint_id) = ("tcp".to_owned(), "exit".to_owned());
    let (dial_host, dial_port) = (Some(server.host.clone()), Some(server.port));
    let status = RouteStatus {
        id: id.clone(),
        endpoint_id: endpoint_id.clone(),
        kind: RouteKind::Tcp,
        component_generation: 1,
        state: RouteState::Ready,
        dial_host: dial_host.clone(),
        dial_port,
        code: None,
        retry_at: None,
        path: None,
        access: None,
        uu: None,
        outside: Vec::new(),
    };
    let route = Route {
        id: id.clone(),
        endpoint_id: endpoint_id.clone(),
        kind: RouteKind::Tcp,
        server_name: None,
        ca_file: None,
        token_file: None,
        dial_host,
        dial_port,
        uu: None,
        cloudflare: None,
    };
    let network = profile::Network {
        routes: vec![route],
        endpoint_id,
        selected_route_id: id,
        route_policy: RoutePolicy::Locked,
        route_policies: HashMap::new(),
        policy,
        capture: Capture { mode: CaptureMode::Manual, mtu: None, dns_proxy: false },
        dns_servers: None,
        bypass: None,
        fixed,
        network_id: None,
    };
    Ok((network, vec![status]))
}

/// `server` 为空表示按配置选路。
fn describe(common: &Common, target: Option<&Target>, server: Option<&str>, port: u16) {
    let mode = if target.is_some() { "固定 TCP 映射" } else { "本地代理（SOCKS5/HTTP）" };
    let egress = server.map_or_else(|| "按配置选路".to_owned(), |server| format!("加密隧道 {server}"));
    let target = target.map(|target| format!(" → {target}")).unwrap_or_default();
    let limit = if common.max_connections == 0 { "不限".to_owned() } else { common.max_connections.to_string() };
    log(format_args!("{mode}已监听 {}:{port} → {egress}{target}（连接上限 {limit}）", common.host));
    let [connect, heartbeat, stall] = [common.connect, common.heartbeat, common.stall].map(|limit| limit.as_millis());
    log(format_args!("传输: TLS 1.3 / wataru/tcp-1；建链 {connect}ms，存活 {heartbeat}ms，无进展 {stall}ms"));
    if !is_loopback_host(&common.host) {
        log(format_args!("注意: {mode}监听非回环地址，且未启用认证，请确认可信网络。"));
    }
}

/// 链路检查应当连接的地址，通配监听换成同族回环。链路本地地址要保留接口编号，否则无法连接。
fn local_address(address: SocketAddr) -> SocketAddr {
    let mut local = literal(&local_host(&address_text(&address))).unwrap_or(address);
    local.set_port(address.port());
    local
}

async fn handle(entry: Arc<Entry>, stream: TcpStream, peer: SocketAddr, check: Option<Arc<Check>>, slot: Slot) {
    tune(&stream);
    let peer = format!("{}:{}", address_text(&peer), peer.port());
    // 名额随本地连接归还，不等隧道收尾：应用已正常关闭时，它的下一条连接不应被拒绝。
    let local = Local { tcp: Tcp::new(stream).holding(slot), peer, check: check.clone() };
    let session = Box::pin(dispatch(entry, local));
    match &check {
        Some(check) => check.supervise(session).await,
        None => session.await,
    }
}

async fn dispatch(entry: Arc<Entry>, local: Local) {
    if let Some(target) = &entry.target {
        return fixed::serve(&entry, local, target).await;
    }
    // 两种代理共用一个端口，由首字节区分。
    match within(HANDSHAKE, local.tcp.first()).await {
        Some(Ok(Some(socks5::VERSION))) => socks5::serve(&entry, local).await,
        Some(Ok(Some(_))) => http::serve(entry, local).await,
        // 只连接不发数据的探测。
        Some(_) => {}
        None => {
            log(format_args!("拒绝 {}: 握手超时（{}ms）", local.peer, HANDSHAKE.as_millis()));
            reject(entry.metrics.as_ref(), local.check.as_ref(), None, TIMED_OUT);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_connect_to_an_address_of_the_same_family() {
        for (listening, reachable) in [
            ("127.0.0.1:57724", "127.0.0.1:57724"),
            ("0.0.0.0:57724", "127.0.0.1:57724"),
            ("[::]:57724", "[::1]:57724"),
            // 没有接口编号就无法连接链路本地地址。
            ("[fe80::1%7]:57724", "[fe80::1%7]:57724"),
        ] {
            assert_eq!(local_address(listening.parse().unwrap()), reachable.parse().unwrap());
        }
    }
}
