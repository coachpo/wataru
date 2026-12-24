// SPDX-License-Identifier: GPL-3.0-or-later

//! A host session owns the TCP connections its viewer requests. No pending
//! dial, queued data or stream identifier survives it. A viewer outlives its
//! sessions, but the streams the host still holds do not.

mod flow;
mod local;
mod relay;
mod session;
mod viewer;

use serde::Serialize;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uu_wire::{Frame, Reason, Reply, Request};

pub use viewer::{Link, ViewerLimits, viewer};

/// 两个方向各一条有界 FIFO。队列满时传输层应等待容量；损坏或中断时关闭管道。
pub struct Pipe {
    pub incoming: mpsc::Receiver<Frame<Request>>,
    pub outgoing: mpsc::Sender<Frame<Reply>>,
    /// 信令下线时取消此令牌：停止接入，已有流继续到正常排空或失败。
    /// 正常返回只表示最后一帧已放入 outgoing；传输层须消费到队尾并完成实际发送。
    pub quiesce: CancellationToken,
}

/// 活动名额包括建链和排空。每流最多缓存 buffer_bytes 字节入站载荷和一块出站数据；
/// 会话预算为 max_streams 倍该上限，另加 [Pipe] 和网络栈自身的有界缓冲。
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_streams: usize,
    pub buffer_bytes: usize,
    pub connect_timeout: Duration,
    pub stall_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_streams: 128,
            buffer_bytes: 4 * 1024 * 1024,
            connect_timeout: Duration::from_secs(10),
            stall_timeout: Duration::from_secs(300),
        }
    }
}

impl Limits {
    fn check(&self) -> io::Result<()> {
        let now = tokio::time::Instant::now();
        if self.max_streams == 0
            || self.buffer_bytes == 0
            || self.connect_timeout.is_zero()
            || self.stall_timeout.is_zero()
            || now.checked_add(self.connect_timeout).is_none()
            || now.checked_add(self.stall_timeout).is_none()
        {
            return Err(io::Error::other("invalid mapping limits"));
        }
        Ok(())
    }
}

/// 字节计数按交付给管道及从管道接收的 DATA 载荷累计，不表示业务已消费。
#[derive(Clone, Copy, Default, Debug, Serialize)]
pub struct Snapshot {
    pub connecting: usize,
    pub active: usize,
    pub draining: usize,
    pub opened: u64,
    /// Connections in `opened` that negotiated per-target upload credit.
    pub credited: u64,
    /// Viewer DATA that crossed a clean target close without a matching write.
    pub unconfirmed_bytes: u64,
    pub failed: u64,
    /// 最近结束的失败流，仅包含错误类别。会话退出时取消的在途连接计作 Cancelled。
    pub last_failure: Option<Reason>,
    pub bytes_sent: u64,
    pub bytes_received: u64,
}

/// 一个实例只供一个会话写入。顺次复用时保留累计量。
#[derive(Default)]
pub struct Stats(Mutex<Snapshot>);

impl Stats {
    pub fn snapshot(&self) -> Snapshot {
        *self.0.lock().unwrap()
    }
}

/// Forward viewer-selected TCP destinations. The synthetic loopback test
/// profile restricts the whole path, including the final TCP connection.
pub async fn host(
    pipe: Pipe,
    limits: Limits,
    loopback_only: bool,
    stats: Arc<Stats>,
    stop: CancellationToken,
) -> io::Result<()> {
    session::run(pipe, limits, loopback_only, stats, stop).await
}
