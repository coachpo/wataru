'use strict';

const { coalesce, contains, overlaps, parseIP, parseRange, subtract, cidrs } = require('./address.js');
const { domain, matchesSuffix, normalizeHost } = require('./domains.js');
const { databaseIndex, readDatabase, installDatabase, updateDatabase } = require('./database.js');

const modes = new Set(['smart', 'proxy', 'auto', 'custom', 'direct']);
const actions = new Set(['direct', 'proxy', 'auto']);
const system = coalesce(['0.0.0.0', '127.0.0.0/8', '224.0.0.0/4', '255.255.255.255', '::', '::1', 'ff00::/8'].map(parseRange));
const lan = coalesce([
  '10.0.0.0/8', '100.64.0.0/10', '169.254.0.0/16', '172.16.0.0/12', '192.168.0.0/16', 'fc00::/7', 'fe80::/10',
].map(parseRange));

function localName(name) {
  return !name.includes('.') || ['local', 'lan', 'internal', 'home.arpa'].some((suffix) => matchesSuffix(name, suffix));
}

function identify({ host, ip, app }) {
  try {
    let address;
    let name;
    if (host !== undefined) {
      if (host.startsWith('[') && host.endsWith(']')) host = host.slice(1, -1);
      address = parseIP(host);
      if (address === undefined) {
        const ascii = normalizeHost(host);
        address = parseIP(ascii); // WHATWG 的数字主机名（例如 127.1）可能规范化为 IPv4。
        if (address === undefined) name = ascii;
      }
    }
    if (address === undefined && ip != null) {
      address = parseIP(ip);
      if (address === undefined) throw new Error('目标 IP 格式错误');
    }
    if (address === undefined && !name) throw new Error('缺少目标域名或 IP');
    return { address, name, app };
  } catch (error) {
    throw Object.assign(error, { code: 'ERR_POLICY_TARGET' });
  }
}

function predicate({ type, value }, db) {
  if (typeof value !== 'string' || !value.trim()) throw new Error('缺少匹配值');
  switch (type) {
    case 'app': return { app: value };
    case 'domain': return { domain: domain(value) };
    case 'suffix': return { suffix: domain(value.replace(/^\./, '')) };
    case 'ip':
    case 'cidr':
      if ((type === 'cidr') !== value.includes('/')) throw new Error('请区分单个 IP 和 CIDR 网段');
      return { ranges: [parseRange(value)] };
    case 'geoip':
    case 'geosite': {
      const group = db[type].get(value.toLowerCase());
      if (!group) throw new Error('未知的 ' + type + ' 分类：' + value);
      return type === 'geoip' ? { ranges: group } : { site: group };
    }
    default: throw new Error('未知的规则类型');
  }
}

function compileRule(rule, index, seen, db) {
  const { id, enabled = true, type, value, action, endpointID, routeID } = rule;
  const position = index + 1;
  try {
    if (typeof id !== 'string' || !id.trim() || seen.has(id)) throw new Error('规则 ID 缺失或重复');
    seen.add(id);
    if (typeof enabled !== 'boolean') throw new Error('启用状态无效');
    if (action !== 'proxy' && action !== 'direct') throw new Error('需要指定直连或代理');
    const result = { action, ruleID: id, reason: '用户规则 ' + position + ' · ' + type + ' ' + value };
    for (const [field, selection] of Object.entries({ endpointID, routeID })) {
      if (selection == null) continue;
      if (action !== 'proxy') throw new Error('直连规则不能指定出口或线路');
      if (typeof selection !== 'string' || !selection.trim()) throw new Error('出口或线路标识无效');
      result[field] = selection;
    }
    return { ...predicate(rule, db), result, position, enabled };
  } catch (error) {
    throw new Error('规则 ' + position + '：' + error.message);
  }
}

function matches(test, { name, app, address }) {
  if ('ranges' in test) return address !== undefined && contains(test.ranges, address);
  if (test.app) return test.app === app;
  if (test.domain) return test.domain === name;
  if (test.suffix) return name && matchesSuffix(name, test.suffix);
  return name && test.site.has(name);
}

function intersects(a, b) {
  if (a.ranges || b.ranges) return a.ranges && b.ranges && overlaps(a.ranges, b.ranges);
  if (a.app || b.app) return a.app === b.app;
  if (a.domain) return matches(b, { name: a.domain });
  if (b.domain) return matches(a, { name: b.domain });
  if (a.suffix && b.suffix) return matchesSuffix(a.suffix, b.suffix) || matchesSuffix(b.suffix, a.suffix);
  if (a.suffix) return b.site.intersectsSuffix(a.suffix);
  if (b.suffix) return a.site.intersectsSuffix(b.suffix);
  return a.site === b.site || a.site.some(b.site.has) || b.site.some(a.site.has);
}

function findConflicts(rules) {
  const conflicts = [];
  for (const [i, rule] of rules.entries()) {
    if (rule.result.action === 'proxy' && ((rule.ranges && overlaps(system, rule.ranges)) ||
        matchesSuffix(rule.domain ?? rule.suffix ?? '', 'localhost'))) {
      conflicts.push('规则 ' + rule.position + ' 涉及系统保留地址；这些地址始终直连。');
    }
    for (let j = 0; j < i; j++) {
      const first = rules[j];
      if (!intersects(first, rule)) continue;
      const same = ['action', 'endpointID', 'routeID'].every((key) => first.result[key] === rule.result[key]);
      conflicts.push('规则 ' + first.position + ' 与 ' + rule.position + (same ? ' 匹配重叠' : ' 动作冲突') +
        '；重叠部分采用规则 ' + first.position + '。');
    }
  }
  return conflicts;
}

function ipRoute(ranges, action, reason) {
  return { ranges, result: { action, reason } };
}

// 只检查尚未被更高优先级规则认领的部分。例如先直连一个线路端点，
// 再代理其余整个网段是可表达的；调换两条规则的顺序则不能静默放行该端点。
function checkInfrastructure(overrides, outside, resolvers) {
  let bypass = subtract(outside, system);
  let dns = resolvers;
  for (const { ranges, result } of overrides) {
    if (!ranges || (!bypass.length && !dns.length)) continue;
    if (result.action === 'proxy') {
      if (overlaps(bypass, ranges)) {
        throw Object.assign(new Error(result.reason + '：强制代理范围与 TUN 防循环排除项冲突。'),
          { code: 'ERR_POLICY_BYPASS_ROUTE', field: 'policy' });
      }
      dns = subtract(dns, ranges);
    } else {
      if (overlaps(dns, ranges)) {
        throw Object.assign(new Error(result.reason + '：强制直连范围与隧道 DNS 地址冲突。'),
          { code: 'ERR_POLICY_DNS_ROUTE', field: 'dnsServers' });
      }
      bypass = subtract(bypass, ranges);
    }
  }
}

function buildPolicy({ mode = 'smart', defaultAction = 'proxy', unknownAction = 'auto', rules = [] }, db) {
  if (!modes.has(mode) || !actions.has(defaultAction) || !actions.has(unknownAction) || !Array.isArray(rules)) {
    throw new Error('分流模式、默认动作或规则集合无效');
  }
  const seen = new Set();
  const overrides = rules.map((rule, index) => compileRule(rule, index, seen, db)).filter((rule) => rule.enabled);
  const fallback = {
    smart: { action: unknownAction, reason: '未分类目标' },
    custom: { action: defaultAction, reason: '自定义默认动作' },
    direct: { action: 'direct', reason: '全局直连' },
    proxy: { action: 'proxy', reason: '全局代理' },
    auto: { action: 'auto', reason: '自动代理' },
  }[mode];

  // 同一有序决策表既用于逐流判定，也用于在接管前投影地址路由。
  const table = [
    ipRoute(system, 'direct', '本机回环或系统保留地址'),
    { suffix: 'localhost', result: { action: 'direct', reason: '本机名称' } },
    ...overrides,
  ];
  if (mode !== 'proxy') {
    table.push(ipRoute(lan, 'direct', '局域网或私有地址'),
      { site: { has: (name) => name && localName(name) }, result: { action: 'direct', reason: '内网名称' } });
  }
  if (mode === 'smart') {
    table.push(
      { get site() { return db.geosite.get('cn'); }, result: { action: 'direct', reason: 'GeoSite · 中国大陆' } },
      { get site() { return db.geosite.get('foreign'); }, result: { action: 'proxy', reason: 'GeoSite · 境外' } },
      { get ranges() { return db.geoip.get('cn'); }, result: { action: 'direct', reason: 'GeoIP · 中国大陆' } },
      { get ranges() { return db.geoip.get('foreign'); }, result: { action: 'proxy', reason: 'GeoIP · 境外' } },
    );
  }

  function decide(target) {
    if (target.component === true) return { action: 'direct', reason: 'TwinFerry 组件自身通信' };
    const identity = identify(target);
    if (identity.name === '.') return { action: 'direct', reason: '根域查询' };
    const match = table.find((entry) => matches(entry, identity));
    return { ...(match?.result ?? fallback) };
  }

  // IP 包不存在可安全“重拨”的 TCP 建链阶段；auto 只在流式入口允许尝试直连。
  function routes({ bypass = [], tunnelDNS = [] } = {}) {
    const unsupported = overrides.filter(({ ranges, result }) => !ranges || result.endpointID || result.routeID)
      .map(({ result }) => result.ruleID);
    const captureDefault = fallback.action !== 'direct';
    const outside = coalesce(bypass.map(parseRange));
    const resolvers = coalesce(tunnelDNS.map((ip) => {
      const key = parseIP(ip);
      if (key === undefined || ip.includes('%') || contains(system, key) || contains(outside, key)) {
        throw Object.assign(new Error('隧道 DNS 需要有效的独立 IP，不能使用系统保留地址或排除地址：' + ip),
          { code: 'ERR_POLICY_DNS_ROUTE', field: 'dnsServers' });
      }
      return { start: key, end: key + 1n };
    }));
    checkInfrastructure(overrides, outside, resolvers);
    const plans = [ipRoute(outside, 'direct'), ipRoute(resolvers, 'proxy'), ...table];
    let exceptions = [];
    for (const entry of plans.reverse()) {
      if (!('ranges' in entry)) continue;
      const capture = entry.result.action !== 'direct';
      if (capture !== captureDefault) exceptions = exceptions.length ? coalesce(exceptions.concat(entry.ranges)) : entry.ranges;
      else if (exceptions.length) exceptions = subtract(exceptions, entry.ranges);
    }
    const prefixes = cidrs(exceptions);
    if (!captureDefault) return { included: prefixes, excluded: [], unsupported };
    // 排除整个地址族时不下发相互矛盾的两条 /0。
    const defaults = ['0.0.0.0/0', '::/0'];
    const included = defaults.filter((prefix) => !prefixes.includes(prefix));
    const excluded = included.length === defaults.length ? prefixes : prefixes.filter((prefix) => !defaults.includes(prefix));
    return { included, excluded, unsupported };
  }

  return { decide, routes, conflicts: findConflicts(overrides), version: db.version };
}

/** 输入仅限业务目标。固定映射、出口拨号和引导解析不能当作业务请求调用。 */
function createPolicy(profile = {}, database = readDatabase()) {
  try {
    return buildPolicy(profile, databaseIndex(database));
  } catch (error) {
    throw Object.assign(error, { code: 'ERR_POLICY', field: 'policy' });
  }
}

module.exports = { createPolicy, readDatabase, installDatabase, updateDatabase };
