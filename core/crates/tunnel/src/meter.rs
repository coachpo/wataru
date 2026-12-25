//! 单条业务流的计数与阶段，供采样方随时读取。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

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
    /// 每次收发递增，空数据报也算。用来判断会话是否空闲。
    moves: AtomicU64,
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
        self.moves.fetch_add(1, Relaxed);
        if self.counting.load(Relaxed) {
            self.up.fetch_add(count as u64, Relaxed);
        }
    }

    /// 已交给本地消费者的应用字节。
    pub fn add_down(&self, count: usize) {
        self.moves.fetch_add(1, Relaxed);
        if self.counting.load(Relaxed) {
            self.down.fetch_add(count as u64, Relaxed);
        }
    }

    pub fn up(&self) -> u64 {
        self.up.load(Relaxed)
    }

    pub fn down(&self) -> u64 {
        self.down.load(Relaxed)
    }

    pub fn moves(&self) -> u64 {
        self.moves.load(Relaxed)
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
