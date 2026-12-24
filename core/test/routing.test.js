'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const { preflight } = require('../src/control/preflight.js');
const { createLearning, LEARNING_TTL_MS } = require('../../networking/routing/learning.js');
const { WRONG_TOKEN, EXPIRED_CERT_FILE } = require('./fixtures/tls.js');
const { listen } = require('./fixtures/path.js');
const { HOST, FIRST, SECOND, temporary, startExit, startSites, helper, profile, desktop, request, eventual } =
  require('./fixtures/routing-lab.js');

function rule(id, action, options) {
  return { id, action, enabled: true, type: 'domain', value: id, ...options };
}

test('不应答的首选健康探测不能耗尽备用线路的业务建链期限', { timeout: 10000 }, async (t) => {
  const root = temporary(t);
  const site = await startSites(t);
  const exit = await startExit(t, root);
  const blocked = await listen(() => {});
  t.after(() => blocked.close());
  const control = await desktop(t, root, profile(root, exit.port, {
    routes: [{ id: 'one', kind: 'tcp', dialHost: HOST, dialPort: blocked.port },
      { id: 'two', kind: 'tcp', dialHost: HOST, dialPort: exit.port }], connectTimeoutMs: 1800,
  }));
  await eventual(() => blocked.sockets.size > 0);
  assert.deepEqual(await request(control.port, 'github.com', site.port, '/', 'once'), [200, FIRST]);
  assert.deepEqual(site.requests.map((item) => item.body), ['once']);
  const current = await control.snapshot();
  assert.equal(current.metrics.activeRouteID, 'two');
  assert.equal(current.events.find((event) => event.kind === 'tunnel.opened').routeID, 'two');
});

test('智能分流：同一端口三个落点，分别观测两侧 DNS、实际出口、错误响应和累计字节', async (t) => {
  const root = temporary(t);
  const a = await startExit(t, root);
  const b = await startExit(t, root, SECOND);
  const site = await startSites(t);
  const config = profile(root, a.port, {
    capture: { mode: 'system', serviceIDs: ['test'] },
    routes: [
      { kind: 'tcp', id: 'plain', dialHost: HOST, dialPort: a.port },
      { kind: 'tcp', id: 'other', dialHost: HOST, dialPort: b.port, endpointID: 'other-exit' },
    ],
    policy: { mode: 'smart', rules: [rule('forced.test', 'proxy', { endpointID: 'other-exit' })] },
  });
  const control = await desktop(t, root, config);
  const get = (...args) => request(control.port, ...args);
  assert.deepEqual(await get('www.baidu.com', site.port), [200, HOST]);
  assert.deepEqual(await get('github.com', site.port), [200, FIRST]);
  assert.deepEqual(await get('known.local', site.port), [200, HOST]);
  assert.deepEqual(await get('forced.test', site.port, '/error', 'once'), [503, SECOND]);
  assert.deepEqual(await get('github.com', site.port, '/cancel', 'aborted'), [502, '']);
  assert.deepEqual(site.requests.filter((item) => item.method === 'POST').map(({ address, body }) => [address, body]),
    [[SECOND, 'once'], [FIRST, 'aborted']]);
  assert.deepEqual(control.dns(), ['www.baidu.com', 'known.local']);
  assert.deepEqual(a.dns(), ['github.com']);
  assert.deepEqual(b.dns(), ['forced.test']);
  const { metrics, events } = await control.snapshot();
  assert.ok(metrics.directUpBytes > 0 && metrics.directDownBytes > 0);
  assert.ok(metrics.proxyUpBytes > 0 && metrics.proxyDownBytes > 0);
  assert.equal(metrics.upBytes, metrics.directUpBytes + metrics.proxyUpBytes);
  assert.equal(metrics.downBytes, metrics.directDownBytes + metrics.proxyDownBytes);
  assert.equal(metrics.learned.length, 0);
  const hits = events.filter((event) => event.kind === 'tunnel.opened');
  assert.equal(hits[0].routeID, undefined);
  assert.deepEqual(hits.map((event) => [event.action, event.routeID, event.capture]), [
    ['direct', undefined, 'system'], ['proxy', 'plain', 'system'], ['direct', undefined, 'system'],
    ['proxy', 'other', 'system'], ['proxy', 'plain', 'system'],
  ]);
  assert.equal(hits[3].ruleID, 'forced.test');
  assert.equal(hits[3].endpointID, 'other-exit');
  assert.ok(metrics.routes.every((s) => s.healthy && s.checkedAt));
});

test('未分类目标：建链前网络不可达可转代理，学习按网络失效，明确直连绝不转代理', async (t) => {
  const root = temporary(t);
  const site = await startSites(t);
  const exit = await startExit(t, root);
  const config = profile(root, exit.port, {
    routePolicies: { wired: 'locked' }, policy: { mode: 'smart', rules: [rule('forced.test', 'direct')] },
  });
  const { send, port, expected, dns, snapshot } = await desktop(t, root, config);
  const post = (body) => request(port, 'unknown.test', site.port, '/post', body);
  assert.deepEqual(await post('first'), [200, FIRST]);
  assert.deepEqual(await post('second'), [200, FIRST]);
  assert.deepEqual(dns(), ['unknown.test']);
  const learned = (await snapshot()).metrics.learned;
  assert.equal(learned.length, 1);
  assert.equal(learned[0].action, 'proxy');
  assert.equal(learned[0].networkID, 'wifi/one');
  await send('networkChanged', { networkID: 'wired/two', expected });
  const { metrics } = await snapshot();
  assert.equal(metrics.routePolicy, 'locked');
  assert.deepEqual(metrics.learned, []);
  assert.deepEqual(await post('third'), [200, FIRST]);
  await send('clearLearning', { expected });
  assert.deepEqual((await snapshot()).metrics.learned, []);
  assert.deepEqual(await post('fourth'), [200, FIRST]);
  assert.deepEqual(await request(port, 'forced.test', site.port), [502, '']);
  assert.deepEqual(dns(), ['unknown.test', 'unknown.test', 'unknown.test', 'forced.test']);
  assert.deepEqual(exit.dns(), ['unknown.test']);
  assert.deepEqual(site.requests.map((item) => item.body), ['first', 'second', 'third', 'fourth']);
});

test('临时学习按端口、应用、协议、网络和期限隔离，规则固化不依赖缓存', () => {
  let now = 100;
  const cache = createLearning(() => now);
  const target = { host: 'Test.example.', port: 443, app: 'org.one', networkID: 'wifi', protocol: 'tcp' };
  cache.remember(target, 'proxy');
  assert.equal(cache.read({ ...target, host: 'test.example' }), 'proxy');
  for (const change of [{ app: 'org.two' }, { port: 80 }, { protocol: 'udp' }, { networkID: 'wired' }]) {
    assert.equal(cache.read({ ...target, ...change }), undefined);
  }
  now += LEARNING_TTL_MS;
  assert.deepEqual(cache.list(), []);
  assert.equal(cache.read(target), undefined);
});

test('固定映射忽略全局直连和回环，仍向出口提交 OPEN，且不得误开系统接管', async (t) => {
  const root = temporary(t);
  const site = await startSites(t);
  const exit = await startExit(t, root, FIRST, ['--allow-target', '127.0.0.1:1']);
  const config = profile(root, exit.port, { policy: { mode: 'direct' }, fixedTarget: HOST + ':' + site.port });
  for (const mode of ['system', 'transparent', 'tun']) {
    await assert.rejects(preflight({ ...config, capture: { mode } }), { field: 'capture' });
  }
  const control = await desktop(t, root, config);
  await assert.rejects(request(control.port, 'unknown.test', site.port));
  assert.deepEqual(site.requests, []);
  assert.match(exit.log(), /拒绝 \[OPEN\]/);
  assert.deepEqual(control.dns(), []);
});

for (const primary of ['uu', 'cloudflare']) {
  test(primary + ' 优先：双助手的真实 TLS 目标、单线故障、恢复、双线离线均不重启入口或重放 POST', async (t) => {
    const root = temporary(t);
    const site = await startSites(t);
    const a = await startExit(t, root);
    const b = await startExit(t, root, SECOND);
    const uu = helper(root, 'uu', a.port);
    const cf = helper(root, 'cloudflare', b.port);
    const preferUU = primary === 'uu';
    const control = await desktop(t, root, profile(root, a.port, {
      routes: [uu.route, cf.route], policy: { mode: 'proxy' },
      routePolicy: preferUU ? 'preferUU' : 'preferCloudflare',
      connectTimeoutMs: 1200,
    }));
    const waitHealthy = () => eventual(async () => (await control.snapshot()).metrics?.routes.every((s) => s.healthy));
    const post = (body) => request(control.port, 'github.com', site.port, '/', body);
    await waitHealthy();
    assert.deepEqual(await post('one'), [200, preferUU ? FIRST : SECOND]);
    const primaryRoute = preferUU ? uu : cf;
    const fault = preferUU ? { session: 'reconnecting', error: { code: 'session_lost' } } : { error: 'fail' };
    primaryRoute.set(fault);
    await eventual(async () => {
      const row = (await control.snapshot()).metrics.routes.find((s) => s.kind === primary);
      return row.code || row.healthy === false;
    });
    assert.deepEqual(await post('two'), [200, preferUU ? SECOND : FIRST]);
    primaryRoute.set();
    await waitHealthy();
    assert.deepEqual(await post('three'), [200, preferUU ? FIRST : SECOND]);
    await a.stop();
    await b.stop();
    const [status] = await post('must not arrive');
    assert.ok([502, 504].includes(status));
    assert.deepEqual(site.requests.map((r) => r.body), ['one', 'two', 'three']);
    assert.deepEqual(control.dns(), []);
    const current = await control.snapshot();
    assert.equal(current.runID, control.expected.runID);
    assert.equal(current.boundPort, control.expected.boundPort);
  });
}

for (const condition of ['locked', 'auth', 'target', 'certificate']) {
  test('不能因 ' + condition + ' 越过显式线路或未经允许再次提交目标', async (t) => {
    const root = temporary(t);
    const site = await startSites(t);
    const options = condition === 'target' ? ['--allow-target', '127.0.0.1:1'] :
      condition === 'certificate' ? ['--cert-file', EXPIRED_CERT_FILE] : [];
    const a = await startExit(t, root, FIRST, options,
      condition === 'auth' ? { TUNNEL_TOKEN: WRONG_TOKEN.toString('base64url') } : {});
    const b = await startExit(t, root, SECOND);
    const uu = helper(root, 'uu', a.port);
    const cf = helper(root, 'cloudflare', b.port);
    const config = profile(root, a.port, {
      routes: [uu.route, cf.route], policy: { mode: 'proxy' },
      routePolicy: condition === 'locked' ? 'locked' : 'preferUU',
    });
    const control = await desktop(t, root, config);
    await eventual(async () => (await control.snapshot()).transport?.session === 'connected');
    if (condition !== 'locked') {
      await eventual(async () => (await control.snapshot()).metrics.routes.find((s) => s.kind === 'cloudflare').healthy);
    }
    if (condition === 'locked') await a.stop();
    const result = await request(control.port, 'github.com', site.port, '/', 'one');
    assert.equal(result[0], 502);
    assert.deepEqual(site.requests, []);
    assert.deepEqual(b.dns(), []);
    assert.deepEqual(control.dns(), []);
    const { metrics, events } = await control.snapshot();
    const failure = events.find((e) => e.kind === 'tunnel.failed');
    assert.equal(failure.routeID, 'uu');
    if (condition === 'auth') assert.equal(failure.code, 'ERR_TUNNEL_AUTH');
    if (condition === 'certificate') assert.equal(failure.code, 'CERT_HAS_EXPIRED');
    if (condition === 'target') {
      assert.equal(failure.code, 'ERR_TARGET');
      assert.equal(metrics.routes.find((s) => s.kind === 'uu').healthy, true);
    }
  });
}
