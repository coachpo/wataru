//! 单个组件的启停与自动恢复。
//!
//! 每个组件由一个任务独占，启动、退避和停止就是它执行到哪一步。停止请求会丢弃正在等待的步骤，
//! 因此旧的检查或退避不可能在停止之后再拉起进程。

use crate::{
    check::check,
    package::{Package, Role},
    settings::Settings,
    uu,
    worker::{Event, Exit, Listening, Worker},
};
use serde::Serialize;
use serde_json::Value;
use std::{
    future::pending,
    pin::pin,
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::{
    select,
    sync::{mpsc, oneshot, watch},
};
use wataru_base::{
    Fault, Result,
    clock::{Tick, Timer, iso, sleep},
};
use wataru_transports::cloudflare::connector::edge_ready;

/// 从派生进程算起，超过此时长仍未就绪则强制结束。
const STARTUP_LIMIT: Duration = Duration::from_secs(15);
/// 存活不到此时长就退出，按连续失败延长下次重启的等待。
const FAST_EXIT: Duration = Duration::from_secs(10);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const MAX_BACKOFF_STEPS: u32 = 5;
const POLL: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Disabled,
    Stopped,
    Starting,
    /// 出口已监听。
    Listening,
    /// 其他组件已就绪。
    Running,
    Backoff,
    /// 由用户启动时失败，不自动重试。
    Failed,
}

/// 组件的对外状态。字段名和取值是命令输出的契约。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Component {
    pub enabled: bool,
    pub state: State,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub restarts: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_exit: Option<Exit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listening: Option<Listening>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(flatten)]
    pub details: Option<Details>,
    #[serde(skip)]
    metrics_port: Option<u16>,
}

/// 向运行中的组件查询到的内容。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Details {
    Account(Value),
    StatusError(String),
    EdgeReady(Option<bool>),
}

impl Component {
    /// 没有运行的组件。
    pub fn idle(enabled: bool) -> Self {
        Self {
            enabled,
            state: if enabled { State::Stopped } else { State::Disabled },
            pid: None,
            restarts: 0,
            last_exit: None,
            retry_at: None,
            listening: None,
            error: None,
            details: None,
            metrics_port: None,
        }
    }
}

enum Command {
    Start(oneshot::Sender<Result<()>>),
    Stop(oneshot::Sender<()>),
}

/// 一个组件的句柄。
pub struct Service {
    pub role: Role,
    package: Arc<Package>,
    settings: Arc<Settings>,
    component: watch::Receiver<Component>,
    commands: mpsc::UnboundedSender<Command>,
}

/// 只记录异步查询的结果和归属，等所有组件都查完后再读取进程状态。
pub struct Observation<'a> {
    service: &'a Service,
    pid: Option<u32>,
    restarts: u32,
    details: Option<Details>,
}

impl Observation<'_> {
    pub fn snapshot(self) -> (Role, Component) {
        let role = self.service.role;
        let mut current = self.service.component.borrow().clone();
        // 操作按序执行，查询期间只有自动重启会换代。即使复用了 PID，重启次数也不同。
        if (current.pid, current.restarts) == (self.pid, self.restarts) {
            current.details = self.details;
        } else if role == Role::Cloudflare && current.pid.is_some() {
            current.details = Some(Details::EdgeReady(None));
        }
        (role, current)
    }
}

impl Service {
    pub fn new(role: Role, package: Arc<Package>, settings: Arc<Settings>) -> Self {
        let (component, view) = watch::channel(Component::idle(settings.enabled(role)));
        let (commands, inbox) = mpsc::unbounded_channel();
        let keeper = Keeper { role, package: package.clone(), settings: settings.clone(), component, commands: inbox };
        tokio::spawn(keeper.run());
        Self { role, package, settings, component: view, commands }
    }

    pub fn is_enabled(&self) -> bool {
        self.component.borrow().enabled
    }

    /// 有进程、在启动或等待重启。
    pub fn is_active(&self) -> bool {
        !matches!(self.component.borrow().state, State::Disabled | State::Stopped | State::Failed)
    }

    /// 启动并等到就绪。已在运行、启动或等待重启时直接成功，要立即重试须先停止。
    pub async fn start(&self) -> Result<()> {
        if !self.is_enabled() {
            return Err(Fault::plain(format!("{} 未启用，请先运行 wataru setup", self.role)));
        }
        let (done, started) = oneshot::channel();
        let _ = self.commands.send(Command::Start(done));
        started.await.expect("组件任务与监管者同寿命")
    }

    /// 要求停止，返回的信号在进程完全退出后完成。
    pub fn stop(&self) -> oneshot::Receiver<()> {
        let (done, stopped) = oneshot::channel();
        let _ = self.commands.send(Command::Stop(done));
        stopped
    }

    pub async fn inspect(&self) -> Observation<'_> {
        let (pid, restarts, metrics_port) = {
            let component = self.component.borrow();
            (component.pid, component.restarts, component.metrics_port)
        };
        let details = match self.role {
            Role::Uu if pid.is_some() => Some(match uu::status(&self.package, &self.settings).await {
                Ok(account) => Details::Account(account),
                Err(fault) => Details::StatusError(fault.to_string()),
            }),
            Role::Cloudflare if pid.is_some() => Some(Details::EdgeReady(match metrics_port {
                Some(port) => edge_ready(port).await,
                None => None,
            })),
            _ => None,
        };
        Observation { service: self, pid, restarts, details }
    }
}

/// 一次启动尝试的结局。
enum Outcome {
    /// 就绪之前失败。
    Failed(Fault),
    /// 就绪之后退出，附从派生算起的存活时长。
    Exited(Duration),
    Stopped(oneshot::Sender<()>),
}

/// 等待启动结果的调用方。自动重启时没有。
type Caller = Option<oneshot::Sender<Result<()>>>;

struct Keeper {
    role: Role,
    package: Arc<Package>,
    settings: Arc<Settings>,
    component: watch::Sender<Component>,
    commands: mpsc::UnboundedReceiver<Command>,
}

impl Keeper {
    async fn run(mut self) {
        while let Some(command) = self.commands.recv().await {
            let stopped = match command {
                Command::Start(done) => self.keep(Some(done)).await,
                Command::Stop(done) => Some(done),
            };
            if let Some(stopped) = stopped {
                let rest = Component::idle(self.component.borrow().enabled);
                self.component.send_modify(|component| {
                    *component =
                        Component { restarts: component.restarts, last_exit: component.last_exit.take(), ..rest };
                });
                let _ = stopped.send(());
            }
        }
    }

    /// 从启动保持运行到停止，返回等待停止的调用方。
    ///
    /// 首次启动失败就此结束；就绪过一次之后，退出和重启失败都按退避再试，次数不限。
    async fn keep(&mut self, mut caller: Caller) -> Option<oneshot::Sender<()>> {
        let mut backoff = Backoff::default();
        loop {
            let lifetime = match self.attempt(&mut caller).await {
                Outcome::Stopped(stopped) => return Some(stopped),
                Outcome::Exited(lifetime) => lifetime,
                Outcome::Failed(fault) => {
                    self.component.send_modify(|component| {
                        component.state = State::Failed;
                        component.error = Some(fault.to_string());
                    });
                    if let Some(caller) = caller.take() {
                        let _ = caller.send(Err(fault));
                        return None;
                    }
                    Duration::ZERO
                }
            };
            let delay = backoff.next(lifetime);
            self.component.send_modify(|component| {
                component.state = State::Backoff;
                component.retry_at = Some(iso(SystemTime::now() + delay));
            });
            select! {
                biased;
                stopped = stop_requested(&mut self.commands) => return Some(stopped),
                () = sleep(delay) => {}
            }
            self.component.send_modify(|component| {
                component.retry_at = None;
                component.restarts += 1;
            });
        }
    }

    /// 检查、派生并看管一代进程。
    async fn attempt(&mut self, caller: &mut Caller) -> Outcome {
        let Self { role, package, settings, component, commands } = self;
        component.send_modify(|component| {
            component.state = State::Starting;
            component.error = None;
        });
        let prepared = select! {
            biased;
            stopped = stop_requested(commands) => {
                answer(caller);
                return Outcome::Stopped(stopped);
            }
            prepared = prepare(package, settings, *role) => prepared,
        };
        let mut worker = match prepared.and_then(|()| Worker::spawn(package, settings, *role)) {
            Ok(worker) => worker,
            Err(fault) => return Outcome::Failed(fault),
        };
        component.send_modify(|component| component.pid = worker.pid());

        let started = Tick::now();
        // 只在等待就绪时存在。到期之后才出现的就绪信号不再有效。
        let mut limit = Some(Timer::after(STARTUP_LIMIT));
        let mut polled = pin!(poll_ready(package, settings, *role));
        let mut ready = false;
        let (exit, stopped) = loop {
            let listening = select! {
                biased;
                event = worker.next() => match event {
                    Event::Listening(listening) => Some(listening),
                    Event::Started => None,
                    Event::Metrics(port) => {
                        component.send_modify(|component| component.metrics_port = Some(port));
                        continue;
                    }
                    Event::Refused(reason) => {
                        component.send_modify(|component| component.error = Some(reason.to_owned()));
                        continue;
                    }
                    Event::Exited(exit) => break (exit, None),
                },
                stopped = stop_requested(commands) => break (worker.stop().await, Some(stopped)),
                () = &mut polled, if limit.is_some() => None,
                () = expired(&mut limit) => {
                    limit = None;
                    component.send_modify(|component| component.error = Some("等待服务启动超时".to_owned()));
                    worker.kill();
                    continue;
                }
            };
            if limit.take().is_some() {
                ready = true;
                component.send_modify(|component| {
                    component.state = if listening.is_some() { State::Listening } else { State::Running };
                    component.listening = listening;
                });
                answer(caller);
            }
        };
        let mut error = None;
        component.send_modify(|component| {
            component.pid = None;
            component.listening = None;
            component.metrics_port = None;
            component.last_exit = Some(exit);
            error.clone_from(&component.error);
        });
        match stopped {
            Some(stopped) => {
                answer(caller);
                Outcome::Stopped(stopped)
            }
            None if ready => Outcome::Exited(started.elapsed()),
            None => Outcome::Failed(Fault::plain(
                error.unwrap_or_else(|| format!("{role} 启动失败，详见 {}", package.log(*role).display())),
            )),
        }
    }
}

async fn expired(timer: &mut Option<Timer>) {
    match timer {
        Some(timer) => timer.expired().await,
        None => pending().await,
    }
}

/// 启动有了结论：已就绪，或在就绪之前被要求停止。
fn answer(caller: &mut Caller) {
    if let Some(caller) = caller.take() {
        let _ = caller.send(Ok(()));
    }
}

/// 等到要求停止，期间的启动请求直接成功。
async fn stop_requested(commands: &mut mpsc::UnboundedReceiver<Command>) -> oneshot::Sender<()> {
    loop {
        match commands.recv().await {
            Some(Command::Stop(done)) => return done,
            Some(Command::Start(done)) => _ = done.send(Ok(())),
            None => pending().await,
        }
    }
}

async fn prepare(package: &Package, settings: &Settings, role: Role) -> Result<()> {
    check(package, settings, role).await?;
    if role == Role::Uu && uu::is_running(package, settings).await? {
        return Err(Fault::plain("账号已有 uu-host 实例；请先停止原实例，不会接管已有进程"));
    }
    Ok(())
}

/// 等到 `uu-host` 登记为账号的实例，未登录时同样算就绪。其他组件自己报告就绪。
async fn poll_ready(package: &Package, settings: &Settings, role: Role) {
    if role != Role::Uu {
        return pending().await;
    }
    // 状态套接字尚未建立时查询会失败。进程退出和启动期限会结束这里的等待。
    while !uu::is_running(package, settings).await.unwrap_or(false) {
        sleep(POLL).await;
    }
}

/// 连续快速退出的次数，决定下次重启之前等待多久。
#[derive(Default)]
struct Backoff(u32);

impl Backoff {
    /// `lifetime` 是刚结束的一代从派生算起的存活时长，没有就绪时为零。
    fn next(&mut self, lifetime: Duration) -> Duration {
        self.0 = if lifetime >= FAST_EXIT { 0 } else { (self.0 + 1).min(MAX_BACKOFF_STEPS) };
        (Duration::from_secs(1) * 2u32.pow(self.0)).min(MAX_BACKOFF)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Sandbox;
    use std::fs;
    use tokio::time::Instant;
    use wataru_base::clock::within;

    /// 就绪后一直运行，收到 SIGTERM 即退出。
    const STEADY: &str = "trap 'exit 0' TERM\necho 'Starting tunnel tunnelID=1' >&2\nwhile :; do sleep 0.02; done";

    impl Sandbox {
        /// 以 sh 脚本充当 cloudflared 的服务。
        fn connector(&self, script: &str) -> Service {
            self.component("cloudflared", script);
            Service::new(Role::Cloudflare, self.package.clone(), Arc::new(self.connector_settings()))
        }
    }

    impl Service {
        async fn snapshot(&self) -> Component {
            self.inspect().await.snapshot().1
        }

        fn state(&self) -> State {
            self.component.borrow().state
        }

        async fn until(&self, reached: impl Fn(&Component) -> bool) -> Component {
            let mut component = self.component.clone();
            let found = within(Duration::from_secs(60), component.wait_for(reached)).await;
            found.expect("组件没有进入预期状态").unwrap().clone()
        }
    }

    #[test]
    fn repeated_fast_exits_wait_longer_until_a_long_run_resets_them() {
        let mut backoff = Backoff::default();
        let mut next = |lifetime| backoff.next(Duration::from_millis(lifetime)).as_secs();
        assert_eq!([0, 0, 0, 9_999, 0, 0, 0].map(&mut next), [2, 4, 8, 16, 30, 30, 30]);
        assert_eq!([10_000, 60_000, 0, 0].map(&mut next), [1, 1, 2, 4]);
    }

    #[tokio::test]
    async fn starting_twice_keeps_the_same_process() {
        let sandbox = Sandbox::new();
        let service = sandbox.connector(STEADY);
        assert!(!service.is_active());
        service.start().await.unwrap();
        let first = service.snapshot().await;
        assert_eq!((first.state, first.restarts), (State::Running, 0));
        assert!(matches!(first.details, Some(Details::EdgeReady(None))));
        service.start().await.unwrap();
        assert_eq!(service.snapshot().await.pid, first.pid);
        service.stop().await.unwrap();
        let stopped = service.snapshot().await;
        assert_eq!((stopped.state, stopped.pid, stopped.last_exit.unwrap().code), (State::Stopped, None, Some(0)));
        assert!(!service.is_active() && stopped.details.is_none());
    }

    #[tokio::test]
    async fn a_failure_before_ready_is_final_and_explained() {
        let sandbox = Sandbox::new();
        let service = sandbox.connector("exit 3");
        let expected = format!("cloudflare 启动失败，详见 {}", sandbox.package.log(Role::Cloudflare).display());
        assert_eq!(service.start().await.unwrap_err().to_string(), expected);
        let failed = service.snapshot().await;
        assert_eq!((failed.state, failed.error, failed.retry_at), (State::Failed, Some(expected), None));
        assert_eq!(failed.last_exit.unwrap().code, Some(3));
        assert!(!service.is_active());
        // 没有结尾换行的最后一行同样有效。
        sandbox.component("cloudflared", "printf 'Provided Tunnel token is not valid.' >&2; exit 1");
        assert_eq!(service.start().await.unwrap_err().to_string(), "Cloudflare 连接器令牌格式错误");
        assert!(fs::read_to_string(sandbox.package.log(Role::Cloudflare)).unwrap().contains("not valid.\n"));
        // 停止清除上次的失败。
        service.stop().await.unwrap();
        let stopped = service.snapshot().await;
        assert_eq!((stopped.state, stopped.error), (State::Stopped, None));
    }

    #[tokio::test(start_paused = true)]
    async fn a_component_that_never_reports_ready_is_killed() {
        let sandbox = Sandbox::new();
        let service = sandbox.connector("trap '' TERM\nwhile :; do sleep 0.02; done");
        let began = Instant::now();
        assert_eq!(service.start().await.unwrap_err().to_string(), "等待服务启动超时");
        assert_eq!(began.elapsed(), STARTUP_LIMIT);
        let failed = service.snapshot().await;
        assert_eq!((failed.state, failed.pid), (State::Failed, None));
        assert_eq!(failed.last_exit.unwrap().signal.as_deref(), Some("SIGKILL"));
    }

    #[tokio::test]
    async fn a_component_that_ignores_the_request_to_stop_is_killed() {
        let sandbox = Sandbox::new();
        let service =
            sandbox.connector("trap '' TERM\necho 'Starting tunnel tunnelID=1' >&2\nwhile :; do sleep 0.02; done");
        service.start().await.unwrap();
        tokio::time::pause();
        let began = Instant::now();
        service.stop().await.unwrap();
        assert_eq!(began.elapsed().as_secs(), 7);
        assert_eq!(service.snapshot().await.last_exit.unwrap().signal.as_deref(), Some("SIGKILL"));
    }

    #[tokio::test]
    async fn an_exit_after_ready_is_retried_even_when_it_succeeded() {
        let sandbox = Sandbox::new();
        let service = sandbox.connector(
            "echo 'Starting metrics server on 127.0.0.1:9/metrics' >&2\necho 'Starting tunnel tunnelID=1' >&2",
        );
        service.start().await.unwrap();
        let waiting = service.until(|component| component.state == State::Backoff).await;
        assert_eq!(waiting.last_exit.unwrap().code, Some(0));
        // 端口属于已经退出的这一代，不能留给下一代查询。
        assert_eq!((waiting.pid, waiting.metrics_port), (None, None));
        assert!(waiting.retry_at.is_some() && service.is_active());
        // 等待期间再次启动不会提前拉起。
        service.start().await.unwrap();
        assert_eq!(service.state(), State::Backoff);
        let pending_report = service.inspect().await;

        // 检查不通过时继续等待，恢复之后自行启动。
        let token = sandbox.path("connector.token");
        fs::remove_file(&token).unwrap();
        tokio::time::pause();
        let began = Instant::now();
        let failed = service.until(|component| (component.restarts, component.state) == (3, State::Backoff)).await;
        assert!(failed.error.unwrap().starts_with("ENOENT"));
        // 首次等待的 2 秒已经过去一部分，之后依次是 4 秒和 8 秒。
        assert!((12..=14).contains(&began.elapsed().as_secs()), "{:?}", began.elapsed());
        sandbox.component("cloudflared", STEADY);
        fs::write(&token, "synthetic").unwrap();
        service.until(|component| component.state == State::Starting).await;
        tokio::time::resume();
        let recovered = service.until(|component| component.state == State::Running).await;
        assert_eq!((recovered.restarts, recovered.error, recovered.retry_at), (4, None, None));
        // 若汇总时连接器已经恢复，报告新进程，尚未查过的就绪状态为 null。
        let (_, current) = pending_report.snapshot();
        assert_eq!(current.pid, recovered.pid);
        assert!(matches!(current.details, Some(Details::EdgeReady(None))));
        service.stop().await.unwrap();
    }

    #[tokio::test]
    async fn stopping_wins_over_a_start_that_is_still_checking() {
        let sandbox = Sandbox::new();
        sandbox
            .component("uu-host", "while [ ! -e \"$0.gate\" ]; do sleep 0.02; done\necho '{\"session\":\"stopped\"}'");
        let mut settings = sandbox.settings();
        settings.set("uu", true);
        let service = Service::new(Role::Uu, sandbox.package.clone(), Arc::new(settings));
        let start = service.start();
        let stop = async {
            service.until(|component| component.state == State::Starting).await;
            service.stop().await.unwrap();
        };
        // 被撤回的启动不算失败，也不会在之后拉起进程。
        assert!(tokio::join!(start, stop).0.is_ok());
        fs::write(sandbox.package.bin("uu-host.gate"), "").unwrap();
        tokio::task::yield_now().await;
        assert_eq!(service.state(), State::Stopped);
        assert!(!sandbox.package.log(Role::Uu).exists());
    }

    #[tokio::test]
    async fn an_answer_from_a_process_that_is_gone_is_dropped() {
        // `status` 在 hold 存在期间不作答，`run` 见到 quit 就退出。
        let script = r#"
case "$1" in
check-config) echo '{}' ;;
status)
  if [ -e "$0.hold" ]; then : > "$0.asked"; while [ -e "$0.hold" ]; do sleep 0.02; done; fi
  if [ -e "$0.up" ]; then echo '{"session":"ready"}'; else echo '{"session":"stopped"}'; fi ;;
run) : > "$0.up"; while [ ! -e "$0.quit" ]; do sleep 0.02; done ;;
esac"#;
        let sandbox = Sandbox::new();
        sandbox.component("uu-host", script);
        let mut settings = sandbox.settings();
        settings.set("uu", true);
        let service = Service::new(Role::Uu, sandbox.package.clone(), Arc::new(settings));
        let mark = |name: &str| sandbox.package.bin(&format!("uu-host.{name}"));
        service.start().await.unwrap();
        assert!(
            matches!(service.snapshot().await.details, Some(Details::Account(account)) if account["session"] == "ready")
        );

        fs::write(mark("hold"), "").unwrap();
        let replace = async {
            while !mark("asked").exists() {
                sleep(Duration::from_millis(5)).await;
            }
            fs::write(mark("quit"), "").unwrap();
            service.until(|component| component.state == State::Backoff).await;
            fs::remove_file(mark("hold")).unwrap();
        };
        let (snapshot, ()) = tokio::join!(service.snapshot(), replace);
        assert_eq!((snapshot.state, snapshot.pid), (State::Backoff, None));
        assert!(snapshot.details.is_none());
        service.stop().await.unwrap();
    }

    #[tokio::test]
    async fn a_disabled_component_cannot_be_started() {
        let sandbox = Sandbox::new();
        let service = Service::new(Role::Uu, sandbox.package.clone(), Arc::new(sandbox.settings()));
        assert_eq!(service.start().await.unwrap_err().to_string(), "uu 未启用，请先运行 wataru setup");
        service.stop().await.unwrap();
        assert_eq!(service.state(), State::Disabled);
    }
}
