//! 系统扩展与内核之间的本机桥。
//!
//! 端口在入口换代之间可能被其他进程占用，扩展先核对同代证书才出示令牌，内核核对令牌之后才读取
//! 请求。每条连接只承载一个请求：一条 TCP 流、一个 UDP 或 IP 会话、一次 DNS 查询、一份路由订阅，
//! 或一次连通检查。

use crate::{
    desktop::Desktop,
    ip_routes::{IpRoutes, with_ok},
    metrics::{Addresses, Flow, Protocol, Trace},
    open::{Egress, Entry, Opened, Origin, before_departure, open},
};
use aws_lc_rs::constant_time::verify_slices_are_equal;
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::BytesMut;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{io::ErrorKind, pin::pin, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
};
use wataru_base::{
    Abort, Fault, Result, Target,
    addr::is_ip,
    clock::{sleep, within},
    config::{Common, HANDSHAKE},
    log::log,
    profile::CaptureMode,
    service::{Slot, Slots, listen, serve},
    sock::LINGER,
};
use wataru_dns::{Context, Transport};
use wataru_policy::address::{format_ip, parse_ip};
use wataru_routing::{Datagrams, Destination, Network, Path, Watch};
use wataru_tls::{BridgeIdentity, ServerTls, TlsStream, finish};
use wataru_tunnel::{
    Channel, Tunnel,
    link::{Framing, Lifetime},
    meter::Meter,
    packet::{self, Request, udp},
    relay::{Stall, relay},
};

/// 请求上限，容得下一条 65535 字节 DNS 报文的 base64、元数据与认证字段。
const MAX_HELLO: usize = 128 * 1024;
const TOKEN_LENGTH: usize = 32;
const ACCEPTED: &str = "{\"ok\":true}\n";
const ADMITTED: u8 = 0;
const REFUSED: u8 = 1;

fn failure(message: &'static str) -> Fault {
    Fault::new("ERR_BRIDGE", message)
}

#[derive(Deserialize)]
struct Hello {
    kind: String,
    host: Option<Value>,
    port: Option<Value>,
    domain: Option<String>,
    app: Option<String>,
    query: Option<String>,
    protocol: Option<String>,
}

struct Bridge {
    entry: Entry,
    network: Arc<Network>,
    routes: Arc<IpRoutes>,
    tls: ServerTls,
    token: Vec<u8>,
}

/// 启动本机桥，返回交给系统扩展的连接信息。`port` 为 0 时由系统分配。
pub async fn start(
    common: &Common,
    network: Arc<Network>,
    desktop: Arc<Desktop>,
    port: u16,
    identity: &BridgeIdentity,
) -> Result<Value> {
    let token = STANDARD.decode(&identity.token).ok().filter(|token| token.len() == TOKEN_LENGTH);
    let routes = IpRoutes::new(network.clone(), desktop.clone(), common.connect, common.stall);
    let entry = Entry {
        common: common.clone(),
        egress: Egress::Network(network.clone()),
        target: None,
        metrics: Some(desktop.metrics.clone()),
    };
    let bridge = Arc::new(Bridge {
        entry,
        network,
        routes,
        tls: ServerTls::bridge(identity)?,
        token: token.ok_or_else(|| failure("本机桥令牌格式错误"))?,
    });
    let listening = listen("127.0.0.1", port).await?;
    let port = listening.address.port();
    // 同开独立 DNS 代理时，常驻的 IP 会话和路由订阅都不能占用 DNS 查询名额。
    let capture = &bridge.network.profile().capture;
    let limit = match common.max_connections {
        0 => 0,
        max if capture.mode == CaptureMode::Tun && capture.dns_proxy => max + 2,
        max => max + 1,
    };
    tokio::spawn(async move {
        let slots = Slots::new(limit);
        let accept = |stream, _, slot| {
            let bridge = bridge.clone();
            tokio::spawn(async move { Box::pin(bridge.serve(stream, slot)).await });
        };
        match serve(&listening, &slots, |_| {}, accept).await {}
    });
    Ok(json!({"bridgePort": port, "token": identity.token, "certificate": identity.certificate}))
}

impl Bridge {
    async fn serve(&self, stream: TcpStream, slot: Slot) {
        let Ok((mut tls, _)) = self.tls.accept(stream).await else { return };
        let mut token = BytesMut::new();
        while token.len() < TOKEN_LENGTH {
            // 没有出示完整令牌的对端得不到任何应答。
            if receive(&mut tls, &mut token).await.is_err() {
                return;
            }
        }
        // 令牌不符，或同时发来了尚未获准的请求：对端不是同代的扩展。
        if verify_slices_are_equal(&token, &self.token).is_err() {
            return finish(tls, &[REFUSED]).await;
        }
        match self.request(&mut tls).await {
            Ok(hello) => self.dispatch(tls, hello, slot).await,
            Err(fault) => refuse(tls, &fault).await,
        }
    }

    /// 确认令牌之后才接收请求和目标信息，请求之后不接受任何提前发送的数据。
    async fn request(&self, tls: &mut TlsStream) -> Result<Hello> {
        tls.write_all(&[ADMITTED]).await?;
        tls.flush().await?;
        let mut input = BytesMut::new();
        let end = loop {
            let end = input.iter().position(|byte| *byte == b'\n');
            if end.unwrap_or(input.len()) >= MAX_HELLO {
                return Err(failure("扩展请求过长"));
            }
            match end {
                Some(end) => break end,
                None => receive(tls, &mut input).await?,
            }
        };
        if end + 1 != input.len() {
            return Err(failure("扩展不能在接管确认前发送数据"));
        }
        serde_json::from_slice(&input).map_err(|_| failure("扩展请求格式错误"))
    }

    async fn dispatch(&self, tls: TlsStream, hello: Hello, slot: Slot) {
        let capture = &self.network.profile().capture;
        match (hello.kind.as_str(), capture.mode) {
            ("probe", _) => reply(tls, &json!({"ok": true})).await,
            ("routes", CaptureMode::Tun) => self.watch_routes(tls).await,
            ("dns", _) if capture.dns_proxy => self.resolve(tls, &hello).await,
            ("tcp" | "udp", CaptureMode::Transparent) => match destination(&hello) {
                Err(fault) => refuse(tls, &fault).await,
                Ok(target) if hello.kind == "tcp" => self.connect(tls, target, slot).await,
                Ok(target) => self.datagrams(tls, Request::Udp(target.target.clone()), target, slot).await,
            },
            ("ip", CaptureMode::Tun) => {
                let mtu = capture.mtu.unwrap_or(packet::DEFAULT_MTU);
                // 只用于展示，IP 会话没有单一目标。
                let target = Destination { capture: Some("tun"), ..Target::new("10.77.0.1", 0).into() };
                self.datagrams(tls, Request::Ip { mtu }, target, slot).await;
            }
            _ => refuse(tls, &Fault::new("ERR_CAPTURE_MODE", "当前接管方式不允许此请求")).await,
        }
    }

    async fn watch_routes(&self, tls: TlsStream) {
        let Ok(extension) = Tunnel::start(tls, &[], Framing::Raw, self.lifetime()) else { return };
        if let Err(fault) = self.routes.watch(&extension).await {
            let _ = extension.push(refusal(&fault));
            extension.settle(LINGER).await;
        }
    }

    async fn resolve(&self, mut tls: TlsStream, hello: &Hello) {
        let answered = async {
            let protocol = match hello.protocol.as_deref() {
                Some("udp") => Transport::Udp,
                Some("tcp") => Transport::Tcp,
                _ => return Err(Fault::new("ERR_DNS", "无效 DNS 端点")),
            };
            let host = hello.host.as_ref().and_then(Value::as_str);
            let (Some(host), Some(53)) = (host, hello.port.as_ref().and_then(Value::as_u64)) else {
                return Err(Fault::new("ERR_DNS", "无效 DNS 端点"));
            };
            let query = STANDARD.decode(hello.query.as_deref().unwrap_or_default());
            let query = query.map_err(|_| Fault::new("ERR_DNS_PACKET", "DNS 报文无效或与查询不匹配"))?;
            let context = Context { host, port: 53, protocol, app: hello.app.as_deref(), component: None };
            let signal = Abort::new();
            let answering = self.network.answer_dns(&query, &context, &signal);
            while_connected(&mut tls, self.entry.common.connect, answering).await
        }
        .await;
        match answered {
            Ok(answer) => reply(tls, &json!({"ok": true, "answer": STANDARD.encode(answer)})).await,
            // 规则判为直连：由扩展交还系统原来的解析器，内核不代为查询。
            Err(fault) if fault.is("ERR_DNS_LOCAL") => reply(tls, &json!({"ok": true, "direct": true})).await,
            Err(fault) => refuse(tls, &fault).await,
        }
    }

    async fn connect(&self, mut tls: TlsStream, destination: Destination, slot: Slot) {
        let origin = Origin { peer: "NE", ends: None, check: None, protocol: Protocol::Tcp };
        let leaving = async {
            abandoned(&mut tls).await;
            gone()
        };
        let opened = open(&self.entry, origin, &destination, leaving).await;
        let Opened { channel, flow } = match opened {
            Ok(opened) => opened,
            Err(refused) => {
                let code = if refused.code.is_empty() { "ERR_CONNECT".into() } else { refused.code };
                return refuse(tls, &Fault::new(code, "透明 TCP 连接失败")).await;
            }
        };
        // 系统的 TLS 连接不能用普通 FIN 单独关闭一侧，沿用 DATA / END 表达业务半关闭。
        let extension = match self.accept(tls, Framing::Frames, ACCEPTED, slot).await {
            Ok(extension) => extension,
            Err(fault) => return flow.interrupted(&fault),
        };
        let stall = Stall { limit: self.entry.common.stall, tunnels: true };
        if let Err(fault) = relay(channel, Channel::Tunnel(extension), stall).await {
            flow.interrupted(&fault);
            log(format_args!("中断 [TCP] NE → {}: {fault}", destination.target));
        }
    }

    async fn datagrams(&self, mut tls: TlsStream, request: Request, destination: Destination, slot: Slot) {
        let protocol = if matches!(request, Request::Ip { .. }) { Protocol::Ip } else { Protocol::Udp };
        let trace = Trace::begin(self.entry.metrics.as_ref(), None, &destination.target, protocol);
        let observed = Observed { trace: &trace, destination: &destination };
        let signal = Abort::new();
        let opening = async {
            let opened = self.network.datagrams(&request, &destination, &signal, &observed).await?;
            let plan = match &opened {
                Datagrams::Session { tunnel, grant } if protocol == Protocol::Ip => {
                    Some(self.routes.activate(tunnel, grant.mtu).await?)
                }
                _ => None,
            };
            Ok((opened, plan))
        };
        let opened = while_connected(&mut tls, self.entry.common.connect, opening).await;
        let (opened, plan) = match opened {
            Ok(opened) => opened,
            Err(fault) => {
                trace.failed(&fault);
                return refuse(tls, &fault).await;
            }
        };
        let meter = Arc::new(Meter::default());
        let flow = trace.hand_over(&meter, Addresses::default());
        let accepted = plan.map_or_else(|| ACCEPTED.to_owned(), |plan| format!("{}\n", with_ok(&plan)));
        // IP 和 UDP 只有完整数据报，不采用 TCP 的独立半关闭，直接使用 TLS 明文。
        let extension = match self.accept(tls, Framing::Raw, &accepted, slot).await {
            Ok(extension) => extension,
            Err(fault) => return flow.interrupted(&fault),
        };
        self.forward(opened, extension, &request, &meter, &flow).await;
    }

    async fn forward(&self, opened: Datagrams, extension: Tunnel, request: &Request, meter: &Meter, flow: &Flow) {
        let stall = self.entry.common.stall;
        let relaying = async {
            match opened {
                Datagrams::Direct(socket) => udp::relay(extension, socket, stall, meter).await,
                Datagrams::Session { tunnel, grant } => {
                    packet::relay(tunnel, extension, request, grant.mtu, stall, meter).await
                }
            }
        };
        let outcome = tokio::select! {
            outcome = relaying => outcome,
            // UDP 没有连接结束的信号，长时间没有收发就释放。IP 会话由系统扩展控制寿命。
            () = idle(meter, stall), if matches!(request, Request::Udp(_)) => Ok(()),
        };
        // 切网后按新的锁定条件主动结束会话，不是线路中断。
        if let Err(fault) = outcome
            && !fault.is("ERR_NETWORK_CHANGED")
        {
            flow.interrupted(&fault);
        }
    }

    /// 告诉扩展可以开始发送业务数据，并接管连接。名额随这条连接归还。
    async fn accept(&self, mut tls: TlsStream, framing: Framing, message: &str, slot: Slot) -> Result<Tunnel> {
        confirm(&mut tls, message, self.entry.common.stall).await?;
        let extension = Tunnel::start(tls, &[], framing, self.lifetime())?;
        extension.hold(slot);
        Ok(extension)
    }

    fn lifetime(&self) -> Lifetime {
        let heartbeat = self.entry.common.heartbeat;
        Lifetime { own: heartbeat, peer: heartbeat }
    }
}

/// IP 首次确认包含完整路由表，可能超过本机套接字的发送缓冲区。超时后不可追加第二份应答。
async fn confirm(out: &mut (impl AsyncWrite + Unpin), message: &str, stall: Duration) -> Result<()> {
    let send = async {
        out.write_all(message.as_bytes()).await?;
        out.flush().await
    };
    within(stall, send).await.ok_or_else(|| Fault::timed_out("扩展未接收建链应答"))??;
    Ok(())
}

/// 数据报会话的路径事件要补上来源应用与接入方式。
struct Observed<'a> {
    trace: &'a Trace,
    destination: &'a Destination,
}

impl Watch for Observed<'_> {
    fn stage(&self, stage: &'static str) {
        self.trace.stage(stage);
    }

    fn path(&self, path: Path) {
        let Destination { app, capture, .. } = self.destination;
        self.trace.path(Path { app: app.clone(), capture: *capture, ..path });
    }
}

/// 读取下一段输入，受握手阶段的空闲期限约束。
async fn receive(tls: &mut TlsStream, input: &mut BytesMut) -> Result<()> {
    let received = within(HANDSHAKE, tls.read_buf(input)).await;
    match received.ok_or_else(|| Fault::timed_out("扩展请求超时"))? {
        Ok(0) => Err(gone()),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == ErrorKind::UnexpectedEof => Err(gone()),
        Err(error) => Err(error.into()),
    }
}

/// 轮询业务本身就可能提交 DNS 查询或 OPEN，须先检查扩展是否已放弃。已就绪的结果仍优先于期限。
async fn while_connected<T>(
    tls: &mut (impl AsyncRead + Unpin),
    limit: Duration,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    let outcome = before_departure(pin!(abandoned(tls)), pin!(within(limit, work))).await.ok_or_else(gone)?;
    outcome.ok_or_else(expired)?
}

/// 确认接管之前扩展无权发送业务数据，也没有半关闭。此时收到任何内容或结束都表示它已放弃。
async fn abandoned(tls: &mut (impl AsyncRead + Unpin)) {
    let _ = tls.read(&mut [0]).await;
}

fn gone() -> Fault {
    Fault::aborted("扩展已断开")
}

fn expired() -> Fault {
    Fault::timed_out("扩展建链超时")
}

fn refusal(fault: &Fault) -> String {
    let code = if fault.code().is_empty() { "ERR_BRIDGE" } else { fault.code() };
    format!("{}\n", json!({"ok": false, "code": code}))
}

async fn refuse(tls: TlsStream, fault: &Fault) {
    finish(tls, refusal(fault).as_bytes()).await;
}

async fn reply(tls: TlsStream, message: &Value) {
    finish(tls, format!("{message}\n").as_bytes()).await;
}

/// 在 `limit` 到 1.25 倍 `limit` 之间发现没有任何收发。
async fn idle(meter: &Meter, limit: Duration) {
    let mut seen = (meter.moves(), 0);
    while seen.1 < 4 {
        sleep(limit / 4).await;
        let moves = meter.moves();
        seen = if moves == seen.0 { (moves, seen.1 + 1) } else { (moves, 0) };
    }
}

/// 目标和域名取自同一条系统流，不从反向 DNS 或共享的地址缓存猜测。
fn destination(hello: &Hello) -> Result<Destination> {
    let host = hello.host.as_ref().and_then(Value::as_str).filter(|host| !host.is_empty());
    let port = hello.port.as_ref().and_then(Value::as_u64).and_then(|port| u16::try_from(port).ok());
    let (Some(host), Some(port @ 1..)) = (host, port) else {
        return Err(Fault::new("ERR_BRIDGE_TARGET", "无效的扩展目标"));
    };
    let ip = is_ip(host).then(|| match parse_ip(host) {
        // 映射地址与 IPv4 是同一个目标；带 zone 的地址只在本机接口上有意义，保持原样。
        Some(address) if !host.contains('%') => format_ip(address),
        _ => host.to_owned(),
    });
    let domain = hello.domain.clone().filter(|domain| !domain.is_empty());
    let name = domain.or_else(|| ip.clone()).unwrap_or_else(|| host.to_owned());
    Ok(Destination { target: Target::new(name, port), ip, app: hello.app.clone(), capture: Some("transparent") })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::Instant;

    #[tokio::test(start_paused = true)]
    async fn an_abandoned_provider_prevents_a_ready_submission_and_success() {
        let (mut bridge, mut provider) = tokio::io::duplex(1);
        let (release, ready) = tokio::sync::oneshot::channel();
        let mut submitted = false;
        let work = async {
            ready.await.unwrap();
            submitted = true;
            Ok(())
        };
        // 等到建链已挂起，在下次轮询前同时放行扩展断开和 DNS 查询或 OPEN 的提交。
        let abandon = async {
            provider.shutdown().await.unwrap();
            release.send(()).unwrap();
        };
        let (result, ()) = tokio::join!(biased; while_connected(&mut bridge, Duration::from_secs(1), work), abandon);
        assert!(!submitted, "扩展放弃后仍然提交了请求");
        assert_eq!(result.unwrap_err().code(), "ABORT_ERR");
    }

    #[tokio::test(start_paused = true)]
    async fn a_provider_leaving_during_the_final_poll_prevents_handover() {
        let (mut bridge, mut provider) = tokio::io::duplex(1);
        let opening = async {
            provider.shutdown().await.unwrap();
            Ok(())
        };
        let fault = while_connected(&mut bridge, Duration::ZERO, opening).await.unwrap_err();
        assert_eq!(fault.code(), "ABORT_ERR");
    }

    #[tokio::test(start_paused = true)]
    async fn a_ready_result_still_beats_the_deadline_unless_the_provider_sent_early_data() {
        let (mut bridge, mut provider) = tokio::io::duplex(1);
        let ready = || async { Ok(()) };
        while_connected(&mut bridge, Duration::ZERO, ready()).await.unwrap();
        provider.write_all(&[1]).await.unwrap();
        let fault = while_connected(&mut bridge, Duration::ZERO, ready()).await.unwrap_err();
        assert_eq!(fault.code(), "ABORT_ERR");
    }

    #[tokio::test(start_paused = true)]
    async fn a_provider_that_stops_reading_the_initial_routes_releases_the_session() {
        let (mut bridge, mut provider) = tokio::io::duplex(8);
        let stall = Duration::from_secs(2);
        let sending = confirm(&mut bridge, "{\"ok\":true,\"excludedRoutes\":[]}\n", stall);
        let fault = within(stall * 2, sending).await.expect("确认写入没有期限").unwrap_err();
        assert_eq!(fault.code(), "ETIMEDOUT");
        drop(bridge);
        let mut bytes = vec![];
        provider.read_to_end(&mut bytes).await.unwrap();
        assert!(!bytes.is_empty() && !bytes.contains(&b'\n'));
    }

    #[tokio::test(start_paused = true)]
    async fn quiet_sessions_end_within_a_quarter_after_the_limit() {
        let limit = Duration::from_secs(8);
        for last in [0, 1, 1999, 5000] {
            let (meter, started) = (Meter::default(), Instant::now());
            let last = Duration::from_millis(last);
            let traffic = async {
                sleep(last).await;
                meter.add_up(1);
                std::future::pending::<()>().await;
            };
            tokio::select! {
                () = idle(&meter, limit) => {}
                () = traffic => unreachable!(),
            }
            let quiet = started.elapsed() - last;
            assert!((limit..=limit * 5 / 4).contains(&quiet), "{last:?}: {quiet:?}");
        }
    }
}
