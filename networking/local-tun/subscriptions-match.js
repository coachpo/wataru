'use strict';

const { isIP } = require('node:net');
const { coalesce, contains, parseIP, parseRange } = require('../policy/address.js');
const { domain, normalizeHost } = require('../policy/domains.js');
const { databaseIndex, readDatabase } = require('../policy/database.js');
const { fail } = require('./names.js');

// 规则中的 * 可跨标签；domain 行为的 provider 则按标签匹配。二者都不执行来源提供的正则。
function glob(pattern, input) {
  const value = Array.from(input.toLowerCase());
  let i = 0, j = 0, star = -1, restart = 0;
  while (j < value.length) {
    if (pattern[i] === '*') {
      star = i++;
      restart = j;
    } else if (pattern[i] === '?' || pattern[i] === value[j]) {
      i++;
      j++;
    } else if (star >= 0) {
      i = star + 1;
      j = ++restart;
    } else return false;
  }
  while (pattern[i] === '*') i++;
  return i === pattern.length;
}

function domainIndex(rules, error) {
  const exact = new Set();
  const suffix = new Set();
  const descendants = new Set();
  const wild = new Map();
  for (const { value, line, type } of rules) {
    if (type !== 'DOMAIN-SET' || value.endsWith('.')) error('域名集合条目无效', line);
    const all = value.startsWith('+.');
    const sub = value.startsWith('.');
    const input = value.slice(all ? 2 : sub ? 1 : 0);
    let name;
    try {
      if (!input.includes('*')) {
        (all ? suffix : sub ? descendants : exact).add(domain(input));
        continue;
      }
      name = normalizeHost(input);
    } catch { error('域名集合条目无效', line); }
    let node = wild;
    for (const label of name.split('.').reverse()) {
      if (label !== '*' && label.includes('*')) error('集合的星号须占据完整的一级域名', line);
      if (!node.has(label)) node.set(label, new Map());
      node = node.get(label);
    }
    if (!sub) node.exact = true;
    if (sub || all) node.descendants = true;
  }
  return (name) => {
    if (!name) return false;
    if (exact.has(name)) return true;
    let states = wild.size ? [wild] : [];
    let end = name.length;
    do {
      const start = name.lastIndexOf('.', end - 1) + 1;
      const tail = name.slice(start);
      if (suffix.has(tail) || (start > 0 && descendants.has(tail))) return true;
      if (states.length) {
        const label = name.slice(start, end);
        const next = [];
        for (const node of states) {
          for (const child of [node.get(label), node.get('*')]) {
            if (!child) continue;
            if (start === 0 ? child.exact : child.descendants) return true;
            if (child.size) next.push(child);
          }
        }
        states = next;
      }
      end = start - 1;
    } while (end > 0);
    return false;
  };
}

function portRanges(value, error, line) {
  return value.split('/').map((part) => {
    if (!/^\d{1,5}(-\d{1,5})?$/.test(part)) error('端口范围无效', line);
    const [min, max = min] = part.split('-').map(Number);
    if (!min || max > 65535 || min > max) error('端口范围无效', line);
    return { min, max };
  });
}

function network({ type, value, line }, error) {
  if (!['IP-CIDR', 'IP-CIDR6'].includes(type)) error('地址集合包含非 IP 规则', line);
  if (!value.includes('/')) error('网段缺少前缀长度', line);
  try { return parseRange(value); } catch { error('地址或前缀无效', line); }
}

function geographic(type, value, line, error) {
  const group = databaseIndex(readDatabase())[type].get(value.toLowerCase());
  if (!group) error('本机规则库缺少所需的 GeoIP 或 GeoSite 分类', line);
  return group;
}

/** 除 RULE-SET 外的单项条件。Geo 数据、域名规范化和双栈范围沿用本地策略。 */
function predicate(rule, error) {
  const { type, value, line, noResolve } = rule;
  if (noResolve && !['IP-CIDR', 'IP-CIDR6', 'GEOIP'].includes(type)) error('该条件不能使用 no-resolve', line);
  switch (type) {
    case 'DOMAIN':
    case 'DOMAIN-SUFFIX': {
      let name;
      try { name = domain(value); } catch { error('规则域名无效', line); }
      return { name: type === 'DOMAIN' ? name : '.' + name };
    }
    case 'DOMAIN-KEYWORD': {
      const term = value.toLowerCase();
      return { test: (c) => c.name?.includes(term) };
    }
    case 'DOMAIN-WILDCARD': {
      const pattern = Array.from(value.toLowerCase());
      return { test: (c) => c.name && glob(pattern, c.name) };
    }
    case 'IP-CIDR':
    case 'IP-CIDR6':
      return { resolve: !noResolve, range: network(rule, error) };
    case 'GEOIP': {
      const ranges = geographic('geoip', value, line, error);
      return { resolve: !noResolve, test: (c) => contains(ranges, c.address) };
    }
    case 'GEOSITE': {
      const sites = geographic('geosite', value, line, error);
      return { test: (c) => sites.has(c.name) };
    }
    case 'DST-PORT':
    case 'SRC-PORT': {
      const ranges = portRanges(value, error, line);
      return { test(c) {
        const port = type === 'DST-PORT' ? c.input.port : c.input.srcPort;
        if (!Number.isInteger(port) || port < 1 || port > 65535) fail('source_unknown');
        return ranges.some(({ min, max }) => min <= port && port <= max);
      } };
    }
    case 'PROCESS-NAME':
    case 'PROCESS-NAME-WILDCARD': {
      const name = value.toLowerCase();
      const pattern = Array.from(name);
      return { owner: true, test: (c) => type === 'PROCESS-NAME'
        ? c.process.toLowerCase() === name : glob(pattern, c.process) };
    }
    case 'NETWORK':
      if (!['tcp', 'udp'].includes(value.toLowerCase())) error('网络协议无效', line);
      // 本层只接收 TCP 建链请求，UDP 和系统 DNS 不经此路径。
      return { test: () => value.toLowerCase() === 'tcp' };
    case 'MATCH':
      if (value !== '') error('MATCH 不接受条件', line);
      return { test: () => true };
    default:
      error('不支持的订阅规则类型或嵌套集合', line);
  }
}

// 只合并相邻的同类条件。解析权限、进程查询和其他条件都是分段边界。
// 多个前缀或后缀同时命中时取最早一条，不是最长匹配；行号不是列表次序。
function indexed(rules) {
  const result = [];
  for (const [rank, rule] of rules.entries()) {
    let tail = result.at(-1);
    if (rule.name) {
      if (!tail?.names) {
        tail = { names: new Map() };
        result.push(tail);
      }
      if (!tail.names.has(rule.name)) tail.names.set(rule.name, { rank, decision: rule.decision });
    } else if (rule.range) {
      if (!tail?.blocks || tail.resolve !== rule.resolve) {
        tail = { blocks: new Map(), resolve: rule.resolve };
        result.push(tail);
      }
      const { start, end } = rule.range;
      // 区间长度是二的幂；负长度作为掩码只去掉主机位，保留双栈地址空间标志。
      const mask = start - end;
      if (!tail.blocks.has(mask)) tail.blocks.set(mask, new Map());
      const prefixes = tail.blocks.get(mask);
      if (!prefixes.has(start)) prefixes.set(start, { rank, decision: rule.decision });
    } else result.push(rule);
  }
  return result;
}

function lookup({ names, blocks }, { name, address }) {
  let first;
  if (names && name) {
    first = names.get(name);
    const dotted = '.' + name;
    for (let i = 0; i !== -1; i = dotted.indexOf('.', i + 1)) {
      const hit = names.get(dotted.slice(i));
      if (hit && (!first || hit.rank < first.rank)) first = hit;
    }
  }
  if (blocks && address !== undefined) {
    for (const [mask, prefixes] of blocks) {
      const hit = prefixes.get(address & mask);
      if (hit && (!first || hit.rank < first.rank)) first = hit;
    }
  }
  return first;
}

function provider({ rules, behavior }, error) {
  if (behavior !== 'classical' && rules.some((rule) => rule.noResolve)) error('集合内的解析选项无效');
  let conditions;
  if (behavior === 'domain') {
    const matches = domainIndex(rules, error);
    conditions = [{ test: (c) => matches(c.name) }];
  } else if (behavior === 'ipcidr') {
    const ranges = coalesce(rules.map((rule) => network(rule, error)));
    conditions = [{ resolve: true, test: (c) => contains(ranges, c.address) }];
  } else if (behavior === 'classical') {
    conditions = indexed(rules.map((rule) => predicate(rule, error)));
  } else error('规则集行为无效');
  return { conditions, requiresDNS: conditions.some(({ resolve }) => resolve) };
}

function condition(rule, providers, error) {
  if (rule.type !== 'RULE-SET') return predicate(rule, error);
  const set = providers.get(rule.value);
  if (!set) error('未找到已确认的规则集', rule.line);
  return { set, noResolve: rule.noResolve };
}

async function first(rules, context, noResolve = false) {
  const { input, checked } = context;
  for (const rule of rules) {
    if (rule.set) {
      // 同一集合可能重复引用。已解析的地址能供后续 no-resolve 使用；
      // 因此只可在相同的地址可见性和解析权限下复用结论。
      const key = context.address !== undefined ? 'known' : rule.noResolve ? 'skip' : 'query';
      let results = checked.get(rule.set);
      if (!results) checked.set(rule.set, results = {});
      results[key] ??= !!await first(rule.set.conditions, context, rule.noResolve);
      if (results[key]) return rule;
      continue;
    }
    if (rule.owner && !context.process) {
      context.process = (await input.getOwner?.())?.process;
      if (!context.process) fail('owner_unknown');
    }
    if (rule.resolve && !noResolve && context.address === undefined) {
      if (input.preview) fail('resolution_required');
      if (!input.resolve) fail('dns_failed');
      const ip = await input.resolve(context.name, input.family);
      if (typeof ip !== 'string' || isIP(ip) !== input.family) fail('dns_failed');
      context.address = parseIP(ip);
    }
    if (rule.test) {
      if (rule.test(context)) return rule;
    } else {
      const hit = lookup(rule, context);
      if (hit) return hit;
    }
  }
}

async function match(rules, input) {
  const address = parseIP(input.host);
  const name = address === undefined ? domain(input.host) : undefined;
  const found = await first(rules, { input, address, name, checked: new Map(), process: input.owner?.process });
  return found?.decision;
}

module.exports = { provider, condition, indexed, match };
