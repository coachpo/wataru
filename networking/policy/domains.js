'use strict';

const net = require('node:net');
const { domainToASCII } = require('node:url');

function normalizeHost(host) {
  // 保留 DNS-SD 的下划线和 DNS 查询中的通配标签；不要把 URL 截成一个看似有效的主机。
  if (typeof host !== 'string' || /[\s\0/#?@\\%:[\]]/.test(host)) throw new Error('需要域名或 IP，不是 URL');
  if (host === '.') return host;
  const name = domainToASCII(host).replace(/\.$/, '');
  if (name.length > 253 || name.split('.').some((label) => !/^[a-z0-9_*-]{1,63}$/.test(label))) {
    throw new Error('域名格式错误');
  }
  return name;
}

function domain(text) {
  // 词库大多已是标准的小写 ASCII 域名；保留 IDNA 和数字主机名的完整转换与校验。
  if (typeof text === 'string' && text.length <= 253 && !text.includes('xn--') &&
      /^(?:[a-z0-9_-]{1,63}\.)*[a-z]{2,63}$/.test(text)) return text;
  const name = normalizeHost(text);
  if (net.isIP(name) || name.includes('*') || name === '.') throw new Error('需要不含通配符的域名');
  return name;
}

function matchesSuffix(name, suffix) {
  return name === suffix || name.endsWith('.' + suffix);
}

/** GeoSite 的普通条目包含自身和子域，full: 仅匹配该名称。按标签逐层查询，不反查共享 IP。 */
function siteGroup(entries) {
  const suffixes = new Set();
  const exact = new Set();
  for (const entry of entries) {
    if (entry.startsWith('full:')) exact.add(domain(entry.slice(5)));
    else suffixes.add(domain(entry));
  }

  function has(name) {
    if (!name) return false;
    if (exact.has(name)) return true;
    let start = 0;
    do {
      if (suffixes.has(name.slice(start))) return true;
      start = name.indexOf('.', start) + 1;
    } while (start);
    return false;
  }

  function intersectsSuffix(suffix) {
    if (has(suffix)) return true;
    return some((key) => matchesSuffix(key, suffix));
  }

  function some(matches) {
    for (const key of suffixes) if (matches(key)) return true;
    for (const key of exact) if (matches(key)) return true;
    return false;
  }

  return { has, intersectsSuffix, some };
}

module.exports = { domain, normalizeHost, matchesSuffix, siteGroup };
