'use strict';

// Python 一侧提交真实 IP 帧。本进程只代替系统 packetFlow，实际控制桥、TLS 和 Linux 内核均在路径上。
const assert = require('node:assert/strict');
const { fork } = require('node:child_process');
const { once } = require('node:events');
const net = require('node:net');
const fs = require('node:fs');
const { bridgeSocket } = require('../../core/test/fixtures/bridge.js');
const os = require('node:os');
const path = require('node:path');
const { preflight } = require('../../core/src/control/preflight.js');
const { launch, command } = require('../../core/src/control/supervisor.js');
const { SocketReader } = require('../../core/src/shared/socket-reader.js');
const { CA_FILE, TOKEN_TEXT, childEnv, serverArgs } = require('../../core/test/fixtures/tls.js');
const { parseRange, contains, coalesce, parseIP } = require('../../networking/policy/address.js');

async function channel(bridge, kind) {
  const socket = await bridgeSocket(bridge);
  const reader = new SocketReader(socket);
  const closed = once(socket, 'close');
  socket.write(JSON.stringify({ kind }) + '\n');
  async function line() {
    const data = await reader.waitFor(() => {
      const end = reader.buffered().indexOf(10);
      return end < 0 ? null : reader.take(end + 1);
    });
    const result = JSON.parse(data);
    assert.ok(result.ok, result.code);
    return result;
  }
  return { socket, reader, line, closed, reply: await line() };
}

// 同一身份保留两条传输，当目标网络把选择锁到离线主线时，
// 原先经备用线的 IP 会话不能继续承载后续新连接。
async function checkLock(stateDir, config, route) {
  const unavailable = net.createServer((socket) => socket.resetAndDestroy());
  unavailable.listen(0, '127.0.0.1');
  await once(unavailable, 'listening');
  const locked = { ...route, id: 'locked', dialPort: unavailable.address().port };
  let expected;
  try {
    const candidate = { ...config, ...locked, selectedRouteID: locked.id, routes: [locked, route],
      routePolicy: 'automatic', routePolicies: { metered: 'locked' } };
    expected = await launch({
      stateDir, requestID: 'standby', routeID: locked.id, configRevision: '0', ...await preflight(candidate),
    });
    const ip = await channel(expected.bridge, 'ip');
    const watch = await channel(expected.bridge, 'routes');
    assert.deepEqual(await watch.line(), ip.reply);
    const before = await command({ stateDir, action: 'snapshot' });
    assert.equal(before.metrics.tunnels[0].routeID, route.id);
    await command({ stateDir, action: 'networkChanged', networkID: 'metered/latest', expected });
    await Promise.all([ip.closed, watch.closed]);
    const after = await command({ stateDir, action: 'snapshot' });
    assert.equal(after.metrics.routePolicy, 'locked');
    assert.equal(after.metrics.activeCount, 0);
    const attempt = await bridgeSocket(expected.bridge);
    const reader = new SocketReader(attempt);
    attempt.write('{"kind":"ip"}\n');
    await once(attempt, 'close', { signal: AbortSignal.timeout(6000) });
    const reply = JSON.parse(reader.buffered());
    assert.equal(reply.ok, false);
    assert.equal(reply.code, 'ECONNRESET');
  } finally {
    if (expected) await command({ stateDir, action: 'stop', expected });
    unavailable.close();
  }
}

async function run(helper) {
  assert.notEqual(process.getuid(), 0);
  const stateDir = fs.mkdtempSync(path.join(os.tmpdir(), 'wataru-bridge-'));
  const [script, ...args] = serverArgs(0, ['--tun-helper', helper]);
  const server = fork(script, args, {
    cwd: path.resolve(__dirname, '../../core'), env: childEnv(), stdio: ['ignore', 'ignore', 'inherit', 'ipc'],
  });
  const exited = once(server, 'exit');
  let expected;
  try {
    const [{ port }] = await once(server, 'message', { signal: AbortSignal.timeout(10000) });
    const tokenFile = path.join(stateDir, 'client.token');
    fs.writeFileSync(tokenFile, TOKEN_TEXT);
    const route = { id: 'plain', endpointID: 'exit', kind: 'tcp', dialHost: '127.0.0.1', dialPort: port,
      serverName: 'localhost', caFile: CA_FILE, tokenFile };
    const config = {
      ...route, listenHost: '127.0.0.1', listenPort: 0, selectedRouteID: route.id, routePolicy: 'locked', routes: [route],
      policy: { mode: 'smart', rules: [] }, networkID: 'wifi/a',
      capture: { mode: 'tun', mtu: 1500 }, bypass: ['2001:db8:20::/64', '192.0.2.33'],
      dnsServers: ['10.0.0.4', 'fd12::45'], maxConnections: 16,
      connectTimeoutMs: 3000, heartbeatTimeoutMs: 5000, stallTimeoutMs: 5000,
    };
    await checkLock(stateDir, config, route);
    expected = await launch({
      stateDir, requestID: 'tun', routeID: route.id, configRevision: '1', ...await preflight(config),
    });
    const ip = await channel(expected.bridge, 'ip');
    const watch = await channel(expected.bridge, 'routes');
    assert.deepEqual(await watch.line(), ip.reply);
    const { mtu, dnsServers, includedRoutes, excludedRoutes } = ip.reply;
    assert.equal(mtu, 1280);
    assert.deepEqual(dnsServers, config.dnsServers);
    assert.deepEqual(includedRoutes, ['0.0.0.0/0', '::/0']);
    const outside = coalesce(excludedRoutes.map(parseRange));
    for (const host of ['127.0.0.1', '::1', '192.0.2.33', '2001:db8:20::7', '223.5.5.5', 'fd12::46']) {
      assert.ok(contains(outside, parseIP(host)), host);
    }
    for (const host of ['8.8.8.8', '2606:4700:4700::1111', ...config.dnsServers]) {
      assert.ok(!contains(outside, parseIP(host)), host);
    }
    await command({ stateDir, action: 'networkChanged', networkID: 'wired/b', expected });
    assert.deepEqual(await watch.line(), ip.reply);
    const snapshot = await command({ stateDir, action: 'snapshot' });
    assert.equal(snapshot.metrics.networkID, 'wired/b');
    assert.equal(snapshot.metrics.tunnels[0].protocol, 'IP');
    assert.equal(snapshot.metrics.tunnels[0].routeID, route.id);
    for (const value of [expected.bridge.token, expected.bridge.certificate]) {
      assert.ok(!JSON.stringify(snapshot.events).includes(value));
    }
    ip.socket.pause();
    for (const data of ip.reader.release().reverse()) ip.socket.unshift(data);
    process.stdout.write(Buffer.alloc(2));
    process.stdin.pipe(ip.socket).pipe(process.stdout, { end: false });
    await ip.closed;
    await watch.closed;
    assert.ok(process.stdin.readableEnded);
    const final = await command({ stateDir, action: 'snapshot' });
    assert.ok(final.metrics.proxyUpBytes > 0 && final.metrics.proxyDownBytes > 0);
    assert.equal(final.metrics.directUpBytes, 0);
  } finally {
    if (expected) await command({ stateDir, action: 'stop', expected });
    server.kill('SIGTERM');
    await exited;
    fs.rmSync(stateDir, { recursive: true });
  }
}

run(process.argv[2]).catch((error) => { console.error(error); process.exitCode = 1; });
