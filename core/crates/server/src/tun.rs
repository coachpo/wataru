//! Linux 虚拟接口组件。
//!
//! 组件独占一个非持久 TUN，标准输入输出都是带长度前缀的 IP 包流，标准输入关闭就是停止信号。
//! 收到就绪帧之前绝不向客户端报告成功。组件不继承任何环境变量，凭据不会进入它的进程。

use bytes::BytesMut;
use std::{
    process::Stdio,
    sync::atomic::{AtomicBool, Ordering::Relaxed},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStdin, ChildStdout, Command},
};
use wataru_base::{Fault, Result, clock::within, sock::LINGER};
use wataru_tunnel::{
    Tunnel,
    packet::{Framer, TUN_DEVICE, relay_device},
};

pub struct Tun {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
    mtu: u16,
}

fn failed(message: &'static str) -> Fault {
    Fault::new(TUN_DEVICE, message)
}

/// 启动组件并等待就绪。取消时丢弃即终止进程。
pub async fn open(helper: &str, mtu: u16) -> Result<Tun> {
    let mut child = Command::new(helper)
        .args(["--mtu", &mtu.to_string()])
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| Fault::syscall("spawn", &error, helper))?;
    // 等待退出会先关闭仍由 Child 持有的标准输入，对组件来说那就是停止信号。
    let input = child.stdin.take().expect("已设为管道");
    let output = ready(&mut child).await?;
    Ok(Tun { child, input, output, mtu })
}

async fn ready(child: &mut Child) -> Result<ChildStdout> {
    let mut output = child.stdout.take().expect("已设为管道");
    let mut ready = [0; 2];
    output.read_exact(&mut ready).await.map_err(|_| failed("TUN 组件意外退出"))?;
    if ready != [0, 0] {
        return Err(failed("TUN 就绪标志错误"));
    }
    if child.try_wait()?.is_some() {
        return Err(failed("TUN 接口在交接前退出"));
    }
    Ok(output)
}

impl Tun {
    /// 转发到任一方结束。组件排空输入并以 0 退出之后才算正常结束。
    pub async fn relay(self, tunnel: Tunnel, stall: Duration) -> Result<()> {
        let Self { mut child, input, output, mtu } = self;
        let ended = AtomicBool::new(false);
        let forwarding = async {
            tokio::try_join!(
                to_device(&tunnel, input, mtu, stall, &ended),
                from_device(output, &tunnel, mtu, stall, &ended)
            )?;
            let status = child.wait().await?;
            if status.success() { Ok(()) } else { Err(failed("TUN 组件未正常完成转发")) }
        };
        let outcome = relay_device(&tunnel, stall, forwarding).await;
        if outcome.is_err() {
            stop(child).await;
        }
        outcome
    }
}

/// 管道已经关闭，组件通常随即退出；没有退出再终止它。
async fn stop(mut child: Child) {
    if within(LINGER, child.wait()).await.is_none() {
        let _ = child.kill().await;
    }
}

async fn to_device(
    tunnel: &Tunnel,
    mut input: ChildStdin,
    mtu: u16,
    stall: Duration,
    ended: &AtomicBool,
) -> Result<()> {
    let mut framer = Framer::ip(mtu);
    while let Some(chunk) = tunnel.take(usize::MAX).await? {
        let batch = framer.accept(chunk)?;
        let written = within(stall, input.write_all(&batch)).await;
        written.ok_or_else(|| Fault::timed_out("数据报排空超时"))??;
    }
    framer.finish()?;
    ended.store(true, Relaxed);
    Ok(())
}

async fn from_device(
    mut output: ChildStdout,
    tunnel: &Tunnel,
    mtu: u16,
    stall: Duration,
    ended: &AtomicBool,
) -> Result<()> {
    let mut framer = Framer::ip(mtu);
    let mut buffer = BytesMut::new();
    loop {
        buffer.reserve(64 * 1024);
        let count = output.read_buf(&mut buffer).await?;
        if count == 0 {
            // 写入虚拟接口失败也会让组件关闭输出。对端尚未结束时只能是异常。
            return if ended.load(Relaxed) { framer.finish() } else { Err(failed("TUN 组件意外退出")) };
        }
        let batch = framer.accept(buffer.split().freeze())?;
        let written = within(stall, tunnel.write(batch)).await;
        written.unwrap_or_else(|| Err(Fault::timed_out("数据报排空超时")))?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_ready_marker_from_an_exited_helper_refuses_the_handoff() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "printf '\\000\\000'"])
            .env_clear()
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // 即使正常退出，管道里残留的就绪帧也不能证明接口仍然存在。
        assert!(child.wait().await.unwrap().success());
        assert_eq!(ready(&mut child).await.unwrap_err().code(), TUN_DEVICE);
    }
}
