//! 监管循环：看管一个入口和它的线路组件，直到被要求停止。
//!
//! 全部状态由 [`Supervisor`] 独占，在一个线程上逐个处理事件，处理过程不让出。子任务只负责等待和读写，
//! 结果作为事件送回循环。

use crate::{
    Kernel,
    attribution::{Attribution, relay},
    channel::{self, Caller},
    instance::{Identity, Instance},
    messages::{FromWorker, LaunchCommand, LaunchError, LaunchReply, Listening, ToWorker},
    session::{Owner, Session, Stop},
    work::Work,
    worker::{Exit, Worker},
};
use rustix::process::Signal;
use serde_json::Value;
use std::{fmt, future::pending, time::Duration};
use tokio::{net::UnixStream, select, sync::mpsc, task::JoinSet};
use uuid::Uuid;
use wataru_base::{
    Fault, Result, Target,
    clock::{Tick, Timer, sleep},
    log,
};
use wataru_process::{instance::Channel, ipc, signal_name};
use wataru_transports::Pool;

/// 存活不到此时长就退出，按启动失败延长下次重启的等待，避免端口占用等持续错误造成密集重启。
const FAST_EXIT: Duration = Duration::from_secs(10);
const MAX_BACKOFF_STEPS: u32 = 10;
/// 要求停止之后，入口超过此时长仍未退出则强制结束。
const GRACE: Duration = Duration::from_secs(5);
/// 接受控制连接失败后的重试间隔。描述符耗尽时会立即反复失败。
const ACCEPT_RETRY: Duration = Duration::from_secs(1);
/// 子任务到监管循环的队列长度。积压时停止读取入口的消息，由入口按自己的规则丢弃事件。
const QUEUE: usize = 64;

pub struct Config {
    pub identity: Identity,
    /// 原样交给入口的参数。
    pub args: Vec<String>,
    pub restart_delay: Duration,
    pub max_delay: Duration,
}

/// 桌面会话独有的启动资料。
pub struct Desktop {
    pub owner: Owner,
    pub work: Work,
}

/// 启动方的一端。实例被认领之前，它断开就意味着撤销启动。
pub struct Parent {
    pub sender: ipc::Sender,
    pub receiver: ipc::Receiver,
}

impl Parent {
    /// 由启动方传入的通道。直接运行的进程没有。
    pub fn inherited() -> Result<Option<Self>> {
        Ok(ipc::inherited().transpose()?.map(|(sender, receiver)| Self { sender, receiver }))
    }

    /// 准备期间也能撤销。显式撤销时尚未持有实例，可以正常退出。
    pub async fn acquire(&mut self, identity: &Identity) -> Result<Option<Instance>> {
        select! {
            biased;
            message = self.receiver.recv() => match message {
                Some(LaunchCommand::Withdraw) => Ok(None),
                _ => Err(Fault::plain("监管启动已撤销")),
            },
            result = Instance::acquire(identity) => result.map(Some),
        }
    }
}

/// 子任务送回监管循环的事件。
pub enum Event {
    Request {
        text: String,
        caller: Caller,
    },
    /// 调用方在得到应答之前离开。
    Abandoned(String),
    Worker(FromWorker),
    /// 入口的通道已读尽。
    Drained,
    PoolStopped(Result<()>),
    /// 最终应答没有送到启动方。
    Undelivered,
}

/// 尚未完成的启动交接。交接之前的任何失败都收回整个实例，不自动重启。
enum Stage {
    /// 等入口首次监听。
    Starting,
    /// 已向启动方提议，等它认领。
    Offered(Listening),
    /// 已认领，等同一代入口交出首个样本。先前的监听消息不能证明它此刻仍然存活。
    Sampling(Listening, String),
    /// 等入口退出并读完最后的诊断，再区分正常撤销与启动失败。
    Withdrawing,
}

/// 等全部子进程退出后才应答的停止请求。
enum StopReply {
    Command(Caller),
    Desktop(Stop),
}

/// 下次重启之前的等待。
struct Backoff {
    base: Duration,
    limit: Duration,
    steps: u32,
}

impl Backoff {
    fn next(&mut self, lifetime: Duration) -> Duration {
        self.steps = if lifetime < FAST_EXIT { (self.steps + 1).min(MAX_BACKOFF_STEPS) } else { 0 };
        (self.base * 2u32.pow(self.steps)).min(self.limit)
    }
}

fn say(message: impl fmt::Display) {
    log::log(format_args!("[daemon] {message}"));
}

struct Supervisor {
    kernel: Kernel,
    config: Config,
    events: mpsc::Sender<Event>,
    /// PID 文件可见期间必须保持可连接，否则并发的启动者会把本实例当作失效记录接管。
    channel: Option<Channel>,
    session: Option<Session>,
    worker: Option<Worker>,
    /// 组件全部停止后清空。
    pool: Option<Pool>,
    /// 最终应答可能还在缓冲区。启动方读完并断开之前仍可撤销，也要能报告清理失败。
    parent: Option<Parent>,
    handoff: Option<Stage>,
    /// 监听成功后的状态文字。
    ready: Option<String>,
    /// 当前一代的拉起时间。
    started: Tick,
    backoff: Backoff,
    restarts: u64,
    restart: Option<Timer>,
    stopping: bool,
    force: Option<Timer>,
    stop_reply: Option<StopReply>,
    cleanup_error: Option<Fault>,
    exit_code: i32,
    /// 控制连接，以及发给启动方的最终应答。退出之前要等它们写完。
    connections: JoinSet<()>,
    /// 清理完成后开始计时，到期不再等停读的对端。
    leave: Option<Timer>,
}

fn prepare(
    kernel: Kernel,
    config: Config,
    channel: Channel,
    session: Option<Session>,
    parent: Option<Parent>,
) -> (Supervisor, mpsc::Receiver<Event>) {
    let (events, inbox) = mpsc::channel(QUEUE);
    let pool = session.as_ref().map(Session::pool);
    say(format_args!(
        "守护启动 pid={}，监控 {}（pid 文件 {}）",
        std::process::id(),
        config.identity.entry,
        config.identity.pid_file.display()
    ));
    let supervisor = Supervisor {
        kernel,
        events,
        channel: Some(channel),
        session,
        worker: None,
        pool,
        handoff: parent.as_ref().map(|_| Stage::Starting),
        parent,
        ready: None,
        started: Tick::now(),
        backoff: Backoff { base: config.restart_delay, limit: config.max_delay, steps: 0 },
        config,
        restarts: 0,
        restart: None,
        stopping: false,
        force: None,
        stop_reply: None,
        cleanup_error: None,
        exit_code: 0,
        connections: JoinSet::new(),
        leave: None,
    };
    (supervisor, inbox)
}

/// 监管直到停止，返回进程退出码。
pub async fn supervise(
    kernel: Kernel,
    config: Config,
    instance: Instance,
    desktop: Option<Desktop>,
    parent: Option<Parent>,
) -> i32 {
    let Instance { channel, mut interrupt, mut terminate } = instance;
    let session = desktop.map(|Desktop { owner, work }| Session::new(&kernel, &config.identity, owner, work));
    let session = match session.transpose() {
        Ok(session) => session,
        Err(fault) => return refuse(channel, parent, &fault).await,
    };
    let (mut this, mut inbox) = prepare(kernel, config, channel, session, parent);
    this.start();
    while !this.finished() {
        select! {
            // 队列已满时先不接受新连接，否则连接涌入时积压只增不减。
            stream = accept(&this.channel), if this.events.capacity() > 0 => {
                this.connections.spawn(channel::serve(stream, this.events.clone()));
            }
            Some(event) = inbox.recv() => this.handle(event),
            () = exited(&mut this.worker) => this.settle(),
            message = claimed(&mut this.parent) => this.claimed(message),
            _ = interrupt.recv() => this.shutdown(Signal::INT),
            _ = terminate.recv() => this.shutdown(Signal::TERM),
            () = expired(&mut this.restart) => this.start(),
            () = expired(&mut this.force) => this.kill(),
            Some(_) = this.connections.join_next() => {}
            () = expired(&mut this.leave) => break,
            () = requests_due(&mut this.session) => this.expire_requests(),
        }
    }
    this.exit_code
}

/// 启动资料不能使用。此时还没有派生任何进程，告诉启动方原因后退出。
async fn refuse(channel: Channel, parent: Option<Parent>, fault: &Fault) -> i32 {
    say(format_args!("启动资料无效: {fault}"));
    let _ = channel.close();
    if let Some(Parent { sender, .. }) = parent {
        sender.send(&LaunchReply::Error(LaunchError::startup(fault.code(), false)));
        sender.flushed().await;
    }
    1
}

/// 下一条控制连接。
async fn accept(channel: &Option<Channel>) -> UnixStream {
    let Some(channel) = channel else { return pending().await };
    loop {
        match channel.accept().await {
            Ok(stream) => return stream,
            Err(error) => {
                say(format_args!("监管通信错误: {}", Fault::from(error)));
                sleep(ACCEPT_RETRY).await;
            }
        }
    }
}

async fn exited(worker: &mut Option<Worker>) {
    match worker {
        Some(worker) => worker.wait().await,
        None => pending().await,
    }
}

/// 启动方的认领或撤销，断开时为 `None`。
async fn claimed(parent: &mut Option<Parent>) -> Option<LaunchCommand> {
    match parent {
        Some(parent) => parent.receiver.recv().await,
        None => pending().await,
    }
}

async fn expired(timer: &mut Option<Timer>) {
    match timer {
        Some(timer) => timer.expired().await,
        None => pending().await,
    }
}

async fn requests_due(session: &mut Option<Session>) {
    match session {
        Some(session) => session.until_expiry().await,
        None => pending().await,
    }
}

impl Supervisor {
    fn finished(&self) -> bool {
        self.leave.is_some() && self.connections.is_empty()
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Request { text, caller } => self.request(&text, caller),
            Event::Abandoned(id) => {
                if let Some(session) = &mut self.session {
                    session.abandon(&id);
                }
            }
            Event::Worker(message) => self.receive(message),
            Event::Drained => {
                self.worker.as_mut().expect("通道读尽之前入口不会移除").drained();
                self.settle();
            }
            Event::PoolStopped(result) => {
                self.pool = None;
                self.cleanup_error = result.err();
                self.ended();
            }
            Event::Undelivered => self.shutdown(Signal::TERM),
        }
    }

    fn status(&self) -> String {
        let state = match &self.ready {
            _ if self.stopping => "正在停止",
            Some(ready) => ready,
            None => "尚未监听（启动或退避中）",
        };
        let child = self.worker.as_ref().and_then(Worker::pid).map(|pid| format!(" child={pid}"));
        format!("{state} pid={}{}", std::process::id(), child.unwrap_or_default())
    }

    fn request(&mut self, text: &str, caller: Caller) {
        self.check_worker();
        let is = |action| text == self.config.identity.request(action);
        if is("--status") {
            caller.status(self.ready.is_some(), &self.status());
        } else if is("--stop") && !self.stopping {
            self.stop(StopReply::Command(caller));
        } else if let Some(session) = self.session.as_mut().filter(|_| text.ends_with('\n')) {
            if let Some(stop) = session.request(text, caller) {
                self.stop(StopReply::Desktop(stop));
            }
        } else {
            caller.status(false, "监管请求与当前入口或状态不符");
        }
    }

    /// 拉起新的一代入口。
    fn start(&mut self) {
        self.restart = None;
        self.started = Tick::now();
        if let Some(session) = &mut self.session {
            session.starting();
        }
        let (program, role) = (&self.kernel.program, self.config.identity.role);
        match Worker::spawn(program, role, &self.config.args, self.session.is_some()) {
            Ok((worker, messages)) => {
                let pid = worker.pid().expect("刚派生的入口尚未回收");
                // 参数可能含有误传的凭据，不写入日志。
                say(format_args!("拉起 {} pid={pid}", role.file()));
                let attribution = self.session.as_mut().map(|session| {
                    session.started(pid, worker.messages.clone());
                    Attribution::new(session.pool(), worker.exited())
                });
                tokio::spawn(relay(messages, attribution, self.events.clone()));
                self.worker = Some(worker);
            }
            Err(error) => {
                let code = error.raw_os_error().map(|errno| -errno);
                say(format_args!("子进程错误: spawn {} {}", program.display(), Fault::from(error)));
                self.closed(Exit { code, signal: None });
            }
        }
    }

    /// select! 可能先选中消息或期限。采用监听状态前同步核实退出，不能只看本地发送队列。
    fn check_worker(&mut self) -> bool {
        if self.worker.as_mut().is_some_and(Worker::try_wait) {
            self.settle();
        }
        self.worker.as_ref().and_then(Worker::pid).is_some()
    }

    fn expire_requests(&mut self) {
        if self.check_worker()
            && let Some(session) = &mut self.session
        {
            session.expire();
        }
    }

    fn can_sample(&mut self) -> bool {
        if !self.check_worker() {
            return false;
        }
        if self.worker.as_ref().is_some_and(|worker| worker.messages.is_open()) {
            return true;
        }
        // 进程还在，但启动交接已无法完成。
        if self.handoff.is_some() {
            self.shutdown(Signal::TERM);
        }
        false
    }

    fn receive(&mut self, message: FromWorker) {
        // 退出后仍要读完失败原因和事件，但积压的监听和采样不再代表当前状态。
        if matches!(message, FromWorker::Listening(_) | FromWorker::Metrics { .. }) && !self.can_sample() {
            return;
        }
        match (message, &self.handoff) {
            (FromWorker::Listening(listening), _) => self.listening(listening),
            (FromWorker::Metrics { id, metrics }, Some(Stage::Sampling(listening, expected))) if id == *expected => {
                self.publish(listening.clone(), Some(metrics));
            }
            (message, _) => {
                if let Some(session) = &mut self.session {
                    session.receive(message);
                }
            }
        }
    }

    fn listening(&mut self, listening: Listening) {
        if self.stopping {
            return;
        }
        match (&self.session, &mut self.handoff, &self.parent) {
            // 认领之前仍是启动中，外部查询看不到监听地址。
            (Some(session), Some(handoff), Some(parent)) => {
                parent.sender.send(&LaunchReply::Offer(session.claim()));
                *handoff = Stage::Offered(listening);
            }
            _ => self.publish(listening, None),
        }
    }

    fn claimed(&mut self, message: Option<LaunchCommand>) {
        let accept = match message {
            Some(LaunchCommand::Accept(accept)) => accept,
            Some(LaunchCommand::Withdraw) => {
                if !self.stopping
                    && let Some(stage) = &mut self.handoff
                {
                    *stage = Stage::Withdrawing;
                }
                return self.shutdown(Signal::TERM);
            }
            None => {
                self.parent = None;
                if self.handoff.take().is_some() {
                    self.shutdown(Signal::TERM);
                }
                return;
            }
        };
        if !self.can_sample() {
            return;
        }
        let (Some(session), Some(worker), Some(handoff)) = (&self.session, &self.worker, &mut self.handoff) else {
            return;
        };
        let Stage::Offered(listening) = handoff else { return };
        if accept != session.claim() {
            return self.shutdown(Signal::TERM);
        }
        let id = Uuid::new_v4().to_string();
        worker.messages.send(&ToWorker::Sample { id: &id });
        *handoff = Stage::Sampling(listening.clone(), id);
    }

    /// 入口已就绪。首次启动到此完成交接，之后独立于启动方运行。
    fn publish(&mut self, listening: Listening, metrics: Option<Value>) {
        if self.stopping {
            return;
        }
        self.ready = Some(format!("运行中 监听 {}", Target::new(listening.host.clone(), listening.port)));
        if let Some(session) = &mut self.session {
            session.listening(listening);
        }
        if self.handoff.take().is_none() {
            return;
        }
        let sender = self.parent.as_ref().expect("交接需要启动通道").sender.clone();
        sender.send(&match &mut self.session {
            Some(session) => LaunchReply::Data(session.snapshot(None, metrics)),
            None => LaunchReply::Status(self.status()),
        });
        let events = self.events.clone();
        self.connections.spawn(async move {
            sender.flushed().await;
            // 没有人知道这个实例的存在，不能让它继续运行。
            if !sender.is_open() {
                let _ = events.send(Event::Undelivered).await;
            }
        });
    }

    /// 入口的进程或通道有一方结束。两者都结束才处理退出。
    fn settle(&mut self) {
        let worker = self.worker.as_ref().expect("通道读尽且进程退出之前入口不会移除");
        if let Some(exit) = worker.finished() {
            self.worker = None;
            self.closed(exit);
        } else if worker.pid().is_none() {
            self.ready = None;
            if let Some(session) = &mut self.session {
                session.draining();
            }
        }
    }

    fn closed(&mut self, exit: Exit) {
        self.ready = None;
        self.exit_code = exit.code.unwrap_or(0);
        if matches!(self.handoff, Some(Stage::Withdrawing)) && self.exit_code == 0 {
            self.handoff = None;
        }
        say(format_args!(
            "子进程退出（code={} signal={} 存活 {:.1}s）",
            exit.code.map_or("null".into(), |code| code.to_string()),
            exit.signal.as_deref().unwrap_or("null"),
            self.started.elapsed().as_secs_f64()
        ));
        if let Some(session) = &mut self.session {
            session.exited(exit);
        }
        self.ended();
    }

    /// 入口或线路组件结束后决定下一步。停止和启动失败都要等全部子进程退出，才清理和应答。
    fn ended(&mut self) {
        if self.handoff.is_some() {
            self.exit_code = 1;
            if !self.stopping && self.pool.is_some() {
                return self.shutdown(Signal::TERM);
            }
        }
        if self.stopping || self.handoff.is_some() {
            if self.worker.is_none() && self.pool.is_none() {
                self.clean_up();
            }
            return;
        }
        self.exit_code = 0;
        self.restarts += 1;
        let delay = self.backoff.next(self.started.elapsed());
        say(format_args!("{}ms 后拉起（累计第 {} 次重启）", delay.as_millis(), self.restarts));
        if let Some(session) = &mut self.session {
            session.retry(delay, self.restarts);
        }
        self.restart = Some(Timer::after(delay));
    }

    fn stop(&mut self, reply: StopReply) {
        self.stop_reply = Some(reply);
        self.shutdown(Signal::TERM);
    }

    fn shutdown(&mut self, signal: Signal) {
        if self.stopping {
            return;
        }
        self.stopping = true;
        self.ready = None;
        self.restart = None;
        if let Some(session) = &mut self.session {
            session.stopping();
        }
        if self.worker.is_none() && self.pool.is_none() {
            return self.clean_up();
        }
        say(format_args!("收到 {}，转发给子进程并等待退出（不会再拉起）", signal_name(signal.as_raw())));
        if let Some(worker) = &self.worker {
            worker.signal(signal);
        }
        if let Some(pool) = self.pool.clone() {
            let events = self.events.clone();
            tokio::spawn(async move {
                let result = pool.stop().await;
                let _ = events.send(Event::PoolStopped(result)).await;
            });
        }
        self.force = Some(Timer::after(GRACE));
    }

    /// 停止宽限已过。线路组件有各自的强制结束期限，这里只处理入口。
    fn kill(&mut self) {
        self.force = None;
        if let Some(worker) = &self.worker {
            say(format_args!("子进程 {}ms 内没有退出，强制结束", GRACE.as_millis()));
            worker.signal(Signal::KILL);
        }
    }

    /// 入口和组件的监管任务已结束。清理失败不能当作确认停止。
    fn clean_up(&mut self) {
        self.stopping = true;
        if let Some(session) = &mut self.session {
            session.stopped();
        }
        if let Some(Err(fault)) = self.channel.take().map(Channel::close) {
            // 文件错误可能带有状态目录的绝对路径，对外只保留具体错误码。
            self.cleanup_error.get_or_insert_with(|| {
                fault.or_code("ERR_CONTROL").with_message("无法确认监管记录和控制通道已清理。").unknown()
            });
        }
        if let Some(fault) = &self.cleanup_error {
            self.exit_code = 1;
            say(format_args!("无法确认清理完成: {} {fault}", fault.code()));
        }
        match (self.stop_reply.take(), &self.cleanup_error) {
            (Some(StopReply::Command(caller)), Some(fault)) => caller.status(false, &fault.to_string()),
            (Some(StopReply::Command(caller)), None) => caller.status(true, "已停止"),
            (Some(StopReply::Desktop(stop)), Some(fault)) => stop.caller.fail(fault),
            (Some(StopReply::Desktop(stop)), None) => {
                let session = self.session.as_mut().expect("桌面停止请求来自现有会话");
                stop.caller.succeed(session.snapshot(stop.cursor.as_ref(), None));
            }
            (None, _) => {}
        }
        if let Some(parent) = self.parent.take() {
            if let Some(fault) = &self.cleanup_error {
                parent.sender.send(&LaunchReply::Error(LaunchError::cleanup(fault)));
            } else if let (Some(_), Some(session)) = (self.handoff.take(), &self.session) {
                let known = session.startup_error();
                let error = LaunchError::startup(known.unwrap_or("ERR_STARTUP"), known.is_none());
                parent.sender.send(&LaunchReply::Error(error));
            }
            self.connections.spawn(async move { parent.sender.flushed().await });
        }
        self.leave = Some(Timer::after(channel::LIMIT));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Role, Setup, testing::Directory};
    use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
    use serde_json::json;
    use wataru_config::Configuration;
    use wataru_transports::Components;

    fn prepared(directory: &Directory, parent: Option<Parent>) -> Supervisor {
        // `grep client` 会一直读标准输入，由用例决定入口何时退出。
        let kernel = Kernel { program: "grep".into(), directory: "/core".into(), identity: || Value::Null };
        let identity = Identity::desktop(&kernel, Role::Client, directory.path()).unwrap();
        let owner = Owner {
            request_id: "start".into(),
            route_id: "route".into(),
            config_revision: "v1".into(),
            supervisor_id: "supervisor".into(),
        };
        let channel = Channel::open(&identity.pid_file).unwrap();
        let base = Duration::from_secs(1);
        let config = Config { identity, args: vec![], restart_delay: base, max_delay: base };
        let components = Components::default();
        let setup = Setup { configuration: Configuration::local(), components, network_id: None };
        let session = Session::new(&kernel, &config.identity, owner, Work::Client(Box::new(setup))).unwrap();
        let mut supervisor = prepare(kernel, config, channel, Some(session), parent).0;
        // 没有需要停止的线路组件，停止的结果由用例直接给出。
        supervisor.pool = None;
        supervisor
    }

    /// 用例逐条交付积压的事件，最后才通知通道读尽。
    fn restarting(directory: &Directory) -> Supervisor {
        let mut supervisor = prepared(directory, None);
        supervisor.ended();
        supervisor.start();
        supervisor
    }

    /// 确认进程已经退出，但不替监管循环回收。模拟 select! 先选中消息或期限。
    fn exit_without_reaping(supervisor: &Supervisor) {
        let worker = supervisor.worker.as_ref().unwrap();
        let pid = Pid::from_raw(worker.pid().unwrap().cast_signed()).unwrap();
        worker.signal(Signal::KILL);
        waitid(WaitId::Pid(pid), WaitIdOptions::EXITED | WaitIdOptions::NOWAIT).unwrap();
    }

    fn listening() -> Event {
        Event::Worker(FromWorker::Listening(Listening {
            host: "127.0.0.1".into(),
            port: 57724,
            bound_address: "127.0.0.1".into(),
            bound_family: "IPv4".into(),
        }))
    }

    fn snapshot(supervisor: &mut Supervisor) -> mpsc::UnboundedReceiver<String> {
        let identity = &supervisor.config.identity;
        let request = json!({"entry": identity.entry, "pidFile": identity.pid_file, "action": "snapshot"});
        let (caller, replies) = Caller::observed("sample");
        supervisor.request(&format!("{request}\n"), caller);
        replies
    }

    #[tokio::test]
    async fn withdrawal_does_not_turn_a_known_startup_failure_into_an_unknown_exit() {
        let directory = Directory::new("launch-refusal");
        let ((_sender, mut replies), child) = ipc::pair().unwrap();
        let (sender, receiver) = ipc::adopt(child).unwrap();
        let mut supervisor = prepared(&directory, Some(Parent { sender, receiver }));
        supervisor.kernel.program = "false".into();
        supervisor.start();
        exited(&mut supervisor.worker).await;
        // 入口已退出，但末条诊断还在队列里。
        supervisor.claimed(Some(LaunchCommand::Withdraw));
        supervisor.handle(Event::Worker(FromWorker::StartupError { code: "EADDRINUSE".into() }));
        supervisor.handle(Event::Drained);
        assert_eq!(supervisor.exit_code, 1);
        let answer = replies.recv::<Value>().await;
        assert_eq!(answer, Some(json!({"error": {"code": "EADDRINUSE", "unknown": false}})));
    }

    #[tokio::test]
    async fn a_launch_cleanup_failure_identifies_the_actual_route() {
        let directory = Directory::new("launch-cleanup");
        let ((_sender, mut replies), child) = ipc::pair().unwrap();
        let (sender, receiver) = ipc::adopt(child).unwrap();
        let mut supervisor = prepared(&directory, Some(Parent { sender, receiver }));
        supervisor.start();
        supervisor.shutdown(Signal::TERM);
        let message = "无法确认内置 cloudflared 已全部退出。";
        let fault = Fault::new("ERR_CLOUDFLARE_CLEANUP", message).with_route("cf").unknown();
        supervisor.handle(Event::PoolStopped(Err(fault)));
        exited(&mut supervisor.worker).await;
        supervisor.handle(Event::Drained);
        assert_ne!(supervisor.exit_code, 0);
        let answer = replies.recv::<Value>().await.unwrap();
        assert_eq!(answer["error"]["unknown"], true);
        assert_eq!(answer["error"]["code"], "ERR_CLOUDFLARE_CLEANUP");
        assert_eq!(answer["error"]["routeID"], "cf");
        assert_eq!(answer["error"]["message"], message);
    }

    #[tokio::test]
    async fn an_unconfirmed_component_exit_is_not_a_successful_stop() {
        for desktop in [true, false] {
            let directory = Directory::new("cleanup");
            let mut supervisor = restarting(&directory);
            let (caller, mut replies) = Caller::observed("stop");
            supervisor.stop(if desktop {
                StopReply::Desktop(Stop { caller, cursor: None })
            } else {
                StopReply::Command(caller)
            });
            let fault = Fault::new("ERR_CLOUDFLARE_CLEANUP", "未确认回收").with_route("cf").unknown();
            supervisor.handle(Event::PoolStopped(Err(fault)));
            exited(&mut supervisor.worker).await;
            supervisor.handle(Event::Drained);
            assert_ne!(supervisor.exit_code, 0);
            let answer = replies.try_recv().unwrap();
            if desktop {
                let reply: Value = serde_json::from_str(&answer).unwrap();
                assert!(reply.get("data").is_none());
                assert_eq!(reply["error"]["unknown"], true);
                assert_eq!(reply["error"]["code"], "ERR_CLOUDFLARE_CLEANUP");
                assert_eq!(reply["error"]["routeID"], "cf");
            } else {
                assert_eq!(answer, "1 未确认回收");
            }
        }
    }

    #[tokio::test]
    async fn an_unreaped_worker_cannot_complete_the_handoff() {
        let directory = Directory::new("late-claim");
        let ((_sender, mut replies), child) = ipc::pair().unwrap();
        let (sender, receiver) = ipc::adopt(child).unwrap();
        let mut supervisor = prepared(&directory, Some(Parent { sender, receiver }));
        supervisor.start();
        supervisor.handle(listening());
        let Some(LaunchReply::Offer(offer)) = replies.recv().await else { panic!("没有提议") };
        supervisor.claimed(Some(LaunchCommand::Accept(offer)));
        let Some(Stage::Sampling(_, id)) = &supervisor.handoff else { panic!("没有请求首份采样") };
        let sample = Event::Worker(FromWorker::Metrics { id: id.clone(), metrics: json!({"seq": 1}) });
        supervisor.worker.as_ref().unwrap().messages.flushed().await;
        exit_without_reaping(&supervisor);
        supervisor.handle(sample);
        supervisor.handle(Event::Worker(FromWorker::StartupError { code: "EADDRINUSE".into() }));
        supervisor.handle(Event::Drained);
        let answer = replies.recv::<Value>().await;
        assert_eq!(answer, Some(json!({"error": {"code": "EADDRINUSE", "unknown": false}})));
        assert_eq!(supervisor.exit_code, 1);
        let answer: Value = serde_json::from_str(&snapshot(&mut supervisor).try_recv().unwrap()).unwrap();
        assert_eq!(answer["data"]["state"], "absent");
        let events = answer["data"]["events"].as_array().unwrap();
        assert!(!events.iter().any(|e| e["kind"] == "service.listening" || e["kind"] == "service.restarting"));
    }

    #[tokio::test]
    async fn status_cannot_report_an_unreaped_listener_as_running() {
        let directory = Directory::new("late-status");
        let mut supervisor = restarting(&directory);
        supervisor.handle(listening());
        let (caller, mut replies) = Caller::observed("status");
        exit_without_reaping(&supervisor);
        supervisor.request(&supervisor.config.identity.request("--status"), caller);
        assert!(replies.try_recv().unwrap().starts_with("1 尚未监听"));
        supervisor.handle(Event::Drained);
    }

    #[tokio::test]
    async fn a_restarted_worker_cannot_announce_listening_after_exit() {
        let directory = Directory::new("late-listen");
        let mut supervisor = restarting(&directory);
        exit_without_reaping(&supervisor);
        supervisor.handle(listening());
        assert!(!supervisor.status().contains("运行中"));
        supervisor.handle(Event::Worker(FromWorker::StartupError { code: "EADDRINUSE".into() }));
        supervisor.handle(Event::Drained);
        let answer: Value = serde_json::from_str(&snapshot(&mut supervisor).try_recv().unwrap()).unwrap();
        let state = &answer["data"];
        assert_eq!(state["state"], "backoff");
        let events = state["events"].as_array().unwrap();
        assert!(!events.iter().any(|e| e["kind"] == "service.listening"));
        assert!(events.iter().any(|e| e["kind"] == "service.failed" && e["code"] == "EADDRINUSE"));
    }

    #[tokio::test]
    async fn a_late_sample_waits_for_exit_diagnostics_and_retry() {
        let directory = Directory::new("late-sample");
        let mut supervisor = restarting(&directory);
        supervisor.handle(listening());
        let mut replies = snapshot(&mut supervisor);
        exit_without_reaping(&supervisor);
        exited(&mut supervisor.worker).await;
        supervisor.settle();
        supervisor.handle(Event::Worker(FromWorker::Metrics { id: "sample".into(), metrics: json!({"seq": 1}) }));
        assert!(matches!(replies.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        let event = json!({"kind": "tunnel.interrupted", "code": "ECONNRESET"});
        supervisor.handle(Event::Worker(FromWorker::Event { event: serde_json::from_value(event).unwrap() }));
        supervisor.handle(Event::Drained);
        let answer: Value = serde_json::from_str(&replies.try_recv().unwrap()).unwrap();
        let state = &answer["data"];
        assert_eq!(state["state"], "backoff");
        assert!(state.get("metrics").is_none() && state.get("boundPort").is_none());
        assert!(state["events"].as_array().unwrap().iter().any(|e| e["code"] == "ECONNRESET"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_sample_timeout_during_exit_cannot_report_a_dead_listener() {
        let directory = Directory::new("late-timeout");
        let mut supervisor = restarting(&directory);
        supervisor.handle(listening());
        let mut replies = snapshot(&mut supervisor);
        exit_without_reaping(&supervisor);
        let waiting = async {
            loop {
                requests_due(&mut supervisor.session).await;
                supervisor.expire_requests();
            }
        };
        assert!(wataru_base::clock::within(Duration::from_secs(4), waiting).await.is_none());
        assert!(matches!(replies.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        supervisor.shutdown(Signal::TERM);
        supervisor.handle(Event::Drained);
        let answer: Value = serde_json::from_str(&replies.try_recv().unwrap()).unwrap();
        assert_eq!(answer["data"]["state"], "absent");
    }

    #[test]
    fn repeated_fast_exits_double_the_delay_until_a_long_run_resets_it() {
        let (base, limit) = (Duration::from_secs(1), Duration::from_secs(30));
        let mut backoff = Backoff { base, limit, steps: 0 };
        let mut next = |lifetime| backoff.next(Duration::from_millis(lifetime)).as_secs();
        assert_eq!([0, 0, 0, 9_999, 0, 0].map(&mut next), [2, 4, 8, 16, 30, 30]);
        assert_eq!([10_000, 0, 0].map(&mut next), [1, 2, 4]);
        // 上限再高，也只按十次加倍计算。
        let mut unbounded = Backoff { base, limit: Duration::MAX, steps: 0 };
        let last = (0..20).map(|_| unbounded.next(Duration::ZERO)).last().unwrap();
        assert_eq!(last, base * 1024);
    }
}
