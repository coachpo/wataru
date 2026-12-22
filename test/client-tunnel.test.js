'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const net = require('node:net');
const tls = require('node:tls');
const path = require('node:path');
const { spawn } = require('node:child_process');
const { once } = require('node:events');
const { openTunnel } = require('../src/client/open-tunnel.js');
const { dial } = require('../src/server/dial.js');
const { SocketReader } = require('../src/shared/socket-reader.js');
const { STATUS, AUTH_VERSION } = require('../src/tunnel/protocol.js');
const { serverHandshake } = require('../src/tunnel/handshake.js');
const { TOKEN, serverOptions, clientConfig, childEnv, clientArgs } = require('./fixtures/tls.js');

const TARGET = { host: 'target.example', port: 443 };
const ROOT = path.join(__dirname, '..');

function deferred() {
  let resolve;
  const promise = new Promise((done) => { resolve = done; });
  return { promise, resolve };
}

async function listen(t, handler, secure = false) {
  const sockets = new Set();
  const track = (socket) => {
    if (sockets.has(socket)) return;
    sockets.add(socket);
    socket.on('error', () => {});
    socket.once('close', () => sockets.delete(socket));
  };
  const accept = (socket) => {
    track(socket);
    handler(socket);
  };
  const server = secure ? tls.createServer(serverOptions(), accept) : net.createServer(accept);
  server.on('connection', track);
  server.on('tlsClientError', () => {});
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
  return clientConfig(port, connectTimeoutMs);
}

async function silentServer(t, stage) {
  const ready = deferred();
  const closed = deferred();
  const port = await listen(t, (raw) => {
    raw.once('close', () => closed.resolve());
    if (stage === 'TLS') {
      raw.resume();
      ready.resolve();
      return;
    }
    if (stage === 'AUTH') {
      const reader = new SocketReader(raw);
      raw.once('end', () => raw.destroy());
      reader.read(37).then((auth) => {
        assert.equal(auth[0], AUTH_VERSION);
        assert.deepEqual(auth.subarray(1, 33), TOKEN);
        assert.equal(auth.readUInt32BE(33), 90_000);
        reader.release();
        ready.resolve();
      }).catch(() => raw.destroy());
      return;
    }
    serverHandshake(raw, TOKEN).then(async (tunnel) => {
      await tunnel.readTarget();
      ready.resolve();
    }).catch(() => raw.destroy());
  }, stage !== 'TLS');
  return { port, ready: ready.promise, closed: closed.promise };
}

for (const stage of ['TLS', 'AUTH', 'STATUS']) {
  test(`建链共同期限覆盖 ${stage} 等待`, { timeout: 5000 }, async (t) => {
    const remote = await silentServer(t, stage);
    const { client } = await localClient(t);
    // 保留真实 TCP/TLS 和对端关闭检查，让短期限不依赖宿主调度到握手的速度。
    t.mock.timers.enable({ apis: ['setTimeout'] });
    const pending = openTunnel(config(remote.port), TARGET, 'test', stage === 'STATUS' ? 'SOCKS5' : 'HTTP', client);
    t.mock.timers.tick(60);
    await remote.ready;
    t.mock.timers.tick(39);
    assert.equal(await Promise.race([pending, new Promise((resolve) => setImmediate(resolve, 'pending'))]), 'pending');
    t.mock.timers.tick(1);
    assert.deepEqual(await pending, { error: STATUS.TTL_EXPIRED });
    await remote.closed;
  });
}

for (const stage of ['TLS', 'AUTH', 'STATUS']) {
  test(`本地关闭立即取消 ${stage} 等待`, { timeout: 3000 }, async (t) => {
    const remote = await silentServer(t, stage);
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
    serverHandshake(raw, TOKEN).then(async (tunnel) => {
      assert.deepEqual(await tunnel.readTarget(), TARGET);
      tunnel.on('data', (chunk) => tunnel.write(chunk));
      tunnel.on('end', () => tunnel.end());
      tunnel.write(Buffer.from([STATUS.OK]));
    }).catch(() => raw.destroy());
  }, true);
  const { client } = await localClient(t);
  const listeners = client.listenerCount('close');
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const { tunnel } = await openTunnel(config(port), TARGET, 'test', 'SOCKS5', client);
  assert.ok(tunnel);
  t.after(() => tunnel.destroy());
  assert.equal(client.listenerCount('close'), listeners);
  t.mock.timers.tick(250);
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

async function invalidStatusBatchServer(t, invalidRecord) {
  const closed = deferred();
  const port = await listen(t, (raw) => {
    raw.once('close', () => closed.resolve());
    serverHandshake(raw, TOKEN).then(async (tunnel) => {
      await tunnel.readTarget();
      const status = frame(0x00, Buffer.from([STATUS.OK]));
      // 一次写入成功状态与后续坏记录，覆盖精确读取已完成、但流已同步失败的交接。
      raw.write(Buffer.concat([status, invalidRecord()]));
    }).catch(() => raw.destroy());
  }, true);
  return { port, closed: closed.promise };
}

function frame(type, payload = Buffer.alloc(0)) {
  const head = Buffer.alloc(3);
  head[0] = type;
  head.writeUInt16BE(payload.length, 1);
  return Buffer.concat([head, payload]);
}

const invalidBatches = [
  ['未知 APP 帧', () => frame(0x7f)],
  ['有载荷的应用 END', () => frame(0x01, Buffer.from('not-empty'))],
];

for (const [name, invalidRecord] of invalidBatches) {
  test(`成功状态与${name}同批到达时不返回失败隧道`, { timeout: 3000 }, async (t) => {
    const remote = await invalidStatusBatchServer(t, invalidRecord);
    const { client } = await localClient(t);
    const result = await openTunnel(config(remote.port, 1000), TARGET, 'test', 'SOCKS5', client);
    assert.ok(!result.tunnel, '失败流不能作为已建隧道交给调用方');
    assert.equal(result.error, STATUS.GENERAL_FAILURE);
    await remote.closed;
  });
}

test('完整状态与正文后合法应用 END 半关闭仍可交给应用读取', { timeout: 3000 }, async (t) => {
  const payload = Buffer.from('complete response before handoff');
  const port = await listen(t, (raw) => {
    serverHandshake(raw, TOKEN).then(async (tunnel) => {
      await tunnel.readTarget();
      tunnel.resume();
      tunnel.end(Buffer.concat([Buffer.from([STATUS.OK]), payload]));
    }).catch(() => raw.destroy());
  }, true);
  const { client } = await localClient(t);
  const { tunnel } = await openTunnel(config(port, 1000), TARGET, 'test', 'SOCKS5', client);
  assert.ok(tunnel);
  t.after(() => tunnel.destroy());
  assert.deepEqual(await tunnel.readExactly(payload.length), payload);
  tunnel.end();
  const rest = [];
  for await (const chunk of tunnel) rest.push(chunk);
  assert.equal(Buffer.concat(rest).length, 0);
});

async function clientProcess(t, serverPort) {
  const probe = net.createServer();
  await new Promise((resolve) => probe.listen(0, '127.0.0.1', resolve));
  const proxyPort = probe.address().port;
  await new Promise((resolve) => probe.close(resolve));
  const child = spawn(process.execPath, clientArgs(serverPort, proxyPort), {
    cwd: ROOT, env: childEnv(), stdio: ['ignore', 'pipe', 'pipe'],
  });
  t.after(async () => {
    if (child.exitCode !== null || child.signalCode !== null) return;
    const exited = once(child, 'exit');
    child.kill('SIGTERM');
    await exited;
  });
  await new Promise((resolve, reject) => {
    let log = '';
    child.stdout.on('data', (chunk) => {
      log += chunk;
      if (log.includes('已监听')) resolve();
    });
    child.stderr.on('data', (chunk) => { log += chunk; });
    child.once('error', reject);
    child.once('exit', () => reject(new Error(`客户端提前退出: ${log}`)));
  });
  return proxyPort;
}

test('CLI：坏状态批次不会让 SOCKS5 或 CONNECT 错报成功并挂起', { timeout: 5000 }, async (t) => {
  const remote = await invalidStatusBatchServer(t, invalidBatches[0][1]);
  const port = await clientProcess(t, remote.port);
  for (const protocol of ['SOCKS5', 'CONNECT']) {
    const socket = net.connect({ host: '127.0.0.1', port });
    socket.on('error', () => {});
    t.after(() => socket.destroy());
    const response = new Promise((resolve, reject) => {
      const chunks = [];
      socket.on('data', (chunk) => chunks.push(chunk));
      socket.once('end', () => resolve(Buffer.concat(chunks)));
      socket.once('error', reject);
    });
    await once(socket, 'connect');
    if (protocol === 'SOCKS5') socket.write(Buffer.from([5, 1, 0, 5, 1, 0, 1, 127, 0, 0, 1, 0, 80]));
    else socket.write('CONNECT target.example:443 HTTP/1.1\r\nHost: target.example:443\r\n\r\n');
    const result = await response;
    if (protocol === 'SOCKS5') assert.deepEqual(result.subarray(0, 4), Buffer.from([5, 0, 5, STATUS.GENERAL_FAILURE]));
    else assert.match(result.toString(), /^HTTP\/1\.1 502 /);
    socket.destroy();
  }
});
