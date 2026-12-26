'use strict';

const { fakeCache } = require('./dns-cache.js');
const { Resolver } = require('node:dns/promises');
const { isIP } = require('node:net');
const { createDNS } = require('../dns');
const { parseQuery } = require('../dns/wire.js');
const { V6, parseIP, formatIP, parseRange, contains, coalesce, overlaps } = require('../policy/address.js');
const { domain, matchesSuffix } = require('../policy/domains.js');

const pools = [parseRange('198.18.0.0/15'), parseRange('fd7a:7761:7461:7275::/64')];
const reserved = coalesce(['0.0.0.0/8', '127.0.0.0/8', '169.254.0.0/16', '224.0.0.0/3',
  '::', '::1', 'fe80::/10', 'ff00::/8'].map(parseRange));
const special = ['local', 'lan', 'internal', 'localhost', 'invalid', 'arpa'];

function ipKey(ip) {
  return typeof ip === 'string' && !ip.includes('%') && isIP(ip) ? parseIP(ip) : undefined;
}

function fail(reason) {
  throw Object.assign(new Error('本地 TUN 目标不可用'), { reason });
}

function answer(packet, query, address, ttl = 0, code = 0) {
  const header = Buffer.from(packet.subarray(0, query.end));
  header.writeUInt16BE(0x8080 | (query.flags & 0x0100) | code, 2);
  header.fill(0, 6, 12);
  if (address === undefined) return header;
  header.writeUInt16BE(1, 6);
  const bytes = query.type === 1 ? 4 : 16;
  const rr = Buffer.alloc(12 + bytes);
  rr.writeUInt16BE(0xc00c);
  rr.writeUInt16BE(query.type, 2);
  rr.writeUInt16BE(1, 4);
  rr.writeUInt32BE(ttl, 6);
  rr.writeUInt16BE(bytes, 10);
  const bits = bytes === 4 ? address : address - V6;
  rr.write(bits.toString(16).padStart(bytes * 2, '0'), 12, 'hex');
  return Buffer.concat([header, rr]);
}

// 直连域名绝不交回系统解析器：它可能正由同一组补充 DNS 规则接管。
async function lookup(host, family, servers) {
  const resolver = new Resolver({ timeout: 1500, tries: 1 });
  resolver.setServers(servers);
  return family === 4 ? resolver.resolve4(host) : resolver.resolve6(host);
}

/** 一个实例只服务一次接管，不把历史地址反向猜成域名，也不跨网络保存 DNS 应答。 */
function createNames({ domains = [], fakeIP = false, networks = [], exclude = [], physicalDNS = [], dns = {} },
  { now = () => performance.now(), resolve = lookup } = {}) {
  const { mode: fallback = 'local', upstreams = [], rules = [], ttl = 30, poolSize = 65532 } = dns;
  const modes = new Set(['local', 'proxy', 'custom']);
  if (!modes.has(fallback) || !Number.isInteger(ttl) || ttl < 5 || ttl > 3600 ||
      !Number.isInteger(poolSize) || poolSize < 256 || poolSize > 65532 ||
      upstreams.length > 8 || rules.length > 128) fail('invalid');
  const suffixes = fakeIP ? domains.map((text) => domain(text.replace(/^\./, ''))) : [];
  if (suffixes.some((s) => !s.includes('.') || special.some((name) => matchesSuffix(s, name)))) fail('invalid');
  const bypass = (dns.exclude ?? []).map(domain);
  if (bypass.length > 128 || bypass.some((name) => suffixes.some((s) => matchesSuffix(s, name)))) fail('invalid');
  const excepted = (host) => bypass.some((s) => matchesSuffix(host, s));
  const selected = (host) => suffixes.some((s) => matchesSuffix(host, s));
  const included = coalesce(networks.map(parseRange));
  const excluded = coalesce(exclude.flatMap((item) => {
    if (item.includes('/') || isIP(item)) return [parseRange(item)];
    if (selected(domain(item))) fail('loop');
    return [];
  }));
  if (overlaps(included, reserved) || overlaps(included, pools) || overlaps(included, excluded) ||
      (fakeIP && overlaps(excluded, pools))) fail('loop');
  function eligible(ip) {
    const key = ipKey(ip);
    return key !== undefined && !contains(included, key) && !contains(pools, key) && !contains(reserved, key);
  }
  const local = physicalDNS.filter(eligible);
  const routes = rules.map(({ suffix, mode }) => {
    if (!modes.has(mode)) fail('invalid');
    return { suffix: domain(suffix), mode };
  });
  if (!upstreams.every(eligible) || (!upstreams.length &&
      (fallback === 'custom' || routes.some((r) => r.mode === 'custom')))) fail('invalid');
  function mode(host) {
    return routes.find((r) => matchesSuffix(host, r.suffix))?.mode ?? fallback;
  }

  const leases = fakeCache(pools, ttl, poolSize, now, fail);
  const synthetic = createDNS({
    decide: () => ({ action: 'proxy' }),
    exchange(packet) {
      const q = parseQuery(packet);
      const key = (q.type === 1 || q.type === 28) ? leases.allocate(domain(q.host), q.type) : undefined;
      return answer(packet, q, key, ttl);
    },
  });
  function identify(ip) {
    const key = ipKey(ip);
    if (key === undefined) fail('invalid');
    if (contains(reserved, key) || contains(excluded, key)) fail('loop');
    const family = key >= V6 ? 6 : 4;
    if (contains(pools, key)) return { host: leases.identify(key), family };
    if (!contains(included, key)) fail('outside');
    return { host: formatIP(key), family };
  }

  // 同名同族的并发解析共享一次查询。清理后不接纳上个代次仍在途的应答。
  let pending = new Map();
  async function physical(host, family) {
    const branch = mode(host);
    const servers = branch === 'custom' ? upstreams : local;
    if (branch === 'proxy' || !selected(host) || !servers.length || (family !== 4 && family !== 6)) fail('dns_failed');
    const key = host + ':' + family;
    const generation = pending;
    if (generation.has(key)) return generation.get(key);
    const result = (async () => {
      const ips = await resolve(host, family, servers).catch(() => fail('dns_failed'));
      if (generation !== pending) fail('dns_failed');
      const safe = [];
      for (const ip of ips) {
        const address = ipKey(ip);
        if (eligible(ip) && (address >= V6 ? 6 : 4) === family && !contains(excluded, address)) {
          safe.push(formatIP(address));
        }
      }
      if (!safe.length) fail('loop');
      return safe;
    })();
    generation.set(key, result);
    try { return await result; } finally { generation.delete(key); }
  }
  async function query(packet, rulesFor) {
    if (!fakeIP) fail('outside');
    const question = parseQuery(packet);
    const host = domain(question.host);
    if (!selected(host) || question.cls !== 1) fail('outside');
    if (!excepted(host)) return synthetic.answer(packet, { protocol: 'udp', port: 53 });
    // DNS 时尚无流归属。仅允许明确直连且排他匹配的子域离开 Fake-IP 池；
    // 不缓存这一真实地址，也不把该地址绑定到日后的 TCP 规则。
    const permitted = () => mode(host) !== 'proxy' && rulesFor().allowsDirectDNS(host);
    if (!permitted()) return answer(packet, question, undefined, 0, 5);
    if (![1, 28].includes(question.type)) return answer(packet, question);
    try {
      const [address] = await physical(host, question.type === 1 ? 4 : 6);
      if (permitted()) return answer(packet, question, parseIP(address));
    } catch { /* 上游错误必须向请求方报告，不能回到其他解析器。 */ }
    return answer(packet, question, undefined, 0, 2);
  }

  return {
    identify, physical, query, mode, page: leases.page,
    clear() {
      pending = new Map();
      synthetic.invalidate();
      leases.clear();
    },
    preview(host) {
      if (isIP(host)) return identify(host);
      const name = domain(host);
      if (!selected(name) || excepted(name)) fail('outside');
      return { host: name };
    },
  };
}

module.exports = { createNames, fail };
