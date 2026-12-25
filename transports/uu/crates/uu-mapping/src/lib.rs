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

/// 主控的建流结果，区分远端明确答复和本地等待到期，不包含地址、流键或报文。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MappingFailure {
    WaitingTimeout,
    AckTimeout,
    RemoteTimeout,
    RemoteRejected,
    Malformed,
    UnexpectedReply,
    Cancelled,
    LocalBusy,
    StreamFailure,
}

/// 主控进程累计数据。请求入队不表示写入 FILE，更不表示远端目标已连接。
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize)]
pub struct MappingSnapshot {
    pub syn_queued: u64,
    /// 仅统计匹配到正在等待该应答的流的成功 SYN_ACK。
    pub ack_matched: u64,
    /// 包括可重试的 busy，因此不一定对应一次本地连接失败。
    pub ack_rejected: u64,
    /// ack_rejected 中被控端明确报告超时的次数。
    pub remote_timeouts: u64,
    /// 不存在该键或此流已不在等待 ACK（包括迟到和重复）。
    pub ack_unmatched: u64,
    /// 未关联的正应答也不能计入 opened。
    pub unmatched_success: u64,
    pub unmatched_no_pending: u64,
    /// 仅在恰有一个待确认请求时统计各字段差异，不记录标识值，不参与分发。
    pub unmatched_fields: [u64; 3],
    /// 有键但载荷无法解析的应答，包含非法流控消息。
    pub malformed: u64,
    pub waiting_timeouts: u64,
    pub ack_timeouts: u64,
    pub cancelled: u64,
    pub first_failure: Option<MappingFailure>,
    pub last_failure: Option<MappingFailure>,
    /// 与本次会话最近一次目标回执对应。成功或会话变更即清除。
    pub last_target_failure: Option<MappingFailure>,
}

impl MappingSnapshot {
    fn is_empty(&self) -> bool {
        *self == Self::default()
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
    /// 只有主控产生映射事件后才输出，不改变被控端状态结构。
    #[serde(skip_serializing_if = "MappingSnapshot::is_empty")]
    pub mapping: MappingSnapshot,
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
