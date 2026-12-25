'use strict';

const { randomInt } = require('node:crypto');
const { lstatSync, readFileSync } = require('node:fs');
const { isAbsolute } = require('node:path');
const { formatIP } = require('../policy/address.js');

// 每个地址族的活动数可配置。过期或清理不撤销已选定的 TCP 目标，也不把旧地址转给其他域名。
// 分配空间耗尽时拒绝新名称，直到本次接管结束；不能回卷后错投迟到流。
function fakeCache(pools, ttl, limit, now, fail) {
  const capacity = Number(pools[0].end - pools[0].start) - 4;
  const families = pools.map(({ start }) => ({
    start: start + 3n, offset: randomInt(capacity), next: 0, count: 0, issued: new Map(),
  }));
  const live = new Map();

  function expire() {
    const time = now();
    // 相同 TTL，续期移到尾端，所以首个未到期的记录之后都有效。
    for (const [ip, record] of live) {
      if (record.expires > time) break;
      live.delete(ip);
      record.family.count--;
    }
    return time;
  }
  function allocate(host, type) {
    const time = expire();
    const family = families[type === 1 ? 0 : 1];
    let ip = family.issued.get(host);
    if (!live.has(ip)) {
      if (family.count >= limit) fail('stale_fake');
      if (ip === undefined) {
        if (family.next === capacity) fail('stale_fake');
        ip = family.start + BigInt((family.offset + family.next++) % capacity);
        family.issued.set(host, ip);
      }
      family.count++;
    }
    live.delete(ip);
    live.set(ip, { host, expires: time + ttl * 1000, family });
    return ip;
  }
  function identify(ip) {
    expire();
    const lease = live.get(ip);
    if (!lease) fail('stale_fake');
    return lease.host;
  }
  function page(offset) {
    const time = expire();
    const entries = [];
    let index = 0;
    for (const [ip, record] of live) {
      if (index++ < offset) continue;
      entries.push({ host: record.host, ip: formatIP(ip), ttl: Math.ceil((record.expires - time) / 1000) });
      if (entries.length === 32) break;
    }
    return { total: live.size, offset, entries };
  }
  function clear() {
    live.clear();
    for (const family of families) {
      family.count = 0;
      family.issued.clear();
    }
  }
  return { allocate, identify, page, clear };
}

// 文件只传动作、请求号和分页；应答始终走本次 GUI 的匿名管道，不落盘。
function dnsCommands(file, names, event) {
  if (!isAbsolute(file)) throw new Error('DNS 管理请求路径无效');
  let last;
  let observed;
  function refresh() {
    try {
      const stat = lstatSync(file, { bigint: true, throwIfNoEntry: false });
      if (!stat?.isFile() || stat.uid !== BigInt(process.getuid()) || stat.size > 256n) return;
      const next = [stat.dev, stat.ino, stat.mtimeNs, stat.size].join(':');
      if (next === observed) return;
      observed = next;
      const data = JSON.parse(readFileSync(file, 'utf8'));
      const { serial, action, offset = 0 } = data;
      if (!Number.isInteger(serial) || serial < 1 || serial > 2147483647 || last === serial ||
          !Number.isInteger(offset) || offset < 0 || offset > 131064 || !['list', 'clear'].includes(action) ||
          Object.keys(data).some((key) => !['action', 'serial', 'offset'].includes(key))) return;
      last = serial;
      const cleared = action === 'clear';
      if (cleared) names.clear();
      event({ event: 'dnsCache', id: 0, serial, cleared, ...names.page(cleared ? 0 : offset) });
    } catch { /* 拒绝损坏、已撤销或不属于本用户的命令。 */ }
  }
  // 不能只等待变更通知：控件可能在第一次文件检查以前就已发布请求。
  const timer = setInterval(refresh, 250).unref();
  return () => clearInterval(timer);
}

module.exports = { fakeCache, dnsCommands };
