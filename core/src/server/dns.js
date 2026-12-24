'use strict';

const net = require('node:net');
const dns = require('node:dns');

// 系统查询提交后无法撤销；只向 libuv 提交线程池规模的工作，后续请求留在可取消队列。
const DNS_LOOKUP_CONCURRENCY = Math.min(1024, Math.max(1, Number.parseInt(process.env.UV_THREADPOOL_SIZE ?? '4', 10) || 1));
const DNS_NEGATIVE_TTL_MS = 5_000;
const DNS_CACHE_MAX_ENTRIES = 1024;

/**
 * 作为 net.connect 的 lookup 使用。相同查询共享在途工作，ttlMs 为 0 时逐次独立解析。
 * 等待者由各自的拨号期限和取消信号管理，最后一人离开即放弃该批次。
 */
function createDnsLookup(ttlMs, concurrency = DNS_LOOKUP_CONCURRENCY) {
  const entries = new Map();
  const pending = new Map();
  const queue = new Set();
  let active = 0;

  const get = (key) => {
    const entry = entries.get(key);
    if (entry === undefined) return null;
    if (entry.expiresAt <= Date.now()) {
      entries.delete(key);
      return null;
    }
    return entry.value;
  };

  const set = (key, value, ttl) => {
    if (entries.size >= DNS_CACHE_MAX_ENTRIES) {
      // Map 保持插入顺序，直接淘汰最早写入的一条
      entries.delete(entries.keys().next().value);
    }
    entries.set(key, { value, expiresAt: Date.now() + ttl });
  };

  function complete(job, result) {
    active -= 1;
    // 已放弃的系统查询仍会回调，不得删除同名新查询或覆盖恢复后的地址。
    if (job.waiters.size) {
      if (job.key !== null) {
        pending.delete(job.key);
        if (!result.error) set(job.key, result, ttlMs);
        else if (result.error.code === 'ENOTFOUND') set(job.key, result, DNS_NEGATIVE_TTL_MS);
      }
      for (const receive of job.waiters) receive(result);
    }
    pump();
  }

  function pump() {
    while (active < concurrency && queue.size) {
      const job = queue.values().next().value;
      queue.delete(job);
      active += 1;
      const done = (error, address, family) => process.nextTick(complete, job, { error, address, family });
      // 排队后启动时已离开 net.connect 的调用栈，同步解析异常也要交回原请求。
      try { dns.lookup(job.hostname, job.options, done); }
      catch (error) { done(error); }
    }
  }

  return function cachedLookup(hostname, options, callback, signal) {
    if (net.isIP(hostname)) return dns.lookup(hostname, options, callback);
    const all = Boolean(options?.all);
    const key = ttlMs > 0 ? `${hostname}|${options?.family ?? 0}|${options?.hints ?? 0}|${all}` : null;

    const deliver = ({ error, address, family }) => {
      if (signal?.aborted) return;
      if (error) callback(error);
      // autoSelectFamily 需要完整的地址列表，各次拨号不得共享可变数组或地址对象。
      else if (all) callback(null, address.map((entry) => ({ ...entry })));
      else callback(null, address, family);
    };
    const hit = key !== null && get(key);
    if (hit) return process.nextTick(deliver, hit);

    let job = pending.get(key);
    if (!job) {
      job = { key, hostname, options, waiters: new Set() };
      if (key !== null) pending.set(key, job);
      queue.add(job);
    }
    const cancel = () => {
      job.waiters.delete(receive);
      if (job.waiters.size) return;
      if (key !== null) pending.delete(key);
      queue.delete(job);
    };
    const receive = (result) => {
      signal?.removeEventListener('abort', cancel);
      deliver(result);
    };
    job.waiters.add(receive);
    signal?.addEventListener('abort', cancel, { once: true });
    pump();
  };
}

module.exports = { createDnsLookup };
