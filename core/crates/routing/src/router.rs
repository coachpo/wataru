//! 依次生效的选路快照。
//!
//! 每份配置对应一份 [`Network`]。换配置时先准备好新的一份，再一次换上，本地监听和已有连接都不受影响：
//!
//! - 之后开始的建链全部按新快照判定；
//! - 已经开始、还没有访问目标的建链放弃原来的路径，在原定期限内按新快照重新判定；
//! - 已经提交目标的建链留在原路径上完成，不会让目标收到两次；
//! - 已交接的 TCP 留在原路径上直到结束，数据报会话按新快照核对，不再允许的必须结束。
//!
//! 学习结果、DNS 缓存和线路测量都属于各自的快照，不会跨快照使用。

use crate::{
    Destination, Network, Options, Path, Purpose, Ready, Watch,
    faults::{SUPERSEDED, network_changed},
    lease::{Leases, LineID, Released},
    network::{Opened, Placed},
    selection::{LineReport, number_of},
};
use bytes::Bytes;
use serde_json::{Map, Value, json};
use std::{
    convert::Infallible,
    sync::{Arc, Mutex, MutexGuard, Weak},
    time::Duration,
};
use tokio::{
    net::UdpSocket,
    sync::{oneshot, watch},
};
use wataru_base::{
    Abort, Fault, Result, Target,
    clock::{Tick, within},
    tasks,
};
use wataru_config::{Plan, RouteStatus};
use wataru_dns::Context;
use wataru_policy::Projection;
use wataru_tunnel::{
    Tunnel,
    link::Observer,
    packet::{Grant, Request},
};

/// 一个入口的选路。克隆引用同一份状态须经 `Arc`。
pub struct Router {
    options: Mutex<Options>,
    leases: Leases,
    state: Mutex<State>,
    /// 规则、线路、网络或快照变化时递增，系统路由和数据报会话据此重新核对。
    changes: watch::Sender<u64>,
}

struct State {
    current: Arc<Network>,
    /// 换过几次快照，从 1 开始。
    generation: u64,
    listener: Option<Target>,
    /// 正在准备或检查的快照，也要收到线路和网络的变化。
    candidates: Vec<Weak<Network>>,
    /// 可能仍有建链没有完成的旧快照。
    retired: Vec<Weak<Network>>,
}

/// 准备好、还没有生效的快照。丢弃即放弃，原来的不受影响。
pub struct Candidate {
    network: Arc<Network>,
}

impl Candidate {
    /// 各线路此刻的状态，所选线路在最前。
    pub fn reports(&self) -> Vec<LineReport> {
        self.network.reports()
    }
}

/// 数据报会话的去向。
pub enum Datagrams {
    /// 由本机直接收发，仅限 UDP。许可撤销后必须结束会话。
    Direct { socket: UdpSocket, permit: Permit },
    /// 经出口转发。不再允许使用这条线路时，隧道以 `ERR_NETWORK_CHANGED` 取消。
    Session { tunnel: Tunnel, grant: Grant },
}

/// 直连会话的许可，与会话一同丢弃。
pub struct Permit {
    revoked: Abort,
    _alive: oneshot::Sender<Infallible>,
}

impl Permit {
    /// 等到规则或选择不再允许这个会话直连。
    pub async fn revoked(&self) -> Fault {
        self.revoked.aborted().await
    }
}

/// 会话失去许可时的处置。
enum Hold {
    Direct { revoked: Abort, ended: oneshot::Receiver<Infallible> },
    Session(Observer),
}

impl Router {
    /// `released` 在一条线路不再被任何快照和连接使用时调用。
    pub fn new(plan: Plan, states: Vec<RouteStatus>, options: Options, released: Released) -> Result<Arc<Self>> {
        let leases = Leases::new(released);
        let current = Self::snapshot(plan, states, &options, &leases)?;
        let state = State { current, generation: 1, listener: None, candidates: Vec::new(), retired: Vec::new() };
        Ok(Arc::new(Self {
            options: Mutex::new(options),
            leases,
            state: Mutex::new(state),
            changes: watch::Sender::new(0),
        }))
    }

    fn snapshot(plan: Plan, states: Vec<RouteStatus>, options: &Options, leases: &Leases) -> Result<Arc<Network>> {
        let lines = plan
            .routes()
            .iter()
            .map(|route| leases.take(LineID { route_id: route.id.clone(), number: number_of(route, &states) }));
        let lines = lines.collect();
        Network::new(plan, states, options, lines)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("选路快照锁")
    }

    /// 此刻生效的快照。每次建链都重新取得，不能在接入时绑定。
    pub fn current(&self) -> Arc<Network> {
        self.state().current.clone()
    }

    /// 换过几次快照，从 1 开始。
    pub fn generation(&self) -> u64 {
        self.state().generation
    }

    /// 仍有快照或连接在使用的线路。
    pub fn lines(&self) -> Vec<LineID> {
        self.leases.active()
    }

    /// 入口已开始监听。端点指回监听时返回 `ERR_SELF`，否则启动健康检查。
    pub fn bind(&self, listener: Target) -> Result<()> {
        let current = {
            let mut state = self.state();
            state.listener = Some(listener.clone());
            state.current.clone()
        };
        current.bind(listener, false)
    }

    /// 准备一份新的快照：读取身份、编译规则，并在 `verify` 时等到默认出口有一条线路通过认证。全程不访问
    /// 业务目标，也不影响正在使用的快照。可以同时准备几份，提交哪一份由调用方决定。
    pub async fn prepare(
        &self,
        plan: Plan,
        states: Vec<RouteStatus>,
        verify: bool,
        signal: &Abort,
        limit: Duration,
    ) -> Result<Candidate> {
        signal.check()?;
        let verify = verify && plan.needs_routes() && !plan.is_direct();
        let network = {
            let options = self.options.lock().expect("选路环境锁").clone();
            Self::snapshot(plan, states, &options, &self.leases)?
        };
        let listener = {
            let mut state = self.state();
            state.candidates.retain(|candidate| candidate.strong_count() > 0);
            state.candidates.push(Arc::downgrade(&network));
            state.listener.clone()
        };
        if let Some(listener) = listener {
            network.bind(listener, verify)?;
        }
        if verify {
            let verified = within(limit, network.verified(signal)).await;
            verified.unwrap_or_else(|| Err(Fault::timed_out("等待新线路可用超时").at("TRANSPORT")))?;
        }
        signal.check()?;
        Ok(Candidate { network })
    }

    /// 换上准备好的快照，返回新的代次。
    pub fn commit(&self, candidate: Candidate) -> u64 {
        let Candidate { network } = candidate;
        let (old, generation) = {
            let mut state = self.state();
            state.candidates.retain(|candidate| !std::ptr::eq(candidate.as_ptr(), Arc::as_ptr(&network)));
            let old = std::mem::replace(&mut state.current, network);
            state.generation += 1;
            state.retired.retain(|network| network.strong_count() > 0);
            state.retired.push(Arc::downgrade(&old));
            (old, state.generation)
        };
        // 新快照已经可见，旧快照里被放弃的建链才能在它上面重新判定。
        old.retire();
        self.changed();
        generation
    }

    /// 为一条流选择直连或线路并建链。
    ///
    /// `deadline` 是整条建链的期限，用来分配各步的时间；到期由调用方丢弃或取消。
    pub async fn tcp(
        &self,
        destination: &Destination,
        purpose: Purpose,
        signal: &Abort,
        deadline: Tick,
        watch: &dyn Watch,
    ) -> Result<Ready> {
        loop {
            match self.current().tcp(destination, purpose, signal, deadline, watch).await {
                Err(fault) if fault.is(SUPERSEDED) => signal.check()?,
                result => return result,
            }
        }
    }

    /// 为一个数据报会话选择去向。UDP 按 `destination` 应用规则，IP 总是经过出口。
    pub async fn datagrams(
        self: &Arc<Self>,
        request: &Request,
        destination: &Destination,
        signal: &Abort,
        watch: &dyn Watch,
    ) -> Result<Datagrams> {
        let Placed { opened, path, number } = loop {
            match self.current().datagrams(request, destination, signal, watch).await {
                Err(fault) if fault.is(SUPERSEDED) => signal.check()?,
                result => break result?,
            }
        };
        let (hold, datagrams) = match opened {
            Opened::Direct(socket) => {
                let (revoked, (alive, ended)) = (Abort::new(), oneshot::channel());
                let permit = Permit { revoked: revoked.clone(), _alive: alive };
                (Hold::Direct { revoked, ended }, Datagrams::Direct { socket, permit })
            }
            Opened::Session { tunnel, grant } => {
                (Hold::Session(tunnel.observer()), Datagrams::Session { tunnel, grant })
            }
        };
        self.guard(hold, request.clone(), destination.clone(), path, number);
        Ok(datagrams)
    }

    /// 会话还要承载之后的新报文，情况变化后不再允许这条路径时必须结束。
    fn guard(self: &Arc<Self>, mut hold: Hold, request: Request, destination: Destination, path: Path, number: u64) {
        let mut changes = self.changes.subscribe();
        let router = Arc::downgrade(self);
        tasks::spawn(async move {
            let permitted = || {
                let network = router.upgrade().map(|router| router.current());
                network.is_some_and(|network| network.permits(&request, &destination, &path, number))
            };
            while permitted() {
                tokio::select! {
                    () = hold.finished() => return,
                    changed = changes.changed() => if changed.is_err() { return },
                }
            }
            hold.revoke();
        });
    }

    /// 应答一条 DNS 查询。规则判为直连时返回 `ERR_DNS_LOCAL`，由系统扩展交还原解析器。
    pub async fn answer_dns(&self, packet: &[u8], context: &Context<'_>, signal: &Abort) -> Result<Bytes> {
        self.current().answer_dns(packet, context, signal).await
    }

    /// 仍需要线路和网络变化的快照。
    fn live(&self, old: bool) -> Vec<Arc<Network>> {
        let state = self.state();
        let retired = state.retired.iter().filter(|_| old);
        let others = state.candidates.iter().chain(retired).filter_map(Weak::upgrade);
        std::iter::once(state.current.clone()).chain(others).collect()
    }

    /// 写入各线路的最新状态，包括只有旧连接还在使用的线路。
    pub fn update(&self, states: Vec<RouteStatus>) {
        let mut moved = false;
        for network in self.live(false) {
            moved |= network.update(states.clone());
        }
        if moved {
            self.changed();
        }
    }

    /// 切换网络：清除学习结果与 DNS 缓存，取消在途建链，并重新评估线路。已交接的 TCP 不受影响。
    pub fn network_changed(&self, id: Option<String>) {
        self.options.lock().expect("选路环境锁").network_id.clone_from(&id);
        for network in self.live(true) {
            network.network_changed(id.clone());
        }
        self.changed();
    }

    /// 重新读取规则库。失败时保留原规则。
    pub fn reload_rules(&self) -> Result<()> {
        for network in self.live(false) {
            network.reload_rules()?;
        }
        self.changed();
        Ok(())
    }

    /// 线路、规则版本、学习结果和快照代次，字段并入计量快照。
    pub fn sample(&self) -> Map<String, Value> {
        let (network, generation) = {
            let state = self.state();
            (state.current.clone(), state.generation)
        };
        let mut sample = network.sample();
        sample.insert("generation".into(), json!(generation));
        sample
    }

    fn changed(&self) {
        self.changes.send_modify(|version| *version += 1);
    }

    /// 路由投影可能变化时递增。
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    /// 当前策略的地址路由投影。隧道内的 DNS 服务器总是经过出口。
    pub fn routes(&self, bypass: &[String]) -> Result<Projection> {
        self.current().routes(bypass)
    }
}

impl Hold {
    async fn finished(&mut self) {
        match self {
            Self::Direct { ended, .. } => _ = ended.await,
            Self::Session(tunnel) => tunnel.closed().await,
        }
    }

    fn revoke(&self) {
        match self {
            Self::Direct { revoked, .. } => revoked.abort(network_changed()),
            Self::Session(tunnel) => tunnel.destroy(network_changed()),
        }
    }
}
