// SPDX-License-Identifier: GPL-3.0-or-later

//! 有序映射帧与 TCP 之间的双向桥。每个会话自管流 ID、字节窗口及排空生命周期。
//!
//! 每代传输使用新的 [Pipe]，不得将旧帧重放到下一代。会话退出时所有连接、未完成
//! 的拨号和待发送数据一起释放。监听由调用方持有，可在上个会话退出后重新交接。

mod flow;
mod relay;
mod session;

use serde::Serialize;
use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uu_wire::{Frame, Reason, valid_service};

/// 两个方向各一条有界 FIFO。队列满时传输层应等待容量；损坏或中断时关闭管道。
pub struct Pipe {
    pub incoming: mpsc::Receiver<Frame>,
    pub outgoing: mpsc::Sender<Frame>,
    /// 信令下线时取消此令牌：停止接入，已有流继续到正常排空或失败。
    /// 正常返回只表示最后一帧已放入 outgoing；传输层须消费到队尾并完成实际发送。
    pub quiesce: CancellationToken,
}

/// 活动名额包括建链和排空。每流最多缓存 window 字节入站载荷和一块出站数据；
/// 会话预算为 max_streams 倍该上限，另加 [Pipe] 和网络栈自身的有界缓冲。
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_streams: usize,
    pub window: u32,
    pub connect_timeout: Duration,
    pub stall_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_streams: 128,
            window: 256 * 1024,
            connect_timeout: Duration::from_secs(12),
            stall_timeout: Duration::from_secs(300),
        }
    }
}

impl Limits {
    fn check(&self) -> io::Result<()> {
        let now = tokio::time::Instant::now();
        if self.max_streams == 0
            || self.window == 0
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

/// 将本地监听接受的连接映射至对端命名服务。停止信号正常返回，断流返回错误。
/// 排空开始时释放监听的 Arc；调用方若另持引用，需自行关闭或处理积压的接入。
pub async fn client(
    listeners: Vec<(Arc<TcpListener>, String)>,
    pipe: Pipe,
    limits: Limits,
    stats: Arc<Stats>,
    stop: CancellationToken,
) -> io::Result<()> {
    if listeners.is_empty() || listeners.iter().any(|(_, name)| !valid_service(name)) {
        return Err(io::Error::other("invalid mapping listener"));
    }
    session::run(session::Role::Client(listeners), pipe, limits, stats, stop).await
}

/// 只向本地配置表中的地址拨号。未知服务被拒绝，不会在网络上查询或解析该名称。
pub async fn host(
    services: BTreeMap<String, SocketAddr>,
    pipe: Pipe,
    limits: Limits,
    stats: Arc<Stats>,
    stop: CancellationToken,
) -> io::Result<()> {
    if services.is_empty() || services.keys().any(|name| !valid_service(name)) {
        return Err(io::Error::other("invalid mapping service"));
    }
    session::run(session::Role::Host(services), pipe, limits, stats, stop).await
}
