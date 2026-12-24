'use strict';

// 只在隔离角色中预加载。该测试域名仅出口能解析，入口对它发起查询即留下证据。
const dns = require('node:dns');
const fs = require('node:fs');
const { basename } = require('node:path');
const relayModule = require('../../src/shared/relay.js');
const lookup = dns.lookup;
let resolutions = 0;
const role = basename(process.argv[1]);

if (process.env.TUNNEL_TEST_CORK === role) {
  const relay = relayModule.relay;
  let first = true;
  relayModule.relay = (tunnel, socket, ...args) => {
    // 用真实 TCP 写队列保持一次排空等待，避免依赖各平台内核的发送缓冲大小。
    if (first) socket.cork();
    first = false;
    relay(tunnel, socket, ...args);
  };
}
dns.lookup = function (host, options, callback) {
  if (host !== 'only-at-exit.test') return lookup.apply(this, arguments);
  resolutions++;
  if (role !== 'server.js') {
    return process.nextTick(callback, Object.assign(new Error('wrong resolver'), { code: 'ENOTFOUND' }));
  }
  if (options.all) return process.nextTick(callback, null, [{ address: '127.0.0.1', family: 4 }]);
  process.nextTick(callback, null, '127.0.0.1', 4);
};

process.on('message', ({ type }) => {
  if (type !== 'sample') return;
  global.gc?.();
  const resources = {};
  for (const resource of process.getActiveResourcesInfo()) resources[resource] = (resources[resource] ?? 0) + 1;
  process.send({
    type: 'sample', resolutions, resources, memory: process.memoryUsage(),
    fds: process.platform === 'linux' ? fs.readdirSync('/proc/self/fd').length : null,
  });
});
