//! 桌面启动交接：控制台一侧的 [`launch`]，以及它派生的监管进程 [`hosted`]。

use crate::{
    Kernel, Role,
    cli::STARTUP_LIMIT,
    instance::{Identity, resolve},
    messages::{Claim, LaunchCommand, LaunchError, LaunchReply},
    session::Owner,
    supervisor::{Config, Desktop, Parent, supervise},
    work::Work,
};
use rustix::process::setsid;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs::{DirBuilder, File, OpenOptions},
    io,
    os::{
        fd::OwnedFd,
        unix::fs::{DirBuilderExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    process::{Child, Command},
    select,
};
use uuid::Uuid;
use wataru_base::{
    Abort, Fault, Result,
    clock::{Timer, within},
    config::file_fault,
};
use wataru_process::ipc;

/// 入口与线路并行停止，最长为组件宽限 4.5 秒加失联回收 10 秒，之后还有控制通道 8 秒和日志收尾。
const STOP_GRACE: Duration = Duration::from_secs(24);
const REAP_LIMIT: Duration = Duration::from_secs(1);

/// 一次桌面启动。三个标识随实例一起报告，供控制台核对归属。
pub struct Launch {
    pub state_dir: PathBuf,
    pub request_id: String,
    /// 默认出口所选的线路。本机直连和出口角色没有线路，为空串。
    pub route_id: String,
    pub config_revision: String,
    pub work: Work,
}

/// 经父子通道交给监管进程的启动资料，不出现在命令行和环境变量中。
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Start {
    state_dir: String,
    #[serde(rename = "requestID")]
    request_id: String,
    #[serde(rename = "routeID")]
    route_id: String,
    config_revision: String,
    work: Work,
}

pub fn cancelled() -> Fault {
    Fault::aborted("操作已取消")
}

/// 创建本次独占的监管进程，返回已监听实例的快照。
///
/// 只有监管进程确认交接后才算成功，此后它独立运行。取消、超时或核对不符时只收回本次派生的进程；
/// 无法确认清理完成时返回结果未知的错误。实例继承调用方的环境变量，其中的 `TUNNEL_*` 会成为出口
/// 参数的默认值，不应生效的须由调用方事先清除。
pub async fn launch(kernel: &Kernel, launch: Launch, signal: &Abort) -> Result<Value> {
    if signal.is_aborted() {
        return Err(cancelled());
    }
    let Launch { state_dir, request_id, route_id, config_revision, work } = launch;
    if request_id.is_empty() || config_revision.is_empty() {
        return Err(Fault::new("ERR_CONFIG", "缺少启动请求或配置标识"));
    }
    if work.route_id()? != route_id {
        return Err(Fault::new("ERR_CONFIG", "启动线路与所选线路不一致"));
    }
    let state_dir = resolve(state_dir)?;
    let log = open_log(&state_dir, work.role())?;
    let ((sender, mut receiver), channel) = ipc::pair()?;
    let mut child = spawn(kernel, &state_dir, channel, log).map_err(|_| startup("无法启动监管进程"))?;
    let start =
        Start { state_dir: state_dir.to_string_lossy().into_owned(), request_id, route_id, config_revision, work };
    sender.send(&start);

    let mut limit = Timer::after(STARTUP_LIMIT);
    let mut offer: Option<Claim> = None;
    let cause = loop {
        let reply = select! {
            biased;
            // 即使最终应答已经缓冲，撤销也必须先收回本次监管者，不能按可能过期的快照停止。
            _ = signal.aborted() => break Failure::Withdraw(cancelled()),
            reply = receiver.recv() => reply,
            () = limit.expired() => {
                let late = Fault::timed_out("等待后台启动超时");
                break Failure::Withdraw(if offer.is_some() { late.unknown() } else { late });
            }
        };
        match reply {
            Some(LaunchReply::Offer(claim)) if offer.is_none() && claim.request_id == start.request_id => {
                sender.send(&LaunchCommand::Accept(claim.clone()));
                offer = Some(claim);
            }
            Some(LaunchReply::Data(data))
                if offer.as_ref().is_some_and(|offer| start.matches(offer, &data))
                    && matches!(child.try_wait(), Ok(None)) =>
            {
                return Ok(data);
            }
            Some(LaunchReply::Error(error)) => break Failure::Reported(error),
            _ => break Failure::Withdraw(unconfirmed()),
        }
    };
    Err(reclaim(child, sender, receiver, cause).await)
}

pub enum Failure {
    /// 尚未收到失败回执，主动撤销本次启动。
    Withdraw(Fault),
    /// 监管者已经报告了失败原因，正常会以 1 退出。
    Reported(LaunchError),
}

/// 失败和撤销都要等本次监管者退出。通道和进程可以先后关闭，两者共用一个期限。
pub async fn reclaim(mut child: Child, sender: ipc::Sender, mut receiver: ipc::Receiver, mut cause: Failure) -> Fault {
    if matches!(cause, Failure::Withdraw(_)) {
        sender.send(&LaunchCommand::Withdraw);
    }
    let cleanup = async {
        // 迟到的成功不能抵消撤销，但清理失败要覆盖取消和超时。
        while let Some(reply) = receiver.recv().await {
            if let LaunchReply::Error(error) = reply {
                cause = Failure::Reported(error);
            }
        }
        child.wait().await
    };
    let status = match within(STOP_GRACE, cleanup).await {
        Some(result) => result.ok(),
        None => {
            // 只用本次派生的进程句柄。强制回收不能证明线路组件和归属记录都已清理。
            let _ = child.start_kill();
            let _ = within(REAP_LIMIT, child.wait()).await;
            None
        }
    };
    match (cause, status) {
        (Failure::Withdraw(fault), Some(status)) if status.success() => fault,
        (Failure::Reported(error), Some(status)) if status.code() == Some(1) => error.into_fault(),
        (Failure::Reported(error), _) => error.into_fault().unknown(),
        _ => unconfirmed(),
    }
}

/// 状态目录和日志只对当前用户可见。
fn open_log(state_dir: &Path, role: Role) -> Result<File> {
    let log = state_dir.join(format!("{}.log", role.name()));
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(state_dir)
        .and_then(|()| OpenOptions::new().append(true).create(true).mode(0o600).open(&log))
        .map_err(|error| file_fault(&error, &log.to_string_lossy()))
}

/// 派生监管进程。返回时本进程不再持有通道的另一端，监管进程退出后才能读到断开。
fn spawn(kernel: &Kernel, state_dir: &Path, channel: OwnedFd, log: File) -> io::Result<Child> {
    let mut command = Command::new(&kernel.program);
    // 监管进程会长期运行，不能占住控制台当前所在的目录。
    command.arg("supervise").current_dir(state_dir);
    command.stdin(channel).stdout(log.try_clone()?).stderr(log).env(ipc::ENV, "stdin");
    command.spawn()
}

/// 无法确定实例是否仍在运行，调用方要先核对。
fn startup(message: &'static str) -> Fault {
    Fault::new("ERR_STARTUP", message).unknown()
}

fn unconfirmed() -> Fault {
    startup("无法确认监听结果")
}

impl Start {
    /// 最终应答是否就是认领的那一代。
    fn matches(&self, offer: &Claim, data: &Value) -> bool {
        data["state"] == "listening"
            && data["requestID"] == self.request_id
            && data["runID"] == offer.run_id
            && data["supervisorID"] == offer.supervisor_id
            && data["routeID"] == self.route_id
            && data["configRevision"] == self.config_revision
    }
}

/// 监管进程的主体。启动资料只从父通道接收，不能由命令行或环境变量开启。
pub async fn hosted(kernel: Kernel) -> Result<i32> {
    let mut parent = Parent::inherited()?.ok_or_else(|| Fault::plain("监管进程只能由控制台启动"))?;
    // 脱离控制台的会话，界面退出后继续运行。
    setsid().map_err(io::Error::from)?;
    let Some(Start { state_dir, request_id, route_id, config_revision, work }) = parent.receiver.recv().await else {
        return Ok(1);
    };
    // 入口的配置经私有通道交给它，命令行为空。
    let args = match &work {
        Work::Client(_) => Vec::new(),
        Work::Server(exit) => exit.args.clone(),
    };
    let config = Config {
        identity: Identity::desktop(&kernel, work.role(), Path::new(&state_dir))?,
        args,
        restart_delay: Duration::from_secs(1),
        max_delay: Duration::from_secs(30),
    };
    match parent.acquire(&config.identity).await {
        Ok(None) => Ok(0),
        Ok(Some(instance)) => {
            let supervisor_id = Uuid::new_v4().to_string();
            let owner = Owner { request_id, route_id, config_revision, supervisor_id };
            Ok(supervise(kernel, config, instance, Some(Desktop { owner, work }), Some(parent)).await)
        }
        Err(fault) => {
            // 可能已有实例在运行，启动方要先核对，不能当作什么都没有发生。
            let code = fault.code.as_deref().unwrap_or("ERR_STARTUP");
            parent.sender.send(&LaunchReply::Error(LaunchError::startup(code, true)));
            parent.sender.flushed().await;
            Err(fault)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::work::Exit;
    use serde_json::json;

    #[test]
    fn only_the_claimed_generation_completes_the_handoff() {
        let data = json!({
            "state": "listening", "requestID": "start", "supervisorID": "supervisor", "runID": "run", "routeID": "route",
            "configRevision": "v1",
        });
        let start = Start {
            state_dir: "/state".into(),
            request_id: "start".into(),
            route_id: "route".into(),
            config_revision: "v1".into(),
            work: Work::Server(Exit { args: Vec::new(), connector: None }),
        };
        let claim = Claim { request_id: "start".into(), supervisor_id: "supervisor".into(), run_id: "run".into() };
        assert!(start.matches(&claim, &data));
        for field in data.as_object().unwrap().keys() {
            for wrong in [json!("other"), Value::Null] {
                let mut other = data.clone();
                other[field] = wrong;
                assert!(!start.matches(&claim, &other), "{field}");
            }
        }
    }
}
