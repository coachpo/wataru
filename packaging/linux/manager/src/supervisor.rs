//! 监管者：独占当前用户的状态目录，看管全部组件并应答管理命令。
//!
//! 所有操作（包括查询）按到达次序逐个执行，命令看到的总是前一个操作完成后的状态。组件的自动重启不经过
//! 这个队列。全部组件静止时监管者自行退出。

use crate::{
    control::{Action, Request, request},
    package::{Package, Role},
    service::{Component, Observation, Service},
    settings::Settings,
};
use serde::Serialize;
use serde_json::json;
use std::{collections::BTreeMap, env, process, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    select,
    signal::unix::{SignalKind, signal},
    sync::{mpsc, oneshot},
    task::JoinSet,
};
use wataru_base::{
    Fault, Result,
    clock::{sleep, within},
};
use wataru_process::{
    files::{create_dir, failed},
    instance::{Channel, clear_stale, read_pid},
    log::guard_panics,
};

/// 等待调用方继续发送请求的最长时间。
const REQUEST_LIMIT: Duration = Duration::from_secs(5);
/// 描述符耗尽时接受连接会立即反复失败，稍等再试。
const ACCEPT_RETRY: Duration = Duration::from_millis(50);

/// 一次操作的结果，也是管理命令的输出。
#[derive(Debug, Serialize)]
pub struct Report {
    /// 监管者的 PID。没有监管者，或它随这次操作退出时为空。
    pub manager: Option<u32>,
    pub components: BTreeMap<Role, Component>,
    pub errors: Vec<String>,
}

struct Operation {
    action: Action,
    role: Option<Role>,
    reply: oneshot::Sender<Result<Report>>,
}

#[derive(Clone)]
struct Operations(mpsc::UnboundedSender<Operation>);

impl Operations {
    /// 立即排队，返回的 future 等待结果。
    fn submit(&self, action: Action, role: Option<Role>) -> impl Future<Output = Result<Report>> + use<> {
        let (reply, result) = oneshot::channel();
        let _ = self.0.send(Operation { action, role, reply });
        // 监管者决定退出之后不再执行操作，排队中的操作连同应答通道一起丢弃。
        async { result.await.unwrap_or_else(|_| Err(Fault::plain("服务正在停止"))) }
    }
}

/// 启动所选组件（省略时为全部已启用的组件），监管到全部停止。
///
/// `report` 收到初次启动的结果；返回 `false` 表示没有人知道这个实例的存在，随即停止全部组件。
pub async fn serve(package: Package, role: Option<Role>, report: impl AsyncFnOnce(Report) -> bool) -> Result<()> {
    guard_panics();
    create_dir(&package.state)?;
    let pid_file = package.pid_file();
    if let Some(pid) = read_pid(&pid_file)? {
        let is_answered = async || Ok(request(&package, Action::Status, None).await?.is_some());
        clear_stale(&pid_file, pid, is_answered).await?;
    }
    let settings = Arc::new(Settings::load(&package)?);
    // 组件继承这个工作目录，不占住用户执行命令时所在的目录。
    env::set_current_dir(&package.state).map_err(failed("chdir", &package.state))?;
    // 先于发布 PID 登记，否则此间到达的信号会直接终止进程，留下失效记录。
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let channel = Channel::open(&pid_file)?;

    let package = Arc::new(package);
    let services = Role::ALL.map(|role| Service::new(role, package.clone(), settings.clone()));
    let (sender, mut queue) = mpsc::unbounded_channel();
    let operations = Operations(sender);
    let started = operations.submit(Action::Start, role);

    let supervise = async {
        let mut callers = JoinSet::new();
        let listen = async {
            loop {
                select! {
                    accepted = channel.accept() => match accepted {
                        Ok(stream) => _ = callers.spawn(converse(stream, package.clone(), operations.clone())),
                        Err(_) => sleep(ACCEPT_RETRY).await,
                    },
                    // 正在进行的启动先结束，再停止全部组件。重复的信号没有影响。
                    _ = interrupt.recv() => drop(operations.submit(Action::Stop, None)),
                    _ = terminate.recv() => drop(operations.submit(Action::Stop, None)),
                    Some(_) = callers.join_next() => {}
                }
            }
        };
        let (reply, mut last) = select! {
            last = operate(&services, &mut queue) => last,
            never = listen => never,
        };
        // 应答之前就撤下实例：命令返回后立即再次启动，不能遇到即将退出的监管者。
        let closed = channel.close();
        if let Err(fault) = &closed {
            last.errors.push(fault.to_string());
        }
        let _ = reply.send(Ok(last));
        // 已接入的调用方都会得到答复，之后才能退出。
        drop(queue);
        while callers.join_next().await.is_some() {}
        closed
    };
    let hand_over = async {
        if let Ok(first) = started.await
            && !report(first).await
        {
            drop(operations.submit(Action::Stop, None));
        }
    };
    tokio::join!(supervise, hand_over).0
}

/// 逐个执行操作，直到没有组件在运行。最后一次操作的应答留给调用者，它要先释放实例。
async fn operate(
    services: &[Service; 3],
    queue: &mut mpsc::UnboundedReceiver<Operation>,
) -> (oneshot::Sender<Result<Report>>, Report) {
    loop {
        let Operation { action, role, reply } = queue.recv().await.expect("监管者自己持有发送端");
        let mut report = apply(services, action, role).await;
        if !services.iter().any(Service::is_active) {
            report.manager = None;
            return (reply, report);
        }
        let _ = reply.send(Ok(report));
    }
}

async fn apply(services: &[Service; 3], action: Action, role: Option<Role>) -> Report {
    let selected: Vec<_> =
        services.iter().filter(|service| role.map_or(service.is_enabled(), |role| service.role == role)).collect();
    if matches!(action, Action::Stop | Action::Restart) {
        let stopping: Vec<_> = selected.iter().map(|service| service.stop()).collect();
        for stopped in stopping {
            stopped.await.expect("组件任务与监管者同寿命");
        }
    }
    let mut errors = Vec::new();
    if matches!(action, Action::Start | Action::Restart) {
        for service in selected {
            if let Err(fault) = service.start().await {
                errors.push(fault.to_string());
                // 没有出口，其他组件只是空转。
                if service.role == Role::Server {
                    break;
                }
            }
        }
    }
    Report { manager: Some(process::id()), components: snapshot(services, role).await, errors }
}

async fn snapshot(services: &[Service; 3], role: Option<Role>) -> BTreeMap<Role, Component> {
    async fn inspect(service: &Service, role: Option<Role>) -> Option<Observation<'_>> {
        let selected = role.is_none_or(|role| service.role == role);
        if selected { Some(service.inspect().await) } else { None }
    }
    let [server, uu, cloudflare] = services;
    let (server, uu, cloudflare) = tokio::join!(inspect(server, role), inspect(uu, role), inspect(cloudflare, role));
    // 监管者只有一个线程。此后不再让出执行权，自动重启就不会插入各组件的取样之间。
    [server, uu, cloudflare].into_iter().flatten().map(Observation::snapshot).collect()
}

/// 应答一个管理命令。请求与应答都以关闭写方向结束。
async fn converse(mut stream: UnixStream, package: Arc<Package>, operations: Operations) {
    let mut text = Vec::new();
    loop {
        match within(REQUEST_LIMIT, stream.read_buf(&mut text)).await {
            Some(Ok(0)) => break,
            Some(Ok(_)) => {}
            // 对端中途断开，或一直不结束请求。
            Some(Err(_)) | None => return,
        }
    }
    let result = match Request::accept(&package, &text) {
        Ok((action, role)) => operations.submit(action, role).await,
        Err(fault) => Err(fault),
    };
    let answer = match result {
        Ok(report) => json!(report),
        Err(fault) => json!({ "error": fault.message }),
    };
    let _ = stream.write_all(answer.to_string().as_bytes()).await;
    let _ = stream.shutdown().await;
}
