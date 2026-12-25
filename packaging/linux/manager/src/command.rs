//! 一次性运行组件命令。

use serde_json::Value;
use std::{
    io::{self, Write},
    process::Stdio,
};
use tokio::process::Command;
use twinferry_base::{Fault, Result, fault::errno_name};

/// 命令行的写法，用于错误说明。参数只含文件路径，不含凭据。
fn shown(command: &Command) -> String {
    let command = command.as_std();
    let words = std::iter::once(command.get_program()).chain(command.get_args());
    words.map(|word| word.to_string_lossy()).collect::<Vec<_>>().join(" ")
}

/// 程序无法启动，例如 `spawn /path/uu-host EACCES`。
pub fn spawn_failed(command: &Command) -> impl Fn(io::Error) -> Fault {
    let program = command.as_std().get_program().to_string_lossy().into_owned();
    move |error| match error.raw_os_error().and_then(errno_name) {
        Some(code) => Fault::new(code, format!("spawn {program} {code}")),
        None => Fault::plain(format!("spawn {program} {error}")),
    }
}

pub fn exited(command: &Command) -> Fault {
    Fault::plain(format!("Command failed: {}", shown(command)))
}

/// 运行到结束，返回标准输出。标准错误同时转写到本进程，并附在失败说明后面。
pub async fn execute(command: &mut Command) -> Result<Vec<u8>> {
    let output = command.stdin(Stdio::null()).kill_on_drop(true).output().await.map_err(spawn_failed(command))?;
    let _ = io::stderr().write_all(&output.stderr);
    if output.status.success() {
        return Ok(output.stdout);
    }
    let fault = exited(command);
    let reason = String::from_utf8_lossy(&output.stderr);
    Err(if reason.is_empty() { fault } else { Fault::plain(format!("{fault}\n{reason}")) })
}

/// 同 [`execute`]，标准输出是一个 JSON 值。
pub async fn query(command: &mut Command) -> Result<Value> {
    let output = execute(command).await?;
    serde_json::from_slice(&output).map_err(|_| Fault::plain(format!("输出不是有效的 JSON：{}", shown(command))))
}
