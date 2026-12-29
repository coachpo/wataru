//! 单次建链：拨号、认证、OPEN。
//!
//! 不重试也不换线，由选路根据失败阶段决定下一步。任何阶段被取消都会在 TLS 内通知出口，
//! 不会把未完成的 OPEN 或已提交的业务数据交给别的线路。

use crate::{
    Protocol, Tunnel,
    handshake::login,
    packet::{self, Grant, Request, TARGET_DNS},
    proto::{Exact, TARGET, encode_target, status},
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use wataru_base::{
    Abort, Fault, Result, Target,
    clock::{Tick, until},
    config::{Token, read_file},
    dial::Dial,
    fault::RESET,
    resolve::Resolver,
};
use wataru_tls::{ClientTls, TlsDial, Trust, check_identity};

/// 失败阶段。只有前两个阶段的线路错误允许换线。
pub mod stage {
    pub const CONNECT: &str = "TCP/TLS";
    pub const AUTH: &str = "AUTH";
    pub const OPEN: &str = "OPEN/RESULT";
    pub const DNS: &str = "DNS";
}

/// 出口的身份：预期名称、信任集合与客户端凭据。同一出口的各条线路共用一份。
#[derive(Clone)]
pub struct Identity {
    /// 证书中应有的 DNS 名或 IP，独立于实际拨号地址。
    pub name: Arc<str>,
    pub tls: ClientTls,
    pub token: Token,
}

impl Identity {
    /// `ca_file` 省略时使用内置的公共 CA，不读取系统或环境中的信任设置。
    pub fn load(name: &str, ca_file: Option<&str>, token: Token) -> Result<Self> {
        check_identity(name)?;
        let trust = match ca_file {
            Some(path) => Trust::from_pem(&read_file(path)?),
            None => Trust::bundled(),
        };
        Ok(Self { name: name.into(), tls: ClientTls::new(&trust), token })
    }
}

/// 一次建链所用的线路端点与出口身份。
#[derive(Clone)]
pub struct Exit {
    pub server: Target,
    pub identity: Identity,
    /// 入口各次拨号共用的线路解析队列，与业务 DNS 分开。
    pub resolver: Resolver,
    /// 本地监听地址，端口相同时剔除会回到自身的候选。
    pub avoid: Option<Target>,
    pub connect: Duration,
    pub heartbeat: Duration,
    /// UDP/IP 会话收到或发起 END 后的排空期限。
    pub stall: Duration,
}

/// 建链进度，每进入一个阶段调用一次。进入 [`stage::OPEN`] 表示认证已通过、尚未提交目标。
pub type Observer<'a> = &'a (dyn Fn(&'static str) + Sync);

struct Steps<'a> {
    current: Mutex<&'static str>,
    observer: Observer<'a>,
}

impl<'a> Steps<'a> {
    fn new(observer: Observer<'a>) -> Self {
        observer(stage::CONNECT);
        Self { current: Mutex::new(stage::CONNECT), observer }
    }

    fn enter(&self, stage: &'static str) {
        *self.current.lock().expect("阶段锁") = stage;
        (self.observer)(stage);
    }

    fn mark(&self, fault: Fault) -> Fault {
        fault.at(*self.current.lock().expect("阶段锁"))
    }
}

/// 本地编码失败归属 OPEN，但尚未拨号，不能向观察者报告已通过认证。
fn encoding_fault(fault: Fault) -> Fault {
    fault.at(stage::OPEN)
}

/// 已就绪的结果优先于超时，但不能因此在恢复轮询后发起下一步。
fn before_next(signal: &Abort, deadline: Tick) -> Result<()> {
    signal.check()?;
    if Tick::now() >= deadline {
        return Err(Fault::timed_out("隧道建链超时"));
    }
    Ok(())
}

async fn authenticate(
    exit: &Exit,
    protocol: Protocol,
    signal: &Abort,
    deadline: Tick,
    steps: &Steps<'_>,
) -> Result<Tunnel> {
    before_next(signal, deadline)?;
    let dial = Dial {
        target: &exit.server,
        timeout: exit.connect,
        resolver: &exit.resolver,
        avoid: exit.avoid.as_ref(),
        signal,
    };
    let packet = protocol == Protocol::Packet;
    let Identity { name, tls, token } = &exit.identity;
    let tls = TlsDial { dial, name, tls, packet }.open(deadline).await?;
    // 从通知阶段起就可能被撤销。先接管 TLS，核对期限和撤销后才允许写入凭据。
    let authenticating = login(tls, token, exit.heartbeat);
    steps.enter(stage::AUTH);
    before_next(signal, deadline)?;
    let tunnel = authenticating.await?;
    steps.enter(stage::OPEN);
    // 观察者可能刚刚取消，检查必须放在通知之后。
    before_next(signal, deadline)?;
    Ok(tunnel)
}

/// 建立一条 TCP 隧道。返回时目标已接通，存活检测已启动。
pub async fn open_tcp(exit: &Exit, target: &Target, signal: &Abort, observer: Observer<'_>) -> Result<Tunnel> {
    open_tcp_until(exit, target, signal, Tick::now() + exit.connect, observer).await
}

/// 同 [`open_tcp`]，但拨号、认证和等待目标应答只使用总期限的剩余部分。
pub async fn open_tcp_until(
    exit: &Exit,
    target: &Target,
    signal: &Abort,
    deadline: Tick,
    observer: Observer<'_>,
) -> Result<Tunnel> {
    let hello = encode_target(target).map_err(encoding_fault)?;
    let steps = Steps::new(observer);
    let work = async {
        let tunnel = authenticate(exit, Protocol::Tcp, signal, deadline, &steps).await?;
        tunnel.push(hello)?;
        let code = tunnel.read_exact(1).await?[0];
        if code != status::OK {
            let label = status::label(code).map_or_else(|| format!("0x{code:x}"), str::to_owned);
            return Err(Fault::new(TARGET, format!("服务器返回 {label}")).with_status(code));
        }
        // 状态可能与非法的后续字节同批到达，不能交出已失败的隧道。
        tunnel.failure().map_or(Ok(()), Err)?;
        tunnel.monitor();
        Ok(tunnel)
    };
    let result = signal.run(until(deadline, work)).await;
    result
        .and_then(|ready| ready.unwrap_or_else(|| Err(Fault::timed_out("隧道建链超时"))))
        .map_err(|fault| steps.mark(fault))
}

/// 建立一个数据报会话，或完成一次能力探测。探测返回时会话已正常关闭。
/// UDP 与 IP 返回时已启动双向存活检测，交接后仍可通过 `signal` 撤销。
pub async fn open_packet(
    exit: &Exit,
    request: &Request,
    signal: &Abort,
    observer: Observer<'_>,
) -> Result<(Tunnel, Grant)> {
    open_packet_with_pending(exit, request, signal, signal, Tick::now() + exit.connect, observer).await
}

/// 同 [`open_packet`]，但建链期间使用 `pending` 和总期限 `deadline`，成功后只听从 `lifetime`。
pub async fn open_packet_with_pending(
    exit: &Exit,
    request: &Request,
    pending: &Abort,
    lifetime: &Abort,
    deadline: Tick,
    observer: Observer<'_>,
) -> Result<(Tunnel, Grant)> {
    let hello = request.encode().map_err(encoding_fault)?;
    let steps = Steps::new(observer);
    let work = async {
        let tunnel = authenticate(exit, Protocol::Packet, pending, deadline, &steps).await?;
        tunnel.push(hello)?;
        let answer = tunnel.read_exact(4).await?;
        let grant = Grant::decode(answer[..].try_into().expect("刚读取的 4 字节"), request)?;
        tunnel.failure().map_or(Ok(()), Err)?;
        if *request == Request::Probe {
            let _wait = ProbeWait(&tunnel);
            tunnel.finish();
            if tunnel.read().await?.is_some() {
                return Err(Fault::new(packet::PROTOCOL, "能力探测不能附带业务数据"));
            }
            tunnel.closed().await?;
        } else if tunnel.received_end() {
            return Err(Fault::new(RESET, "数据报会话在交接前已关闭"));
        } else {
            pending.check()?;
            lifetime.check()?;
            tunnel.monitor();
            tunnel.guard_packet(lifetime.clone(), exit.stall);
        }
        Ok((tunnel, grant))
    };
    let result = pending.run(until(deadline, work)).await?;
    let result = result.unwrap_or_else(|| Err(Fault::timed_out("数据报建链超时")));
    result.map_err(|fault| match fault.code() {
        TARGET_DNS => fault.at(stage::DNS),
        _ => steps.mark(fault),
    })
}

/// 双向 END 后丢弃隧道通常会留给驱动自行收尾。探测没有待交接的业务，建链被取消、
/// 超时或直接丢弃时也要终止 TLS 等待；正常等到关闭后 destroy 不再起作用。
struct ProbeWait<'a>(&'a Tunnel);

impl Drop for ProbeWait<'_> {
    fn drop(&mut self) {
        self.0.destroy(Fault::aborted("能力探测已取消"));
    }
}
