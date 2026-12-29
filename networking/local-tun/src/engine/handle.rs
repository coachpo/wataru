//! 引擎线程，以及协议栈向它提问的句柄。

use super::{
    config::Config,
    decider::{Action, Connection, Decider, Emit, Host, Report},
};
use serde_json::Value;
use std::{
    cell::RefCell,
    future::poll_fn,
    io,
    net::SocketAddr,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};
use tokio::{
    runtime::Builder,
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
};
use wataru_base::clock::{Tick, sleep, until};

/// 还没有开始处理的请求数上限，满了就拒绝。
pub const QUEUE: usize = 1024;
/// 同时处理的请求数上限。
pub const CONCURRENCY: usize = 256;
/// 单次请求的期限。
pub const DEADLINE: Duration = Duration::from_secs(15);

enum Request {
    Ask(Question, Tick),
    Report(Report),
}

/// 需要答复的请求。
enum Question {
    Tcp(Connection, oneshot::Sender<Action>),
    Dns(u64, Vec<u8>, oneshot::Sender<Option<Vec<u8>>>),
    Verify(u16, u16, oneshot::Sender<bool>),
}

/// 引擎的句柄，可以跨线程使用。全部句柄丢弃后，引擎线程结束。
#[derive(Clone)]
pub struct Engine {
    queue: mpsc::Sender<Request>,
    next: Arc<AtomicU64>,
    _attached: watch::Sender<()>,
}

/// 引擎线程的状态。发送的一方直接丢弃也算通知：`ready` 是没能就绪，`stopped` 是线程已经结束。
pub struct Thread {
    /// 配置、规则和订阅全部编译成功。
    pub ready: oneshot::Receiver<()>,
    /// 线程已经结束，归属查询助手也已经终止。
    pub stopped: oneshot::Receiver<()>,
}

impl Engine {
    /// 在独立的线程上启动引擎。`events` 在那个线程上调用。
    pub fn start(config: Config, events: impl Fn(Value) + Send + 'static) -> io::Result<(Self, Thread)> {
        let (queue, requests) = mpsc::channel(QUEUE);
        let (attached, detached) = watch::channel(());
        let (announce, ready) = oneshot::channel();
        let (alive, stopped) = oneshot::channel::<()>();
        thread::Builder::new().name("engine".into()).spawn(move || {
            // 最后才丢弃，此时运行时和它的子进程都已经结束。
            let _alive = alive;
            let Ok(runtime) = Builder::new_current_thread().enable_all().build_local(Default::default()) else {
                return;
            };
            runtime.block_on(run(config, Rc::new(events), requests, detached, announce));
        })?;
        let engine = Self { queue, next: Arc::new(AtomicU64::new(1)), _attached: attached };
        Ok((engine, Thread { ready, stopped }))
    }

    /// 判定一条新连接。同时返回请求号，报告拨号结果时使用。
    pub async fn tcp(&self, source: SocketAddr, target: SocketAddr) -> Option<(u64, Action)> {
        let id = self.id();
        let connection = Connection { id, source, target };
        Some((id, self.ask(|answer| Question::Tcp(connection, answer)).await?))
    }

    /// 应答一条发给虚拟解析器的查询。
    pub async fn dns(&self, query: &[u8]) -> Option<Vec<u8>> {
        let (id, query) = (self.id(), query.to_vec());
        self.ask(|answer| Question::Dns(id, query, answer)).await.flatten()
    }

    /// 端口 `port` 上已经接受本次连接的，是否就是控制台核实过的进程。`peer` 是连接在本端的端口。
    pub async fn verify(&self, port: u16, peer: u16) -> bool {
        self.ask(|answer| Question::Verify(port, peer, answer)).await.unwrap_or(false)
    }

    pub fn report(&self, report: Report) {
        let _ = self.queue.try_send(Request::Report(report));
    }

    fn id(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    async fn ask<T>(&self, question: impl FnOnce(oneshot::Sender<T>) -> Question) -> Option<T> {
        let (answer, wait) = oneshot::channel();
        let deadline = Tick::now() + DEADLINE;
        self.queue.try_send(Request::Ask(question(answer), deadline)).ok()?;
        until(deadline, wait).await?.ok()
    }
}

async fn run(
    config: Config,
    emit: Emit,
    mut requests: mpsc::Receiver<Request>,
    mut detached: watch::Receiver<()>,
    announce: oneshot::Sender<()>,
) {
    let Ok(decider) = Decider::new(&config, Host::system(&config), emit) else { return };
    let decider = Rc::new(decider);
    drop(config);
    // 先于任何事件：控制台要求就绪标志是输出的第一行。
    let _ = announce.send(());
    let mut running = JoinSet::new();
    loop {
        let full = running.len() == CONCURRENCY;
        tokio::select! {
            // 满载时不读请求队列，必须另行监听最后一个句柄的释放，不能等归属助手超时。
            _ = detached.changed(), if full => return,
            request = requests.recv(), if !full => match request {
                Some(Request::Report(report)) => decider.report(&report),
                Some(Request::Ask(question, deadline)) => question.start(&mut running, decider.clone(), deadline),
                None => return,
            },
            Some(_) = running.join_next() => {}
        }
    }
}

impl Question {
    fn start(self, running: &mut JoinSet<()>, decider: Rc<Decider>, deadline: Tick) {
        match self {
            Self::Tcp(connection, answer) => {
                serve(running, deadline, answer, async move |live| decider.tcp(connection, live).await)
            }
            Self::Dns(id, query, answer) => {
                serve(running, deadline, answer, async move |live| decider.dns(id, &query, live).await)
            }
            Self::Verify(port, peer, answer) => {
                serve(running, deadline, answer, async move |_| decider.verify(port, peer).await)
            }
        }
    }
}

/// 只为仍在等待的请求占用名额。排队、执行共用同一期限，取消优先于同时到达的结果。
fn serve<T: 'static>(
    running: &mut JoinSet<()>,
    deadline: Tick,
    answer: oneshot::Sender<T>,
    work: impl AsyncFnOnce(&dyn Fn() -> bool) -> T + 'static,
) {
    if answer.is_closed() || Tick::now() >= deadline {
        return;
    }
    running.spawn_local(async move {
        // 在同一次轮询内，规则编译等同步工作也可能跨过取消边界。
        let answer = RefCell::new(answer);
        let live = || !answer.borrow().is_closed() && Tick::now() < deadline;
        let result = tokio::select! {
            biased;
            () = poll_fn(|cx| answer.borrow_mut().poll_closed(cx)) => return,
            () = sleep(deadline.saturating_since(Tick::now())) => return,
            result = work(&live) => result,
        };
        if live() {
            let _ = answer.into_inner().send(result);
        }
    });
}
