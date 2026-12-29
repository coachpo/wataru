//! 桌面启动交接：控制台一侧的 [`launch`]，以及它派生的监管进程 [`hosted`]。

use crate::{
    Kernel,
    cli::STARTUP_LIMIT,
    instance::{Identity, Instance, resolve},
    messages::{Accept, Claim, LaunchReply},
    session::Owner,
    supervisor::{Config, Desktop, Parent, supervise},
    worker::send_signal,
};
use rustix::process::{Signal, setsid};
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
use wataru_base::{Abort, Fault, Result, clock::Timer, config::file_fault, ipc, profile::Network};

/// 一次桌面启动。三个标识不能为空，它们随实例一起报告，供控制台核对归属。
pub struct Launch {
    pub state_dir: PathBuf,
    pub request_id: String,
    pub route_id: String,
    pub config_revision: String,
    /// 原样交给 `client` 角色的参数。
    pub args: Vec<String>,
    pub network: Option<Network>,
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
    args: Vec<String>,
    network: Option<Network>,
}

pub fn cancelled() -> Fault {
    Fault::aborted("操作已取消")
}

/// 创建本次独占的监管进程，返回已监听实例的快照。
///
/// 只有监管进程确认交接后才算成功，此后它独立运行。取消、超时或任何一步核对不符，都只终止自己启动的
/// 这个进程，并在它退出之后才返回，因此失败时不会留下实例。实例继承调用方的环境变量，其中的 `TUNNEL_*`
/// 会成为入口参数的默认值，不应生效的须由调用方事先清除。
pub async fn launch(kernel: &Kernel, launch: Launch, signal: &Abort) -> Result<Value> {
    if signal.is_aborted() {
        return Err(cancelled());
    }
    let Launch { state_dir, request_id, route_id, config_revision, args, network } = launch;
    if [&request_id, &route_id, &config_revision].iter().any(|id| id.is_empty()) {
        return Err(Fault::new("ERR_CONFIG", "缺少启动请求、线路或配置标识"));
    }
    if network.as_ref().is_some_and(|network| network.selected_route_id != route_id) {
        return Err(Fault::new("ERR_CONFIG", "启动线路与所选线路不一致"));
    }
    let state_dir = resolve(state_dir)?;
    let log = open_log(&state_dir)?;
    let ((sender, mut receiver), channel) = ipc::pair()?;
    let mut child = spawn(kernel, &state_dir, channel, log).map_err(|_| startup("无法启动监管进程"))?;
    let start = Start {
        state_dir: state_dir.to_string_lossy().into_owned(),
        request_id,
        route_id,
        config_revision,
        args,
        network,
    };
    sender.send(&start);

    let mut limit = Timer::after(STARTUP_LIMIT);
    let mut offer: Option<Claim> = None;
    // 第一个失败原因。之后只等进程退出。
    let mut cause: Option<Fault> = None;
    loop {
        let failure = select! {
            biased;
            message = receiver.recv::<LaunchReply>() => match message {
                None => break,
                Some(_) if cause.is_some() => continue,
                Some(LaunchReply::Error { code, unknown }) => {
                    cause = Some(refusal(code, unknown));
                    continue;
                }
                // 取消和认领或最终回执同时就绪时，仍能直接收回自有监管进程。
                // 快照到达前入口可能已换代，不能放弃进程句柄再按旧快照停止。
                Some(_) if signal.is_aborted() => cancelled(),
                Some(LaunchReply::Offer(claim)) if offer.is_none() && claim.request_id == start.request_id => {
                    sender.send(&Accept { accept: claim.clone() });
                    offer = Some(claim);
                    continue;
                }
                Some(LaunchReply::Data(data)) if offer.as_ref().is_some_and(|offer| start.matches(offer, &data)) => {
                    return Ok(data);
                }
                Some(_) => unconfirmed(),
            },
            _ = signal.aborted(), if cause.is_none() => cancelled(),
            () = limit.expired(), if cause.is_none() => {
                let late = Fault::timed_out("等待后台启动超时");
                if offer.is_some() { late.unknown() } else { late }
            }
        };
        // 只终止尚未交接的自有进程。
        send_signal(&child, Signal::TERM);
        cause = Some(failure);
    }
    // 通道随监管进程退出而关闭。读尽之后才等待退出，不会漏掉它最后报告的原因。
    let cause = cause.unwrap_or_else(|| {
        send_signal(&child, Signal::TERM);
        unconfirmed()
    });
    let _ = child.wait().await;
    Err(cause)
}

/// 状态目录和日志只对当前用户可见。
fn open_log(state_dir: &Path) -> Result<File> {
    let log = state_dir.join("client.log");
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

fn refusal(code: String, unknown: bool) -> Fault {
    let message =
        if code == "EADDRINUSE" { "本地监听端口已被占用" } else { "后台启动失败，请查看日志" };
    let fault = Fault::new(code, message);
    if unknown { fault.unknown() } else { fault }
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
    let Some(Start { state_dir, request_id, route_id, config_revision, args, network }) = parent.receiver.recv().await
    else {
        return Ok(1);
    };
    let config = Config {
        identity: Identity::desktop(&kernel, Path::new(&state_dir))?,
        args,
        restart_delay: Duration::from_secs(1),
        max_delay: Duration::from_secs(30),
    };
    match parent.attempt(Instance::acquire(&config.identity)).await {
        Ok(instance) => {
            let supervisor_id = Uuid::new_v4().to_string();
            let owner = Owner { request_id, route_id, config_revision, supervisor_id };
            Ok(supervise(kernel, config, instance, Some(Desktop { owner, network }), Some(parent)).await)
        }
        Err(fault) => {
            // 可能已有实例在运行，启动方要先核对，不能当作什么都没有发生。
            let code = fault.code.as_deref().unwrap_or("ERR_STARTUP").to_owned();
            parent.sender.send(&LaunchReply::Error { code, unknown: true });
            parent.sender.flushed().await;
            Err(fault)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
            args: Vec::new(),
            network: None,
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
