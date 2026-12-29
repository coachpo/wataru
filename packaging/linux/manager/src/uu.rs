//! 内置 UU 组件 `uu-host`。
//!
//! 同一账号只能有一个实例，它可能由用户独立运行。管理器只查询账号状态，绝不接管或停止别处启动的实例。

use crate::{
    command::{query, spawn_failed},
    package::{Package, Role},
    settings::Settings,
    worker::die_with,
};
use rustix::process::{Signal, getpid};
use serde_json::Value;
use std::time::Duration;
use tokio::process::Command;
use wataru_base::{Fault, Result, clock::within};

const QUERY_LIMIT: Duration = Duration::from_secs(5);
const NAME: &str = "uu-host";

pub fn command(package: &Package, settings: &Settings, action: &str) -> Command {
    let mut command = package.command(Role::Uu, NAME);
    command.arg(action);
    let config = settings.text("uu-config");
    if !config.is_empty() {
        command.args(["--config", config]);
    }
    command
}

/// 启动和停止按序执行，预检不能无限期挡住后面的操作。查询没有需要保留的会话，
/// 到期由命令的 kill_on_drop 回收，监管者被强制结束时则由内核终止。
async fn inspect(package: &Package, settings: &Settings, action: &str, task: &str) -> Result<Value> {
    let mut command = command(package, settings, action);
    die_with(getpid(), &mut command, Signal::KILL);
    within(QUERY_LIMIT, query(&mut command))
        .await
        .unwrap_or_else(|| Err(Fault::timed_out(format!("{task}超时（{}ms）", QUERY_LIMIT.as_millis()))))
}

pub async fn check_config(package: &Package, settings: &Settings) -> Result<Value> {
    inspect(package, settings, "check-config", "检查 uu-host 配置").await
}

/// 账号的本机状态。没有任何实例时 `session` 为 `stopped`。
pub async fn status(package: &Package, settings: &Settings) -> Result<Value> {
    inspect(package, settings, "status", "查询 uu-host 状态").await
}

/// 账号是否已有实例，无论由谁启动。
pub async fn is_running(package: &Package, settings: &Settings) -> Result<bool> {
    Ok(status(package, settings).await?["session"] != "stopped")
}

/// 在当前终端扫码登录，返回组件的退出码；被信号结束时为 1。
pub async fn login(package: &Package, settings: &Settings) -> Result<i32> {
    let mut command = command(package, settings, "login");
    let status = command.status().await.map_err(spawn_failed(&command))?;
    Ok(status.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Sandbox;
    use std::{fs, path::Path};
    use wataru_base::clock::sleep;

    #[tokio::test]
    async fn a_query_that_hangs_is_given_up_and_not_left_running() {
        let sandbox = Sandbox::new();
        sandbox.component(NAME, "echo $$ > \"$0.pid\"\nexec sleep 100");
        let started = async {
            loop {
                match fs::read_to_string(sandbox.package.bin("uu-host.pid")) {
                    Ok(pid) if pid.ends_with('\n') => break pid,
                    _ => sleep(Duration::from_millis(5)).await,
                }
            }
        };
        let hang = async {
            let pid = started.await;
            tokio::time::pause();
            pid
        };
        let settings = sandbox.settings();
        let (answer, pid) = tokio::join!(status(&sandbox.package, &settings), hang);
        assert_eq!(answer.unwrap_err().to_string(), "查询 uu-host 状态超时（5000ms）");
        tokio::time::resume();
        let process = Path::new("/proc").join(pid.trim());
        let gone = async {
            while process.exists() {
                sleep(Duration::from_millis(5)).await;
            }
        };
        assert!(within(Duration::from_secs(10), gone).await.is_some());
    }
}
