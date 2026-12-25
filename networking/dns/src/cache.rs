//! 应答缓存。

use crate::{Context, Transport, wire::Reuse};
use bytes::{Bytes, BytesMut};
use std::{
    collections::{HashMap, VecDeque},
    hash::Hash,
};
use twinferry_base::clock::Tick;

const MAX_ENTRIES: usize = 1024;

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Key<D> {
    host: String,
    port: u16,
    protocol: Transport,
    app: Option<String>,
    component: Option<bool>,
    decision: D,
    /// 只省略事务 ID，保留问题大小写、类型和标志位。
    question: Bytes,
}

impl<D> Key<D> {
    pub fn new(packet: &Bytes, context: &Context<'_>, decision: D) -> Self {
        Self {
            host: context.host.to_owned(),
            port: context.port,
            protocol: context.protocol,
            app: context.app.map(str::to_owned),
            component: context.component,
            decision,
            question: packet.slice(2..),
        }
    }
}

struct Entry {
    packet: Bytes,
    reuse: Reuse,
    written: Tick,
}

pub struct Cache<D> {
    entries: HashMap<Key<D>, Entry>,
    /// 写入顺序，满额时淘汰最早写入的一条。覆盖已有的键不改变次序。
    order: VecDeque<Key<D>>,
}

impl<D: Clone + Eq + Hash> Cache<D> {
    pub fn new() -> Self {
        Self { entries: HashMap::new(), order: VecDeque::new() }
    }

    /// 仍然有效的应答，改用本次的事务 ID，每条记录的 TTL 减去已过的整秒。任一记录到期即整包失效。
    pub fn get(&mut self, key: &Key<D>, id: u16) -> Option<Bytes> {
        let Entry { packet, reuse, written } = self.entries.get(key)?;
        let age = written.elapsed().as_secs();
        if age >= reuse.ttl.into() {
            self.entries.remove(key);
            self.order.retain(|known| known != key);
            return None;
        }
        let mut reply = BytesMut::from(&packet[..]);
        reply[..2].copy_from_slice(&id.to_be_bytes());
        for &(at, ttl) in &reuse.offsets {
            reply[at..at + 4].copy_from_slice(&(ttl - age as u32).to_be_bytes());
        }
        Some(reply.freeze())
    }

    pub fn insert(&mut self, key: Key<D>, packet: &[u8], reuse: Reuse) {
        if self.entries.len() >= MAX_ENTRIES
            && let Some(oldest) = self.order.pop_front()
        {
            self.entries.remove(&oldest);
        }
        // 另存一份：收到的应答可能是大块接收缓冲里的切片，不能让缓存一直占住整块。
        let entry = Entry { packet: Bytes::copy_from_slice(packet), reuse, written: Tick::now() };
        if self.entries.insert(key.clone(), entry).is_none() {
            self.order.push_back(key);
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }
}
