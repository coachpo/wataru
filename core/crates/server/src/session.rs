//! 单条接入连接：TLS → AUTH → OPEN → 目标。
//!
//! 每一步完成之前不进行下一步：凭据通过且请求完整解析、目标获准之前，不解析名称也不拨号。

use crate::{
    config::Config,
    connections::{Connections, Kind},
    failures::Failures,
    tun,
};
use bytes::Bytes;
use std::{sync::Arc, time::Duration};
use tokio::net::TcpStream;
use wataru_base::{
    Abort, Fault, Result, Target,
    clock::Timer,
    config::HANDSHAKE,
    dial::Dial,
    log::log,
    resolve::Resolver,
    sock::{LINGER, check_connected, tune},
};
use wataru_tunnel::{
    Channel, Protocol, Tcp, Tunnel,
    handshake::admit,
    meter::Meter,
    packet::{DNS_FAILURE, Grant, Request, TARGET_DNS, TUN_FAILURE, udp},
    proto::{Patient, connect_status, read_target, status},
    relay::{Stall, relay},
};

pub struct Server {
    pub config: Config,
    resolver: Resolver,
    failures: Failures,
    pub(crate) connections: Connections,
}

impl Server {
    pub fn new(config: Config) -> Self {
        let resolver = Resolver::new(config.dns_ttl);
        Self::with_resolver(config, resolver)
    }

    /// 使用给定的名称解析。
    pub fn with_resolver(config: Config, resolver: Resolver) -> Self {
        Self { config, resolver, failures: Failures::default(), connections: Connections::default() }
    }

    /// 返回时连接与目标都已释放，调用方据此归还名额。`closing` 触发时，已接通的业务按中断关闭。
    pub async fn serve(&self, stream: TcpStream, peer: &str, closing: &Abort) {
        tune(&stream);
        let Config { common, token, tls, .. } = &self.config;
        let (tls, protocol) = match tls.accept(stream).await {
            Ok(accepted) => accepted,
            Err(fault) => return self.rejected("TLS", &fault, peer),
        };
        let tunnel = match admit(tls, token, common.heartbeat, HANDSHAKE).await {
            Ok(tunnel) => tunnel,
            Err(fault) => return self.rejected("AUTH", &fault, peer),
        };
        let input = Patient { source: &tunnel, idle: HANDSHAKE };
        let fault = if protocol == Protocol::Packet {
            match Request::read(&input).await {
                Ok(request) => return self.serve_packets(tunnel, request, peer, closing).await,
                Err(fault) => fault,
            }
        } else {
            match read_target(&input).await {
                Ok(target) => return self.serve_tcp(tunnel, target, peer, closing).await,
                Err(fault) => fault,
            }
        };
        self.rejected("OPEN", &fault, peer);
        tunnel.destroy(fault);
        let _ = tunnel.closed().await;
    }

    /// 没有走到目标的接入。日志按窗口聚合，记录逐条发布。
    fn rejected(&self, stage: &'static str, fault: &Fault, peer: &str) {
        self.failures.record(stage, fault, peer);
        self.connections.refused(stage, peer, None, fault);
    }

    async fn serve_tcp(&self, tunnel: Tunnel, requested: Target, peer: &str, closing: &Abort) {
        let Config { common, allow_target, .. } = &self.config;
        // 比较和拨号使用同一个配置目标，不用对端给出的等价拼写重新解析。
        let target = match allow_target {
            Some(allowed) if !requested.matches(allowed) => {
                log(format_args!("拒绝 [OPEN] {peer}: 请求目标不在允许范围内"));
                let fault = Fault::new("ERR_TARGET_DENIED", "请求目标不在允许范围内");
                self.connections.refused("OPEN", peer, Some(&requested), &fault);
                return answer(tunnel, &[status::NOT_ALLOWED], LINGER).await;
            }
            Some(allowed) => allowed,
            None => &requested,
        };
        let signal = tunnel.target_signal();
        let dial = Dial { target, timeout: common.connect, resolver: &self.resolver, avoid: None, signal: &signal };
        // 对端的 END 是合法的单向结束，只有隧道失败才取消尚未接通的目标。
        let connected = tokio::select! {
            biased;
            _ = tunnel.failed() => return drop(tunnel.closed().await),
            connected = dial.connect() => connected,
        };
        let upstream = match verified(connected) {
            Ok(stream) => stream,
            Err(fault) => {
                let code = connect_status(&fault);
                let reason = if fault.code().is_empty() { fault.to_string() } else { fault.code().to_owned() };
                let label = status::label(code).unwrap_or_default();
                log(format_args!("失败 {peer} → {target}: {target} {reason}（应答 {label}）"));
                self.connections.refused("TARGET", peer, Some(target), &fault);
                return answer(tunnel, &[code], LINGER).await;
            }
        };
        let flow = self.connections.open(Kind::Tcp, peer, Some(target), tunnel.meter());
        // RESULT 只发送一次，之后的故障只能通过关闭传播，不能再插入状态字节。
        if tunnel.push(&[status::OK][..]).is_err() {
            return drop(tunnel.closed().await);
        }
        tunnel.monitor();
        log(format_args!("隧道 {peer} → {target}"));
        let stall = Stall { limit: common.stall, tunnels: false };
        if let Err(fault) = relay(Channel::Tunnel(tunnel), Channel::Tcp(Tcp::new(upstream)), stall, closing).await {
            flow.interrupted(&fault);
            log(format_args!("中断 [出口] {peer} → {target}: {fault}"));
        }
    }

    async fn serve_packets(&self, tunnel: Tunnel, request: Request, peer: &str, closing: &Abort) {
        let Config { common, tun_helper, .. } = &self.config;
        let grant = self.config.grant();
        let refuse = async |tunnel, code| answer(tunnel, &grant.encode(code), common.connect).await;
        let (kind, enabled) = match request {
            Request::Probe => return refuse(tunnel, status::OK).await,
            Request::Udp(_) => ("udp", grant.capabilities.udp),
            Request::Ip { .. } => ("ip", grant.capabilities.ip),
        };
        if !enabled {
            return refuse(tunnel, status::COMMAND_NOT_SUPPORTED).await;
        }
        let target = if let Request::Udp(target) = &request { Some(target) } else { None };
        let signal = tunnel.target_signal();
        let mtu = if let Request::Ip { mtu } = request { mtu.min(grant.mtu) } else { grant.mtu };
        let mut timer = Timer::after(common.connect);
        let deadline = timer.deadline();
        let opening = async {
            match &request {
                Request::Udp(target) => udp::connect(target, &self.resolver, &signal, deadline).await.map(Device::Udp),
                _ => {
                    let helper = tun_helper.as_deref().expect("已确认启用");
                    signal.attempt(tun::open(helper, mtu)).await.map(|tun| Device::Tun(Box::new(tun)))
                }
            }
        };
        let expiry = async {
            timer.expired().await;
            signal.abort(Fault::timed_out("数据报出口建链超时"));
            std::future::pending().await
        };
        // 对端提前结束写侧也是放弃：数据报会话没有只收不发的用法。
        let opened = tokio::select! {
            biased;
            () = abandoned(&tunnel) => None,
            opened = opening => Some(opened),
            () = expiry => None,
        };
        let device = match opened {
            None => {
                tunnel.destroy(Fault::plain("隧道已关闭"));
                return drop(tunnel.closed().await);
            }
            Some(Ok(device)) => device,
            Some(Err(fault)) => {
                log(format_args!("失败 [{kind}] {peer}: {fault}"));
                self.connections.refused("TARGET", peer, target, &fault);
                let code = match kind {
                    "ip" => TUN_FAILURE,
                    _ if fault.is(TARGET_DNS) => DNS_FAILURE,
                    _ => connect_status(&fault),
                };
                return refuse(tunnel, code).await;
            }
        };
        if tunnel.push(Bytes::copy_from_slice(&Grant { mtu, ..grant }.encode(status::OK))).is_err() {
            return drop(tunnel.closed().await);
        }
        tunnel.monitor();
        let result = match device {
            Device::Udp(socket) => {
                let meter = Arc::new(Meter::default());
                let flow = self.connections.open(Kind::Udp, peer, target, &meter);
                let forwarding = udp::relay(tunnel, socket, common.stall, &meter);
                (closing.attempt(forwarding).await, flow)
            }
            Device::Tun(tun) => {
                let meter = Arc::new(Meter::default());
                let flow = self.connections.open(Kind::Ip, peer, None, &meter);
                (closing.attempt(tun.relay(tunnel, common.stall, &meter)).await, flow)
            }
        };
        if let (Err(fault), flow) = result {
            flow.interrupted(&fault);
            log(format_args!("中断 [{kind}] {peer}: {fault}"));
        }
    }
}

/// 拨号成功到交接之间，目标可能已经复位。
fn verified(connected: Result<TcpStream>) -> Result<TcpStream> {
    connected.and_then(|stream| check_connected(&stream).map(|()| stream))
}

enum Device {
    Udp(tokio::net::UdpSocket),
    Tun(Box<tun::Tun>),
}

/// 发送最后的应答并等待会话收尾，超过 `limit` 就直接关闭。
async fn answer(tunnel: Tunnel, reply: &[u8], limit: Duration) {
    if tunnel.push(Bytes::copy_from_slice(reply)).is_err() {
        return drop(tunnel.closed().await);
    }
    tunnel.settle(limit).await;
}

/// 隧道失败，或对端已结束写侧。
async fn abandoned(tunnel: &Tunnel) {
    tokio::select! {
        _ = tunnel.failed() => {}
        () = tunnel.ended() => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{pin::pin, sync::Mutex};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::oneshot,
        time::timeout,
    };
    use wataru_base::{config::Token, sock};
    use wataru_tls::{ClientTls, ServerTls, TlsDial, Trust};
    use wataru_tunnel::link::{Framing, Lifetime};

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../test/fixtures");

    async fn soon<T>(work: impl Future<Output = T>) -> T {
        timeout(Duration::from_secs(10), work).await.expect("等待超时")
    }

    /// 驱动已经观察到客户端取消，建链任务还没有恢复轮询。此时返回的地址既不能
    /// 进入缓存，也不能让同名请求并入已经没有等待者的解析。
    #[tokio::test]
    async fn a_closed_tunnel_retires_its_lookup_before_the_opening_task_resumes() {
        for packet in [false, true] {
            let read = |name: &str| std::fs::read(format!("{FIXTURES}/{name}")).unwrap();
            let tls = ServerTls::new(&read("tls-server.pem"), &read("tls-server-key.pem")).unwrap();
            let config = Config { udp: true, ..Config::new(Token::new([7; 32]), tls) };
            let (started, waiting) = oneshot::channel();
            let (release, gate) = oneshot::channel();
            let first = Mutex::new(Some((started, gate)));
            let resolver = Resolver::with_lookup(config.dns_ttl, move |_, _| {
                let held = first.lock().unwrap().take();
                let address = if let Some((started, gate)) = held {
                    started.send(()).unwrap();
                    gate.blocking_recv().unwrap();
                    "127.0.0.1:0"
                } else {
                    "127.0.0.2:0"
                };
                Ok(vec![address.parse().unwrap()])
            });
            let server = Server::with_resolver(config, resolver);
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = Target::new("127.0.0.1", listener.local_addr().unwrap().port());
            let (signal, direct) = (Abort::new(), Resolver::new(Duration::ZERO));
            let dial = Dial { target: &address, timeout: HANDSHAKE, resolver: &direct, avoid: None, signal: &signal };
            let tls = ClientTls::new(&Trust::from_pem(&read("tls-ca.pem")));
            let dial = TlsDial { dial, name: "localhost", tls: &tls, packet };
            let accept = async { server.config.tls.accept(listener.accept().await.unwrap().0).await.unwrap().0 };
            let (client, tls) = soon(async { tokio::join!(dial.connect(), accept) }).await;
            let mut client = client.unwrap();
            let lifetime = Lifetime { own: HANDSHAKE, peer: HANDSHAKE };
            let tunnel = Tunnel::start(tls, &[], Framing::Frames, lifetime).unwrap();
            let observer = tunnel.observer();
            let (target, closing) = (Target::new("held.test", address.port), Abort::new());
            let mut opening = pin!(async {
                if packet {
                    server.serve_packets(tunnel, Request::Udp(target), "peer", &closing).await;
                } else {
                    server.serve_tcp(tunnel, target, "peer", &closing).await;
                }
            });
            tokio::select! {
                () = &mut opening => panic!("解析还没有返回"),
                started = soon(waiting) => started.unwrap(),
            }
            client.shutdown().await.unwrap();
            soon(observer.closed()).await;
            release.send(()).unwrap();
            let next = server.resolver.lookup("held.test", !packet, &signal, None);
            let result = soon(next).await.unwrap();
            assert_eq!(result[0].to_string(), "127.0.0.2:0", "packet={packet}");
            soon(opening).await;
        }
    }

    async fn connected() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        (stream, listener.accept().await.unwrap().0)
    }

    #[tokio::test]
    async fn a_target_reset_after_connect_refuses_the_handoff() {
        let (stream, mut site) = connected().await;
        site.write_all(b"early").await.unwrap();
        sock::reset(site, false);
        // 等复位到达，但不取走内核记录的错误。
        timeout(HANDSHAKE, sock::broken(&stream)).await.unwrap();
        assert_eq!(connect_status(&verified(Ok(stream)).unwrap_err()), status::GENERAL_FAILURE);
    }

    #[tokio::test]
    async fn handoff_preserves_an_early_greeting_and_fin() {
        for greeting in [&b""[..], b"hello"] {
            let (stream, mut site) = connected().await;
            site.write_all(greeting).await.unwrap();
            site.shutdown().await.unwrap();
            timeout(HANDSHAKE, stream.readable()).await.unwrap().unwrap();
            let mut upstream = verified(Ok(stream)).unwrap();
            let mut received = Vec::new();
            timeout(HANDSHAKE, upstream.read_to_end(&mut received)).await.unwrap().unwrap();
            assert_eq!(received, greeting);
            upstream.write_all(b"reply").await.unwrap();
            let mut reply = [0; 5];
            timeout(HANDSHAKE, site.read_exact(&mut reply)).await.unwrap().unwrap();
            assert_eq!(&reply, b"reply");
        }
    }
}
