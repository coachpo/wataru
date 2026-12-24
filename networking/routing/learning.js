'use strict';

const { canonicalHost } = require('../../core/src/shared/address.js');
const { isIP } = require('node:net');
const { normalizeHost } = require('../policy/domains.js');

const nameOf = (host) => isIP(host) ? canonicalHost(host) : normalizeHost(host);

// 只保留进程内近期目标。不会持久化网络名称，也不把一个域名的结论推广到共享 IP。
const LEARNING_TTL_MS = 5 * 60_000;
const LIMIT = 1024;

function createLearning(now = Date.now) {
  const paths = new Map();
  const key = ({ host, port, app, networkID, protocol }) =>
    JSON.stringify([networkID, app, protocol, nameOf(host), port]);

  function read(target) {
    const id = key(target);
    const item = paths.get(id);
    if (item && item.until > now()) return item.action;
    paths.delete(id);
  }

  function remember({ host, port, app, networkID, protocol }, action) {
    const id = key({ host, port, app, networkID, protocol });
    paths.delete(id);
    if (paths.size >= LIMIT) paths.delete(paths.keys().next().value);
    const until = now() + LEARNING_TTL_MS;
    paths.set(id, { host, port, app, networkID, protocol, action, until });
  }

  function list() {
    const result = [];
    for (const [id, { until, ...item }] of paths) {
      if (until <= now()) paths.delete(id);
      else result.push({ ...item, expiresAt: new Date(until).toISOString() });
    }
    return result;
  }

  // DNS 不带业务端口。只要同域名/应用在当前网络有代理结论就不把查询额外暴露给本机。
  function proxyFor(host, app, networkID) {
    const name = nameOf(host);
    for (const item of paths.values()) {
      if (item.action === 'proxy' && item.app === app && item.networkID === networkID &&
          item.until > now() && nameOf(item.host) === name) return true;
    }
    return false;
  }

  return { read, remember, list, proxyFor, clear: () => paths.clear() };
}

module.exports = { createLearning, LEARNING_TTL_MS };
