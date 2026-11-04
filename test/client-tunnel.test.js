'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const net = require('node:net');
const { once } = require('node:events');
const { openTunnel } = require('../client-tunnel.js');
const { dial } = require('../util.js');
const { STATUS, derivePsk, serverHandshake } = require('../tunnel.js');

const PSK = derivePsk('client-deadline-test-password');
const TARGET = { host: 'target.example', port: 443 };

function deferred() {
  let resolve;
  const promise = new Promise((done) => { resolve = done; });
  return { promise, resolve };
}

async function listen(t, handler) {
  const sockets = new Set();
  const server = net.createServer((socket) => {
    sockets.add(socket);
    socket.on('error', () => {});
    socket.once('close', () => sockets.delete(socket));
    handler(socket);
  });
  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', resolve);
  });
  t.after(() => {
    for (const socket of sockets) socket.destroy();
    return new Promise((resolve) => server.close(resolve));
  });
  return server.address().port;
}

async function localClient(t) {
  const accepted = deferred();
  const port = await listen(t, (socket) => accepted.resolve(socket));
  const application = net.connect({ host: '127.0.0.1', port });
  application.on('error', () => {});
  t.after(() => application.destroy());
  await once(application, 'connect');
  return { client: await accepted.promise, application };
}

function config(port, connectTimeoutMs = 100) {
  return { server: { host: '127.0.0.1', port }, psk: PSK, connectTimeoutMs };
}

async function silentServer(t, handshake) {
  const ready = deferred();
  const closed = deferred();
  const port = await listen(t, (raw) => {
    raw.once('close', () => closed.resolve());
    if (!handshake) {
      raw.resume();
      ready.resolve();
      return;
    }
    serverHandshake(raw, PSK).then(async (tunnel) => {
      await tunnel.readTarget();
      ready.resolve();
    }).catch(() => raw.destroy());
  });
  return { port, ready: ready.promise, closed: closed.promise };
}

test('建链期限覆盖静默服务器的握手等待', { timeout: 5000 }, async (t) => {
  const remote = await silentServer(t, false);
  const { client } = await localClient(t);
  const pending = openTunnel(config(remote.port), TARGET, 'test', 'HTTP', client);
  await remote.ready;
  assert.deepEqual(await pending, { error: STATUS.TTL_EXPIRED });
  await remote.closed;
});

test('建链期限覆盖握手后的目标状态等待', { timeout: 5000 }, async (t) => {
  const remote = await silentServer(t, true);
  const { client } = await localClient(t);
  const pending = openTunnel(config(remote.port), TARGET, 'test', 'SOCKS5', client);
  await remote.ready;
  assert.deepEqual(await pending, { error: STATUS.TTL_EXPIRED });
  await remote.closed;
});

for (const handshake of [false, true]) {
  test(`本地关闭立即取消${handshake ? '目标状态' : '隧道握手'}等待`, { timeout: 3000 }, async (t) => {
    const remote = await silentServer(t, handshake);
    const { client, application } = await localClient(t);
    const pending = openTunnel(config(remote.port, 10000), TARGET, 'test', 'HTTP', client);
    await remote.ready;
    application.resetAndDestroy();
    assert.deepEqual(await pending, { error: STATUS.GENERAL_FAILURE });
    await remote.closed;
  });
}

test('本地连接预先关闭时不连接服务器', { timeout: 3000 }, async (t) => {
  let accepted = 0;
  const port = await listen(t, (raw) => { accepted += 1; raw.destroy(); });
  const { client } = await localClient(t);
  client.destroy();
  assert.deepEqual(await openTunnel(config(port), TARGET, 'test', 'HTTP', client), { error: STATUS.GENERAL_FAILURE });
  assert.equal(accepted, 0);
});

test('成功建链后清除期限并允许空闲', { timeout: 5000 }, async (t) => {
  const port = await listen(t, (raw) => {
    serverHandshake(raw, PSK).then(async (tunnel) => {
      assert.deepEqual(await tunnel.readTarget(), TARGET);
      tunnel.on('data', (chunk) => tunnel.write(chunk));
      tunnel.on('end', () => tunnel.end());
      tunnel.write(Buffer.from([STATUS.OK]));
    }).catch(() => raw.destroy());
  });
  const { client } = await localClient(t);
  const listeners = client.listenerCount('close');
  const { tunnel } = await openTunnel(config(port), TARGET, 'test', 'SOCKS5', client);
  assert.ok(tunnel);
  t.after(() => tunnel.destroy());
  assert.equal(client.listenerCount('close'), listeners);
  await new Promise((resolve) => setTimeout(resolve, 250));
  assert.equal(tunnel.destroyed, false);
  tunnel.write(Buffer.from('still alive'));
  assert.equal((await tunnel.readExactly(11)).toString(), 'still alive');
});

test('dial 在调用前取消时立即拒绝', async () => {
  const controller = new AbortController();
  const reason = new Error('test cancellation');
  controller.abort(reason);
  await assert.rejects(dial({ host: '127.0.0.1', port: 1, timeoutMs: 10000, signal: controller.signal }), (err) => err === reason);
});

test('dial 不丢失同步 DNS lookup 中的取消', { timeout: 3000 }, async () => {
  const controller = new AbortController();
  const reason = new Error('cancel during lookup');
  await assert.rejects(dial({
    host: 'lookup.example',
    port: 1,
    timeoutMs: 10000,
    signal: controller.signal,
    lookup(_hostname, options, callback) {
      controller.abort(reason);
      if (options.all) callback(null, [{ address: '127.0.0.1', family: 4 }]);
      else callback(null, '127.0.0.1', 4);
    },
  }), (err) => err === reason);
});
