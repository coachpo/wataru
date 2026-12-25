'use strict';

const { isIP } = require('node:net');
const { lstatSync, readFileSync } = require('node:fs');
const { isAbsolute } = require('node:path');
const { createPolicy } = require('../policy');
const { fail } = require('./names.js');

function validID(value) {
  return typeof value === 'string' && /^[A-Za-z0-9._:-]{1,128}$/.test(value);
}

function predicate(rule) {
  const { type, value } = rule;
  if (typeof value !== 'string' || !value.trim() || value.includes('\0')) fail('invalid');
  switch (type) {
    case 'process':
    case 'bundle':
      return ({ owner }) => {
        if (!owner?.[type]) fail('owner_unknown');
        return owner[type] === value;
      };
    case 'port': {
      if (!/^\d{1,5}(-\d{1,5})?$/.test(value)) fail('invalid');
      const [lo, hi = lo] = value.split('-').map(Number);
      if (lo < 1 || hi > 65535 || lo > hi) fail('invalid');
      return ({ port }) => port >= lo && port <= hi;
    }
    case 'keyword': {
      const keyword = value.toLowerCase();
      return ({ host }) => !isIP(host) && host.includes(keyword);
    }
    case 'domain':
    case 'suffix':
    case 'ip':
    case 'cidr':
    case 'geoip':
    case 'geosite': {
      // 沿用已有分流器的名称规范化、双栈范围和离线分类，不能先按规则种类重新排序。
      const policy = createPolicy({ mode: 'proxy', rules: [rule] });
      return ({ host }) => policy.decide({ host }).ruleID === rule.id;
    }
    default: fail('unsupported');
  }
}

function compile({ profile = {}, defaultEntry, dns }, groups) {
  if ((profile.mode ?? 'proxy') !== 'proxy') fail('unsupported');
  if (defaultEntry !== 'reject') groups.validate(defaultEntry);
  const seen = new Set();
  const rules = [];
  for (const rule of profile.rules ?? []) {
    if (!validID(rule.id) || seen.has(rule.id) || (rule.enabled != null && typeof rule.enabled !== 'boolean')) {
      fail('invalid');
    }
    seen.add(rule.id);
    if (rule.enabled === false) continue;
    if (rule.routeID != null || !['proxy', 'direct', 'reject'].includes(rule.action)) fail('invalid');
    if (rule.action !== 'proxy' && rule.endpointID != null) fail('invalid');
    const destination = rule.action === 'proxy' ? rule.endpointID ?? defaultEntry : rule.action;
    if (rule.action === 'proxy' && (destination === 'direct' || destination === 'reject')) fail('invalid');
    if (destination !== 'reject') groups.validate(destination);
    rules.push({ id: rule.id, destination, type: rule.type, matches: predicate({ ...rule, action: 'proxy' }) });
  }
  return {
    // 排除 Fake-IP 会把真实地址交给系统；此时还没有应用、业务端口或解析后的地址。
    // 未能排除更高优先级规则时，不允许查询或按 IP 猜测以后连接的域名。
    allowsDirectDNS(host) {
      for (const rule of rules) {
        if (!['domain', 'suffix', 'keyword', 'geosite'].includes(rule.type)) return false;
        if (rule.matches({ host })) {
          return rule.destination === 'direct' && ['domain', 'suffix'].includes(rule.type);
        }
      }
      return false;
    },
    async choose(input) {
      for (const rule of rules) {
        // 仅在真正抵达来源规则时查询归属，较高优先级的明确匹配无需提交应用信息。
        if (rule.type === 'process' || rule.type === 'bundle') input.owner = await input.getOwner();
        let subject = input;
        if (dns?.matchAddresses === true && !isIP(input.host) && ['ip', 'cidr', 'geoip'].includes(rule.type)) {
          // 只为本条条件取地址；后续条件仍看到原域名，代理也不会拿到假 IP。
          const ip = await input.resolve(input.host, input.family);
          if (isIP(ip) !== input.family) fail('dns_failed');
          subject = { ...input, host: ip };
        }
        if (rule.matches(subject)) return { destination: rule.destination, ruleID: rule.id, reason: 'rule' };
      }
      return { destination: defaultEntry, reason: 'default' };
    },
  };
}

// 在开始判定新流时一次性取出完整快照。正在等待归属或物理 DNS 的流仍使用旧版。
function createRules(config, groups, { preview, event }) {
  let current = compile(config, groups);
  const file = config.profilePath;
  if (preview || !file) return () => current;
  if (!isAbsolute(file)) fail('invalid');
  let observed;
  return (id) => {
    let revision;
    try {
      const stat = lstatSync(file, { bigint: true, throwIfNoEntry: false });
      if (!stat && observed === undefined) return current;
      revision = stat ? [stat.dev, stat.ino, stat.mtimeNs, stat.size].join(':') : 'missing';
      if (revision === observed) return current;
      if (!stat?.isFile()) fail('invalid');
      const profile = JSON.parse(readFileSync(file, 'utf8'));
      if (profile?.mode !== 'proxy' || !Array.isArray(profile.rules) ||
          Object.keys(profile).some((key) => key !== 'mode' && key !== 'rules')) fail('invalid');
      current = compile({ defaultEntry: config.defaultEntry, dns: config.dns, profile }, groups);
      observed = revision;
    } catch {
      const failed = revision ?? 'unreadable';
      if (failed !== observed) event({ event: 'profile', id, ok: false });
      observed = failed;
      return current;
    }
    event({ event: 'profile', id, ok: true });
    return current;
  };
}

module.exports = { createRules, validID };
