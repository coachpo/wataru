//! 单条业务流的计数与阶段，供采样方随时读取。

use std::{
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};
use wataru_base::clock::{Tick, Timer};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Forwarding,
    HalfClosed,
    Draining,
}

/// 只在业务交接后开始计数：建链时的请求与状态字节不属于应用流量。
#[derive(Default)]
pub struct Meter {
    counting: AtomicBool,
    /// 仅监听空闲的会话需要在收发时读时钟。
    moved: OnceLock<Mutex<Tick>>,
    up: AtomicU64,
    down: AtomicU64,
    read_ended: AtomicBool,
    write_ended: AtomicBool,
    closed: AtomicBool,
}

impl Meter {
    pub fn start(&self) {
        self.counting.store(true, Relaxed);
    }

    /// 已交给远端方向发送的应用字节。
    pub fn add_up(&self, count: usize) {
        self.add(&self.up, count);
    }

    /// 已交给本地消费者的应用字节。
    pub fn add_down(&self, count: usize) {
        self.add(&self.down, count);
    }

    fn add(&self, bytes: &AtomicU64, count: usize) {
        if let Some(moved) = self.moved.get() {
            *moved.lock().expect("收发时间锁") = Tick::now();
        }
        if self.counting.load(Relaxed) {
            bytes.fetch_add(count as u64, Relaxed);
        }
    }

    pub fn up(&self) -> u64 {
        self.up.load(Relaxed)
    }

    pub fn down(&self) -> u64 {
        self.down.load(Relaxed)
    }

    /// 从首次调用起跟踪收发，持续 `limit` 没有收发时返回。空数据报也算一次收发。
    pub fn idle(&self, limit: Duration) -> impl Future<Output = ()> {
        let moved = self.moved.get_or_init(|| Mutex::new(Tick::now()));
        let remaining = move || limit.saturating_sub(moved.lock().expect("收发时间锁").elapsed());
        let mut timer = Timer::after(remaining());
        async move {
            loop {
                timer.expired().await;
                let left = remaining();
                if left.is_zero() {
                    return;
                }
                timer.reset(left);
            }
        }
    }

    pub fn end_read(&self) {
        self.read_ended.store(true, Relaxed);
    }

    pub fn end_write(&self) {
        self.write_ended.store(true, Relaxed);
    }

    pub fn close(&self) {
        self.closed.store(true, Relaxed);
    }

    pub fn phase(&self) -> Phase {
        let ended = [&self.read_ended, &self.write_ended].map(|flag| flag.load(Relaxed));
        match ended {
            [true, true] => Phase::Draining,
            _ if self.closed.load(Relaxed) => Phase::Draining,
            [false, false] => Phase::Forwarding,
            _ => Phase::HalfClosed,
        }
    }
}
