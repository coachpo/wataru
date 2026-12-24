'use strict';

const assert = require('node:assert/strict');
const test = require('node:test');
const { setTimeout: delay } = require('node:timers/promises');
const { CA, TOKEN } = require('../../core/test/fixtures/tls.js');
const { createNetwork } = require('../../networking/routing');
const { latency, resources } = require('../network/performance-stats.js');
const { reply, resolvers, startExit } = require('./lab.js');
const { query, resolver } = require('./messages.js');

// 入口始终用当前代码。出口来自同一工作树的 core，或由 Git 历史提取的原样源码副本。
const directory = process.argv[2] ?? 'core';

for (const host of ['127.0.0.1', '::1']) {
  test('TCP DNS 互通：' + directory + ' → ' + host, { timeout: 30000 }, async (t) => {
    const requests = await resolvers(t, undefined, host);
    const exit = await startExit(t, host, directory);
    const route = { id: 'tcp', endpointID: 'exit', kind: 'tcp', dialHost: '127.0.0.1', dialPort: exit.port };
    const network = createNetwork({ connectTimeoutMs: 5000, heartbeatTimeoutMs: 5000, stallTimeoutMs: 5000 }, {
      profile: {
        policy: { mode: 'proxy' }, capture: { mode: 'transparent', dnsProxy: true }, dnsServers: [host],
        routePolicy: 'locked', selectedRouteID: route.id, endpointID: route.endpointID,
        routes: [{ ...route, identity: { token: TOKEN, ca: CA, servername: 'localhost' } }],
      },
      states: [{ ...route, state: 'ready' }],
    });
    const sample = () => [process.pid, exit.pid].map(resources);
    const results = [];
    for (let round = 0; round < 4; round++) {
      const before = sample();
      const times = [];
      const start = performance.now();
      for (let batch = 0; batch < 4; batch++) {
        await Promise.all(Array.from({ length: 8 }, async (_, i) => {
          const id = round * 32 + batch * 8 + i;
          const packet = query('q' + id + '.test', id % 2 ? 28 : 1, id);
          const began = performance.now();
          const answer = await network.dns.answer(packet, { ...resolver, protocol: id % 4 < 2 ? 'udp' : 'tcp' });
          times.push(performance.now() - began);
          assert.deepEqual(answer, reply(packet, 2));
        }));
      }
      const ms = performance.now() - start;
      const deadline = performance.now() + 5000;
      while (process.getActiveResourcesInfo().includes('TCPSocketWrap')) {
        assert.ok(performance.now() < deadline, '客户端和合成解析器未排空');
        await delay(5);
      }
      const roles = sample().map((row, i) => ({ ...row, cpuMs: row.cpuMs - before[i].cpuMs }));
      results.push({ qps: Math.round(times.length * 1000 / ms), latencyUs: latency(times), roles });
    }
    assert.equal(requests.remote.length, 128);
    assert.equal(new Set(requests.remote.map((packet) => packet.readUInt16BE())).size, 128);
    assert.equal(requests.local.length, 0);
    const log = await exit.stop();
    assert.equal(log.match(/隧道 .* → .*:53/g)?.length, 128);
    assert.doesNotMatch(log, /中断 \[出口\]/);
    console.log(JSON.stringify({ node: process.version, directory, host, results }));
  });
}
