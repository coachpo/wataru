'use strict';

const { createDnsLookup } = require('../../core/src/shared/dns.js');
const { parseQuery, inspectResponse } = require('./wire.js');

const MAX_ENTRIES = 1024;

function dnsError(code, message) {
  return Object.assign(new Error(message), { code, stage: 'DNS' });
}

function cacheKey(packet, context, decision) {
  return JSON.stringify([
    context.host, context.port, context.protocol, context.app, context.component,
    decision.action, decision.endpointID, decision.routeID, decision.ruleID,
    packet.toString('base64', 2), // 只省略事务 ID，保留问题大小写、类型、标志位。
  ]);
}

/**
 * 一个实例对应一个运行中的网络配置。decide 与业务代理共用；exchange 只执行指定的
 * 路径，接收无 TCP 长度前缀的原始问题、带 signal 的上下文及策略，返回一条原始应答。
 */
function createDNS({ decide, exchange, timeoutMs = 5000 }) {
  const cache = new Map();
  const active = new Set();
  // 系统 lookup 支持 hosts、搜索域和本地名称，但没有可依赖的线上的 TTL。
  const local = createDnsLookup(0);

  function invalidate() {
    cache.clear();
    for (const controller of active) controller.abort(dnsError('ERR_DNS_CHANGED', '网络或解析策略已变更'));
  }

  async function bounded(parent, run) {
    const controller = new AbortController();
    const signal = parent ? AbortSignal.any([parent, controller.signal]) : controller.signal;
    signal.throwIfAborted();
    active.add(controller);
    const timer = setTimeout(() => controller.abort(dnsError('ETIMEDOUT', 'DNS 解析超时')), timeoutMs);
    // getaddrinfo 一旦提交不能强制打断，外层不等待迟到的结果。
    const aborted = Promise.withResolvers();
    const cancel = () => aborted.reject(signal.reason);
    signal.addEventListener('abort', cancel, { once: true });
    try {
      const result = await Promise.race([aborted.promise, run(signal)]);
      signal.throwIfAborted();
      return result;
    } finally {
      active.delete(controller);
      clearTimeout(timer);
      signal.removeEventListener('abort', cancel);
    }
  }

  /** 仅供已判为直连的目标，遵守 net.connect 的 lookup 回调约定。 */
  function lookup(host, options, callback, signal) {
    bounded(signal, (current) => new Promise((resolve, reject) => {
      local(host, options, (error, address, family) => {
        if (error) reject(error);
        else resolve({ address, family });
      }, current);
    })).then(({ address, family }) => {
      if (!signal?.aborted) callback(null, address, family);
    }, (error) => {
      if (!signal?.aborted) callback(Object.assign(error, { stage: 'DNS' }));
    });
  }

  /** 按问题中的域名决定解析路径。context.host 是原 DNS 服务器，不是被查询的目标。 */
  async function answer(packet, context) {
    context.signal?.throwIfAborted();
    const query = parseQuery(packet);
    const decision = decide({
      host: query.host, ip: query.ip, port: context.port, app: context.app, component: context.component,
    });
    const key = query.cacheable && cacheKey(packet, context, decision);
    const hit = key && cache.get(key);
    if (hit) {
      const age = Math.floor((performance.now() - hit.start) / 1000);
      if (age < hit.ttl) {
        const reply = Buffer.from(hit.packet);
        reply.writeUInt16BE(query.id);
        for (const [offset, ttl] of hit.offsets) reply.writeUInt32BE(ttl - age, offset);
        return reply;
      }
      cache.delete(key);
    }
    return bounded(context.signal, async (signal) => {
      const reply = await exchange(packet, { ...context, signal }, decision);
      signal.throwIfAborted();
      const entry = inspectResponse(reply, query, context.protocol);
      if (entry.ttl) {
        if (cache.size >= MAX_ENTRIES) cache.delete(cache.keys().next().value);
        cache.set(key, { ...entry, packet: Buffer.from(reply), start: performance.now() });
      }
      return entry.packet;
    });
  }

  return { lookup, answer, invalidate };
}

module.exports = { createDNS };
