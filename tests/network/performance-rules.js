'use strict';

const assert = require('node:assert/strict');
const { createPolicy } = require('../../networking/policy');
const { routesFor } = require('../../core/src/client/packet-routes.js');
const { latency, resources } = require('./performance-stats.js');

// 只测地址分类，不拨号。不把首个国内/境外分类的索引开销摊入热查询。
function snapshot() {
  global.gc();
  return { ...resources(process.pid), heapKiB: Math.round(process.memoryUsage().heapUsed / 1024) };
}

const cases = [
  ['www.baidu.com', 'direct'], ['www.google.com', 'proxy'],
  ['114.114.114.114', 'direct'], ['8.8.8.8', 'proxy'],
  ['2400:3200::1', 'direct'], ['2001:4860:4860::8888', 'proxy'],
  ['only-at-exit.test', 'auto'],
];
const before = snapshot();
const start = performance.now();
const policy = createPolicy();
console.log(JSON.stringify({ version: policy.version, initMs: performance.now() - start, before, loaded: snapshot() }));
for (const [host, expected] of cases) {
  const tick = performance.now();
  const { action, reason } = policy.decide({ host });
  const coldMs = performance.now() - tick;
  assert.equal(action, expected, host);
  console.log(JSON.stringify({ host, action, reason, coldMs, ...snapshot() }));
}
const timings = [];
const cpu = process.cpuUsage();
for (let i = 0; i < 10000; i++) {
  for (const [host, expected] of cases) {
    const tick = performance.now();
    const { action } = policy.decide({ host });
    timings.push(performance.now() - tick);
    assert.equal(action, expected, host);
  }
}
const { user, system } = process.cpuUsage(cpu);
console.log(JSON.stringify({
  calls: timings.length, meanUs: timings.reduce((a, b) => a + b) * 1000 / timings.length,
  p50p95Us: latency(timings), cpuMs: (user + system) / 1000, final: snapshot(),
}));

async function plans() {
  const foreign = { id: 'foreign', type: 'geoip', value: 'foreign' };
  const resolvers = ['1.1.1.1', '2606:4700:4700::1111'];
  // 大范围直连规则不得覆盖明确选择的隧道解析器。
  const dns = resolvers.map((value) => ({ id: 'dns-' + value, type: 'ip', value, action: 'proxy' }));
  for (const profile of [
    { mode: 'smart' },
    { mode: 'smart', rules: [...dns, { ...foreign, action: 'direct' }] },
    { mode: 'custom', defaultAction: 'direct', rules: [{ ...foreign, action: 'proxy' }] },
  ]) {
    const engine = createPolicy(profile);
    const tick = performance.now();
    const plan = await routesFor({
      profile: { routes: [], capture: { mode: 'tun' } }, resolvers, outside: () => [],
      routes: (bypass, tunnelDNS) => engine.routes({ bypass, tunnelDNS }),
    }, { mtu: 1280, peerAddress: '127.0.0.1' });
    const bytes = Buffer.byteLength(JSON.stringify({ ok: true, ...plan }) + '\n');
    console.log(JSON.stringify({
      profile, planMs: performance.now() - tick, bytes,
      included: plan.includedRoutes.length, excluded: plan.excludedRoutes.length,
    }));
  }
}

plans().catch((error) => { console.error(error); process.exitCode = 1; });
