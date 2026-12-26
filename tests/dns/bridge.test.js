'use strict';

const assert = require('node:assert/strict');
const dgram = require('node:dgram');
const { once } = require('node:events');
const fs = require('node:fs');
const { bridgeSocket } = require('../../core/test/fixtures/bridge.js');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');
const { preflight } = require('../../core/src/control/preflight.js');
const { command, launch } = require('../../core/src/control/supervisor.js');
const { CA_FILE, TOKEN_TEXT } = require('../../core/test/fixtures/tls.js');
const { installDatabase } = require('../../networking/policy');
const { local, remote, reply, resolvers, startExit } = require('./lab.js');
const { database, query } = require('./messages.js');

async function startClient(t, dialPort, connectTimeoutMs = 3000) {
  const stateDir = fs.mkdtempSync(path.join(os.tmpdir(), 'wataru-dns-'));
  t.after(async () => {
    const expected = await command({ stateDir, action: 'snapshot' });
    if (expected.state !== 'absent') await command({ stateDir, action: 'stop', expected });
    fs.rmSync(stateDir, { recursive: true });
  });
  const tokenFile = path.join(stateDir, 'client.token');
  fs.writeFileSync(tokenFile, TOKEN_TEXT);
  const endpoint = { endpointID: 'exit', dialHost: remote, dialPort, tokenFile, caFile: CA_FILE, serverName: 'localhost' };
  const routeID = 'tcp';
  const config = {
    ...endpoint, listenHost: remote, listenPort: 0, selectedRouteID: routeID, routePolicy: 'locked',
    routes: [{ ...endpoint, id: routeID, kind: 'tcp' }],
    connectTimeoutMs, heartbeatTimeoutMs: 90000, stallTimeoutMs: 15000, maxConnections: 64,
    networkID: 'lab', dnsServers: [remote],
    capture: { mode: 'transparent', dnsProxy: true, serviceIDs: [], mtu: 1280 },
    policy: {
      mode: 'smart', defaultAction: 'proxy', unknownAction: 'auto',
      rules: [
        { id: 'app', type: 'app', value: 'org.example.viewer', enabled: true, action: 'proxy' },
        { id: 'local', type: 'suffix', value: 'domestic.test', enabled: true, action: 'direct' },
        { id: 'remote', type: 'suffix', value: 'overseas.test', enabled: true, action: 'proxy' },
      ],
    },
  };
  const expected = await launch({
    stateDir, requestID: 'start', routeID, configRevision: 'test', ...await preflight(config),
  });
  assert.equal(expected.state, 'listening');
  assert.ok(expected.bridge?.bridgePort > 0 && expected.bridge.token && expected.bridge.certificate);
  return {
    bridge: expected.bridge,
    changeNetwork: () => command({ stateDir, action: 'networkChanged', networkID: 'other', expected }),
    reload(data) {
      installDatabase(path.join(stateDir, 'rules.json'), data);
      return command({ stateDir, action: 'reloadRules', expected });
    },
  };
}

async function begin(bridge, packet, extra = {}) {
  const socket = await bridgeSocket(bridge);
  socket.setTimeout(8000, () => socket.destroy(new Error('DNS bridge timeout')));
  const frame = {
    kind: 'dns', host: local, port: 53, protocol: 'udp', query: packet.toString('base64'), ...extra,
  };
  socket.write(JSON.stringify(frame) + '\n');
  return socket;
}

async function request(bridge, packet, extra) {
  const socket = await begin(bridge, packet, extra);
  let text = '';
  for await (const chunk of socket) {
    text += chunk;
    if (text.includes('\n')) return JSON.parse(text);
  }
  assert.fail('DNS bridge closed without a response');
}

// 模拟 DNS Provider 的唯一放行条件，不把拒绝、超时或断线解释为可直连。
async function ask(bridge, packet, extra) {
  const result = await request(bridge, packet, extra);
  assert.equal(result.ok, true, result.code);
  if (!result.direct) return Buffer.from(result.answer, 'base64');
  assert.equal(result.answer, undefined);
  const socket = dgram.createSocket('udp4');
  try {
    const answer = once(socket, 'message', { signal: AbortSignal.timeout(3000) });
    socket.send(packet, 53, local);
    return (await answer)[0];
  } finally {
    socket.close();
  }
}

test('DNS bridge：按域名和应用分流双栈，真实 TCP 出口解析、切网失效及故障不直连', { timeout: 30000 }, async (t) => {
  const requests = await resolvers(t);
  const exit = await startExit(t);
  const { bridge, changeNetwork } = await startClient(t, exit.port);
  const stale = Buffer.from(bridge.token, 'base64');
  stale[0] ^= 1;
  await assert.rejects(request({ ...bridge, token: stale.toString('base64') }, query('overseas.test')), { code: 'ERR_BRIDGE_AUTH' });
  const localQueries = [query('domestic.test'), query('domestic.test', 28), query('printer.local'), query('unlisted.test')];
  for (const packet of localQueries) assert.deepEqual(await ask(bridge, packet), reply(packet, 1));
  assert.deepEqual(requests.local, localQueries);
  assert.deepEqual(requests.remote, []);

  const a = query('overseas.test');
  const aaaa = query('overseas.test', 28);
  const app = query('domestic.test');
  assert.deepEqual(await ask(bridge, a), reply(a, 2));
  assert.deepEqual(await ask(bridge, aaaa), reply(aaaa, 2));
  assert.deepEqual(await ask(bridge, app, { app: 'org.example.viewer', protocol: 'tcp' }), reply(app, 2));
  assert.equal((await ask(bridge, query('overseas.test', 1, 567))).readUInt16BE(), 567);
  assert.deepEqual(requests.remote, [a, aaaa, app]);
  await changeNetwork();
  assert.deepEqual(await ask(bridge, a), reply(a, 2));
  assert.deepEqual(requests.remote, [a, aaaa, app, a]);

  const log = await exit.stop();
  assert.equal(log.match(/隧道 .* → 127\.0\.0\.1:53/g)?.length, 4);
  assert.doesNotMatch(log, /中断 \[出口\].* → 127\.0\.0\.1:53/);
  const denied = await request(bridge, query('new.overseas.test', 28));
  assert.equal(denied.ok, false);
  assert.ok(denied.code && !denied.direct && !denied.answer);
  assert.deepEqual(requests.local, localQueries);
  assert.deepEqual(requests.remote, [a, aaaa, app, a]);
});

test('已缓存的同一域名在运行中重载 GeoSite 后改道，切回出口也须重新查询', { timeout: 30000 }, async (t) => {
  const requests = await resolvers(t);
  const { port } = await startExit(t);
  const { bridge, reload } = await startClient(t, port);
  const packet = query('moving.test', 28);
  for (const [version, group, suffix] of [['1', 'foreign', 2], ['2', 'cn', 1], ['3', 'foreign', 2]]) {
    const data = structuredClone(database);
    data.version = version;
    data.geosite[group].push('moving.test');
    await reload(data);
    assert.deepEqual(await ask(bridge, packet), reply(packet, suffix));
  }
  assert.deepEqual(requests.local, [packet]);
  assert.deepEqual(requests.remote, [packet, packet]);
});

test('扩展关闭等待中的 DNS 请求后，远端解析器连接随即回收，不等建链超时', { timeout: 30000 }, async (t) => {
  const entered = Promise.withResolvers();
  const requests = await resolvers(t, entered.resolve);
  const { port } = await startExit(t);
  const { bridge } = await startClient(t, port, 15000);
  const packet = query('pending.overseas.test');
  const client = await begin(bridge, packet);
  client.once('error', entered.reject);
  t.after(() => client.destroy());
  const peer = await entered.promise;
  const closed = Promise.withResolvers();
  peer.once('close', closed.resolve);
  peer.setTimeout(2000, () => closed.reject(new Error('DNS connection not cancelled')));
  peer.resume();
  client.destroy();
  await closed.promise;
  assert.deepEqual(requests.remote, [packet]);
  assert.deepEqual(requests.local, []);
});
