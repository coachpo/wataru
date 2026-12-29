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
    Abort, Fault, Target,
    clock::sleep,
    config::HANDSHAKE,
    dial::Dial,
    log::log,
    resolve::Resolver,
    sock::{LINGER, tune},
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
        let signal = Abort::new();
        let dial = Dial { target, timeout: common.connect, resolver: &self.resolver, avoid: None, signal: &signal };
        // 对端的 END 是合法的单向结束，只有隧道失败才取消尚未接通的目标。
        let connected = tokio::select! {
            biased;
            _ = tunnel.failed() => return drop(tunnel.closed().await),
            connected = dial.connect() => connected,
        };
        let upstream = match connected {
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
        let signal = Abort::new();
        let mtu = if let Request::Ip { mtu } = request { mtu.min(grant.mtu) } else { grant.mtu };
        let opening = async {
            match &request {
                Request::Udp(target) => udp::connect(target, &self.resolver, &signal).await.map(Device::Udp),
                _ => {
                    let helper = tun_helper.as_deref().expect("已确认启用");
                    signal.attempt(tun::open(helper, mtu)).await.map(|tun| Device::Tun(Box::new(tun)))
                }
            }
        };
        let expiry = async {
            sleep(common.connect).await;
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

enum Device {
    Udp(tokio::net::UdpSocket),
    Tun(Box<tun::Tun>),
}

/// 发送最后的应答并等待会话收尾，超过 `limit` 就直接关闭。
async fn answer(tunnel: Tunnel, reply: &[u8], limit: Duration) {
    if tunnel.push(Bytes::copy_from_slice(reply)).is_ok() {
        tunnel.settle(limit).await;
    }
}

/// 隧道失败，或对端已结束写侧。
async fn abandoned(tunnel: &Tunnel) {
    tokio::select! {
        _ = tunnel.failed() => {}
        () = tunnel.ended() => {}
    }
}
