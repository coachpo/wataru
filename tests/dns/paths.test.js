'use strict';

const assert = require('node:assert/strict');
const dns = require('node:dns');
const { once } = require('node:events');
const net = require('node:net');
const test = require('node:test');
const { createDNS } = require('../../networking/dns');
const { createPolicy } = require('../../networking/policy');
const { createNetwork } = require('../../networking/routing');
const { createLearning } = require('../../networking/routing/learning.js');
const { CA, TOKEN } = require('../../core/test/fixtures/tls.js');
const { address, database, query, resolver, response } = require('./messages.js');

test('GeoSite 决定 A/AAAA 同一路径，IPv4-only、IPv6-only 及共用 CDN 不改变另一域名的规则', async () => {
  const { decide } = createPolicy({}, database);
  const choices = [];
  const { answer } = createDNS({
    decide,
    exchange(packet, _context, decision) {
      choices.push(decision.action);
      const family = packet.readUInt16BE(packet.length - 4) === 1 ? 4 : 6;
      const label = packet.toString('ascii', 13, 13 + packet[12]);
      return response(packet, label === 'v' + (family === 4 ? 6 : 4) ? [] : [address(family)]);
    },
  });
  for (const [family, type] of [[4, 1], [6, 28]]) {
    for (const name of ['domestic.test', 'overseas.test', 'unknown.test', 'printer.local', 'v4.overseas.test', 'v6.overseas.test']) {
      const packet = query(name, type);
      const result = await answer(packet, resolver);
      const absent = name.startsWith(family === 4 ? 'v6.' : 'v4.');
      assert.deepEqual(result, response(packet, absent ? [] : [address(family)]));
    }
    assert.deepEqual(choices.splice(0), ['direct', 'proxy', 'auto', 'direct', 'proxy', 'proxy']);
  }
  assert.equal(decide({ host: '192.0.2.1' }).action, 'proxy');
  assert.equal(decide({ host: '2001:db8::1' }).action, 'proxy');
});

test('局域网 PTR 使用反向问题地址，组件引导和用户域名查询保持分离', async () => {
  const { decide } = createPolicy({ unknownAction: 'proxy' }, database);
  const direct = Object.assign(new Error('local'), { code: 'ERR_DNS_LOCAL' });
  const { answer } = createDNS({
    decide,
    exchange(packet, _context, decision) {
      if (decision.action === 'direct') throw direct;
      return response(packet);
    },
  });
  const ordinary = query('overseas.test');
  assert.deepEqual(await answer(ordinary, resolver), response(ordinary));
  await assert.rejects(answer(ordinary, { ...resolver, component: true }), (err) => err === direct);
  await assert.rejects(answer(query('1.0.168.192.in-addr.arpa', 12), resolver), (err) => err === direct);
  await assert.rejects(answer(query('1.' + '0.'.repeat(29) + 'd.f.ip6.arpa', 12), resolver), (err) => err === direct);
});

test('直连使用系统解析的 localhost 地址，两个地址族均能实际拨通', async (t) => {
  const { lookup } = createDNS({});
  for (const [family, host] of [[4, '127.0.0.1'], [6, '::1']]) {
    const server = net.createServer((socket) => socket.end(host));
    server.listen(0, host);
    await once(server, 'listening');
    t.after(() => new Promise((resolve) => server.close(resolve)));
    const socket = net.connect({ host: 'localhost', port: server.address().port, family, lookup });
    let text = '';
    for await (const chunk of socket) text += chunk;
    assert.equal(text, host);
  }
});

test('已学习的代理路径识别 DNS 线上的末点及 IDNA 等价域名，不跨应用或网络', () => {
  const learned = createLearning();
  const context = { port: 443, app: 'org.example.viewer', networkID: 'lab', protocol: 'tcp' };
  for (const [host, qname] of [['Example.TEST.', 'example.test'], ['例子.TEST.', 'xn--fsqu00a.test']]) {
    learned.remember({ ...context, host }, 'proxy');
    assert.equal(learned.proxyFor(qname, context.app, context.networkID), true);
    assert.equal(learned.proxyFor(qname, 'other.app', context.networkID), false);
    assert.equal(learned.proxyFor(qname, context.app, 'other'), false);
    learned.remember({ ...context, host: qname }, 'direct');
    assert.equal(learned.proxyFor(qname, context.app, context.networkID), false);
  }
});

test('自动代理：系统解析尚未返回时耗尽直连预算，不能误报 TCP 故障并重拨代理', async (t) => {
  const route = { id: 'tcp', endpointID: 'exit', kind: 'tcp', dialHost: '127.0.0.1', dialPort: 1 };
  const network = createNetwork({ connectTimeoutMs: 100, heartbeatTimeoutMs: 5000 }, {
    profile: {
      capture: { mode: 'manual' }, policy: { mode: 'auto', rules: [] },
      routePolicy: 'locked', selectedRouteID: route.id, endpointID: route.endpointID,
      routes: [{ ...route, identity: { token: TOKEN, ca: CA, servername: 'localhost' } }],
    },
    states: [{ ...route, state: 'ready' }],
  });
  let release;
  t.mock.method(dns, 'lookup', (_host, _options, callback) => { release = callback; });
  const remote = t.mock.fn(() => assert.fail('DNS 超时不允许代理重拨'));
  await assert.rejects(network.tcp({ host: 'stalled.test', port: 80 }, {
    signal: new AbortController().signal, remote, onStage() {},
  }), { code: 'ETIMEDOUT', stage: 'DNS' });
  release(null, [{ address: '127.0.0.1', family: 4 }]);
  assert.equal(remote.mock.callCount(), 0);
});
