'use strict';

const net = require('node:net');
const os = require('node:os');
const dns = require('node:dns');
const { canonicalHost } = require('./address.js');

function canonical(value) {
  const ip = canonicalHost(net.isIPv6(value) ? value.split('%', 1)[0] : value);
  if (ip.startsWith('::ffff:') && net.isIPv4(ip.slice(7))) return ip.slice(7);
  return ip.replace(/\.$/, '');
}

/** 通配监听转为同地址族的本机回环；检查预绑定的地址必须与 accept 看到的四元组一致。 */
function localHost(address) {
  const ip = canonical(address);
  if (ip === '::') return '::1';
  if (ip === '0.0.0.0') return net.isIPv6(address) ? '::ffff:127.0.0.1' : '127.0.0.1';
  return address;
}

// 只用已知绑定地址、字面 IP 和本机回环别名；配置预检和监听就绪检查均不提前访问 DNS。
function conflicts({ address, port }, server) {
  if (!port || server.port !== port) return false;
  const local = canonical(address);
  const remote = canonical(server.host);
  if (local === remote) return true;
  // 连接 IPv4 未指定地址可回到本机，默认的 :: 双栈监听也会接收该连接。
  if (remote === '0.0.0.0' && (local === '127.0.0.1' || local === '::')) return true;
  if (remote === '::' && local === '::1') return true;
  if (local === 'localhost') return remote === '::1' || remote === '127.0.0.1';
  if (remote === 'localhost') return ['::', '::1', '0.0.0.0', '127.0.0.1'].includes(local);
  if (local !== '::' && !(local === '0.0.0.0' && net.isIPv4(remote))) return false;
  return (net.isIPv4(remote) && remote.startsWith('127.')) ||
    Object.values(os.networkInterfaces()).flat().some((item) => canonical(item.address) === remote);
}

/** 同端口固定转发在 accept 时立即拨号，别名回指会递归耗尽连接。保留其他实际拨号候选及顺序。 */
function lookupWithoutListener(listener, lookup) {
  const allowed = (host) => !conflicts(listener, { host, port: listener.port });
  return (hostname, options, callback, signal) => {
    const filter = (error, result, family) => {
      if (error) return callback(error);
      if (options.all) {
        const remaining = result.filter(({ address }) => allowed(address));
        if (remaining.length) return callback(null, remaining);
      } else if (allowed(result)) {
        return callback(null, result, family);
      }
      callback(Object.assign(new Error('转发地址解析到本地监听端口'), { code: 'ERR_SELF' }));
    };
    if (lookup) lookup(hostname, options, filter, signal);
    else dns.lookup(hostname, options, filter);
  };
}

module.exports = { conflicts, localHost, lookupWithoutListener };
