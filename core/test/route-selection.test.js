'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const { once } = require('node:events');
const { setImmediate } = require('node:timers/promises');
const dns = require('node:dns');
const net = require('node:net');
const { createSelection } = require('../../networking/routing/selection.js');
const { createNetwork } = require('../../networking/routing');
const { preflight } = require('../src/control/preflight.js');
const { routesFor } = require('../src/client/packet-routes.js');
const { HOST, FIRST, temporary, startExit, startSites, profile, desktop, request } =
  require('./fixtures/routing-lab.js');

function selection(options) {
  const routes = ['uu', 'cloudflare'].map((kind, i) => ({ kind, id: kind, endpointID: 'exit', identity: {},
    dialHost: HOST, dialPort: i + 1, session: 'connected', state: 'ready' }));
  const config = { connectTimeoutMs: 2000, heartbeatTimeoutMs: 5000 };
  const path = { routes, endpointID: 'exit', selectedRouteID: 'uu', networkID: 'wifi/a',
    routePolicy: 'automatic', routePolicies: { metered: 'locked' }, policy: { mode: 'auto' }, capture: { mode: 'manual' },
    ...options };
  const selector = createSelection(path, config);
  selector.update(routes);
  return { selector, config, routes, path };
}

function checkLatency(selector, id, duration) {
  const entry = selector.entries.get(id);
  selector.record(entry, entry.generation, performance.now() - duration, { stage: 'AUTH' });
}

test('自动选线按认证耗时及波动、故障和恢复选同身份通路，切网重置样本', async (t) => {
  t.mock.method(performance, 'now', () => 10_000);
  const { selector } = selection();
  const connect = async () => (await selector.connect({}, new AbortController().signal, async () => ({}))).routeID;
  checkLatency(selector, 'uu', 100);
  checkLatency(selector, 'cloudflare', 40);
  assert.equal(await connect(), 'cloudflare');
  checkLatency(selector, 'cloudflare', 300);
  assert.equal(await connect(), 'cloudflare', '仅一次跳变不能让选路来回抖动');
  const error = Object.assign(new Error('offline'), { code: 'ECONNRESET' });
  const selected = await selector.connect({}, new AbortController().signal, async ({ server }) => {
    if (server.port === 2) throw error;
    return {};
  });
  assert.equal(selected.routeID, 'uu');
  assert.equal(await connect(), 'uu');
  for (let i = 0; i < 10; i++) checkLatency(selector, 'cloudflare', 20);
  assert.equal(await connect(), 'cloudflare');
  selector.networkChanged('wired/b');
  assert.equal(await connect(), 'uu');
});

for (const stage of ['waiting', 'opening', 'late']) {
  test('切网变更锁定时撤销原候选集：' + stage, async () => {
    const { selector, routes } = selection();
    const entered = Promise.withResolvers();
    const later = Promise.withResolvers();
    const calls = [];
    let destroyed = false;
    if (stage === 'waiting') selector.update(routes.map((item) => ({ ...item, state: 'starting' })));
    const opening = selector.connect({}, new AbortController().signal, async ({ server }, signal) => {
      calls.push(server.port);
      entered.resolve();
      if (stage === 'opening') {
        await once(signal, 'abort');
        throw signal.reason;
      }
      return later.promise;
    });
    if (stage !== 'waiting') await entered.promise;
    const rejected = assert.rejects(opening, { code: 'ERR_NETWORK_CHANGED' });
    selector.networkChanged('metered/b');
    selector.update([{ ...routes[0], state: 'failed' }, routes[1]]);
    later.resolve({ destroy() { destroyed = true; } });
    await rejected;
    assert.deepEqual(calls, stage === 'waiting' ? [] : [1]);
    assert.equal(destroyed, stage === 'late');
    assert.equal(selector.sample().routePolicy, 'locked');
    assert.equal(selector.sample().activeRouteID, undefined);
    await assert.rejects(selector.connect({}, new AbortController().signal, () => assert.fail('不得改走备线')),
      { code: 'ERR_ROUTE_UNAVAILABLE' });
  });
}

test('传输候选时间片只覆盖认证之前，不截短已收到 AUTH 的目标拨号期限', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const { selector } = selection();
  const controller = new AbortController();
  const attempts = [];
  const first = Promise.withResolvers();
  const second = Promise.withResolvers();
  const connected = selector.connect({}, controller.signal, async ({ server }, signal, authenticated) => {
    attempts.push(server.port);
    if (server.port === 1) {
      first.resolve();
      await once(signal, 'abort');
      throw signal.reason;
    }
    authenticated();
    return {};
  });
  await first.promise;
  t.mock.timers.tick(1001);
  assert.equal((await connected).routeID, 'cloudflare');
  assert.deepEqual(attempts, [1, 2]);
  const next = selector.connect({}, controller.signal, async ({ server }, signal, authenticated) => {
    attempts.push(server.port);
    authenticated();
    second.resolve(signal);
    await setImmediate();
    return {};
  });
  const pending = await second.promise;
  t.mock.timers.tick(1500);
  assert.ok(!pending.aborted);
  assert.equal((await next).routeID, 'cloudflare');
  assert.deepEqual(attempts, [1, 2, 2]);
});

for (const code of ['ETIMEDOUT', 'ECONNRESET', 'ECONNREFUSED']) {
  test('未知目标仅限发送数据前允许的直连错误转代理：' + code, async (t) => {
    const { config, routes, path } = selection();
    const network = createNetwork(config, { profile: path, states: routes });
    const direct = t.mock.method(net, 'connect', () => {
      const socket = new net.Socket();
      process.nextTick(() => socket.destroy(Object.assign(new Error('connect failed'), { code })));
      return socket;
    });
    const remote = t.mock.fn(async () => ({}));
    const args = { remote, onStage() {}, signal: new AbortController().signal };
    const pending = network.tcp({ host: 'new.test', port: 80 }, args);
    if (code === 'ECONNREFUSED') await assert.rejects(pending, { code });
    else {
      const { learned } = await pending;
      assert.deepEqual(network.sample().learned, []);
      learned();
      assert.equal(network.sample().learned[0].action, 'proxy');
    }
    assert.equal(direct.mock.callCount(), 1);
    assert.equal(remote.mock.callCount(), code === 'ECONNREFUSED' ? 0 : 1);
  });
}

test('备用线路抖动不取消无关直连 DNS；本地应用的真实地址按原查询交付', async (t) => {
  const { config, routes, path } = selection();
  const server = net.createServer((socket) => socket.end('direct'));
  server.listen(0, HOST);
  await once(server, 'listening');
  t.after(() => server.close());
  const network = createNetwork(config, { profile: path, states: routes });
  const lookup = Promise.withResolvers();
  t.mock.method(dns, 'lookup', (_host, options, done) => {
    lookup.resolve(() => options.all ? done(null, [{ address: HOST, family: 4 }]) : done(null, HOST, 4));
  });
  const pending = network.tcp({ host: 'printer.local', port: server.address().port }, {
    remote() { assert.fail('局域网不应改走备用线'); }, onStage() {}, signal: new AbortController().signal,
  });
  const release = await lookup.promise;
  network.update([{ ...routes[0], state: 'backoff' }, routes[1]]);
  release();
  const { tunnel } = await pending;
  let received = '';
  for await (const chunk of tunnel) received += chunk;
  tunnel.end();
  assert.equal(received, 'direct');
});

test('外层 TCP 的 zone 和 IPv4-mapped 地址不受固定目标编码限制；真实 TLS 出口仅一个名额仍可用', async (t) => {
  const root = temporary(t);
  const exit = await startExit(t, root, FIRST, ['--max-connections', '1']);
  const site = await startSites(t);
  const config = profile(root, exit.port);
  for (const host of ['fe80::abcd%en0', '::ffff:127.0.0.1']) {
    config.dialHost = config.routes[0].dialHost = host;
    await preflight(config);
  }
  const control = await desktop(t, root, config);
  assert.deepEqual(await request(control.port, 'github.com', site.port), [200, FIRST]);
  assert.deepEqual(exit.dns(), ['github.com']);
});

test('地址 TUN 拒绝空路由、不可表达的规则和依赖隧道本身的引导 DNS', async (t) => {
  const root = temporary(t);
  const config = profile(root, 1, { capture: { mode: 'tun', mtu: 1280 } });
  await assert.rejects(preflight({ ...config, policy: { mode: 'direct' } }), { field: 'policy' });
  await assert.rejects(preflight({ ...config, policy: { rules: [
    { type: 'app', value: 'org.mac.app', action: 'proxy', id: 'hidden-id' },
  ] } }), (error) => error.field === 'policy' && /1（app）/.test(error.message));
  config.dialHost = config.routes[0].dialHost = 'only-at-exit.test';
  await assert.rejects(preflight(config), { field: 'capture' });
  config.capture.dnsProxy = true;
  await preflight(config);
});

test('外层引导解析受取消和总期限约束；未完成的备选不阻塞实际对端路由更新', async (t) => {
  const { config, routes, path } = selection({ capture: { mode: 'tun', dnsProxy: true }, policy: { mode: 'proxy' } });
  const network = createNetwork({ ...config, connectTimeoutMs: 100 }, { profile: path, states: routes });
  const pending = Promise.withResolvers();
  t.mock.method(dns.promises, 'lookup', () => pending.promise);
  const session = { mtu: 1280, peerAddress: '192.0.2.7' };
  const request = new AbortController();
  const lookup = { ...network, outside: () => ['name.test'] };
  const original = routesFor(lookup, session, request.signal);
  request.abort(new Error('cancelled'));
  await assert.rejects(original, /cancelled/);
  const next = await routesFor(lookup, session, new AbortController().signal);
  assert.deepEqual(next.dnsServers, []);
  assert.ok(next.excludedRoutes.includes('192.0.2.7/32'));
  pending.resolve([{ address: '192.0.2.44' }]);
  await setImmediate();
  assert.ok(!next.excludedRoutes.includes('192.0.2.44/32'));
});
