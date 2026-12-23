'use strict';

const net = require('node:net');
const os = require('node:os');

function canonical(value) {
  if (net.isIPv6(value)) {
    const ip = new net.SocketAddress({ address: value, family: 'ipv6' }).address;
    if (ip.startsWith('::ffff:') && net.isIPv4(ip.slice(7))) return ip.slice(7);
    return ip;
  }
  return value.toLowerCase().replace(/\.$/, '');
}

// 只用已知绑定地址、字面 IP 和本机回环别名，不为表单校验提前访问 DNS。
function conflicts({ address, port }, server) {
  if (!port || server.port !== port) return false;
  const local = canonical(address);
  const remote = canonical(server.host);
  if (local === remote) return true;
  if (local === 'localhost') return remote === '::1' || remote === '127.0.0.1';
  if (remote === 'localhost') return ['::', '::1', '0.0.0.0', '127.0.0.1'].includes(local);
  if (local !== '::' && !(local === '0.0.0.0' && net.isIPv4(remote))) return false;
  return (net.isIPv4(remote) && remote.startsWith('127.')) ||
    Object.values(os.networkInterfaces()).flat().some((item) => canonical(item.address) === remote);
}

module.exports = { conflicts };
