'use strict';

// 仅在隔离测试进程预加载。三条真实 TCP 目标监听同端口、不同回环地址；用落点证明实际路径。
const dns = require('node:dns');
const fs = require('node:fs');
const { basename } = require('node:path');
const role = basename(process.argv[1] ?? '');
const local = role === 'client.js';
const original = dns.lookup;

dns.lookup = function lookup(host, options, callback) {
  if (!['www.baidu.com', 'github.com', 'unknown.test', 'forced.test', 'known.local', 'ipv6.test'].includes(host)) {
    return original.apply(this, arguments);
  }
  fs.appendFileSync(process.env.TEST_DNS_TRACE, host + '\n');
  const unreachable = local && ['unknown.test', 'forced.test'].includes(host);
  const family = host === 'ipv6.test' ? 6 : 4;
  const address = family === 6 ? '::1' : unreachable ? '192.0.2.7' : process.env.TEST_ORIGIN;
  if (options.all) return process.nextTick(callback, null, [{ address, family }]);
  process.nextTick(callback, null, address, family);
};
