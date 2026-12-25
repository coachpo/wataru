//! 测试负载与对端。产品进程一律作为独立进程启动，从外部观察。
//!
//! 只用公开夹具、回环地址和临时目录，出错时直接 panic。

pub mod app;
pub mod console;
pub mod datagram;
pub mod fixture;
pub mod netem;
pub mod role;
pub mod route;
pub mod stats;
pub mod target;

use std::time::Duration;
use tokio::time::{Instant, sleep};

pub const HOST: &str = "127.0.0.1";
/// 失败时才会等满的上限。
pub const PATIENCE: Duration = Duration::from_secs(20);

pub async fn soon<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(PATIENCE, work).await.expect("等待超时")
}

/// 等到条件成立。`what` 说明正在等什么。
pub async fn until(what: &str, limit: Duration, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !ready() {
        assert!(Instant::now() < deadline, "等待超时：{what}");
        sleep(Duration::from_millis(5)).await;
    }
}

/// 有辨识度的伪随机数据，错位、重复或损坏都会使比较失败。
pub fn pattern(length: usize, seed: u64) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut bytes = Vec::with_capacity(length + 8);
    while bytes.len() < length {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        bytes.extend_from_slice(&state.to_le_bytes());
    }
    bytes.truncate(length);
    bytes
}
