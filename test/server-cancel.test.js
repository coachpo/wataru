'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const net = require('node:net');
const path = require('node:path');
const { once } = require('node:events');
const { spawn } = require('node:child_process');
const { clientHandshake } = require('../src/tunnel/handshake.js');
const { encodeTarget, STATUS } = require('../src/tunnel/protocol.js');
const { createHttpProxy } = require('../src/client/http-proxy.js');
const { SocketReader } = require('../src/shared/socket-reader.js');
const { TOKEN, childEnv, serverArgs, connectTls, clientConfig } = require('./fixtures/tls.js');

const ROOT = path.join(__dirname, '..');

async function targetServer(t, handler = () => {}) {
  const sockets = new Set();
  const first = Promise.withResolvers();
  let accepted = 0;
  const server = net.createServer({ allowHalfOpen: true }, (socket) => {
    accepted += 1;
    sockets.add(socket);
    first.resolve(socket);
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
  return { port: server.address().port, sockets, first: first.promise, accepted: () => accepted };
}

async function startServer(t, mode) {
  const child = spawn(process.execPath, [
    '--require', path.join(__dirname, 'fixtures/server-dial-gate.js'),
    ...serverArgs(0, ['--dns-ttl', '0', '--connect-timeout', '10000']),
  ], { cwd: ROOT, env: childEnv({ TUNNEL_TEST_DIAL_GATE: mode }), stdio: ['ignore', 'pipe', 'pipe', 'ipc'] });
  let log = '';
  let failure;
  const queued = [];
  const waiters = new Map();
  const fail = (err) => {
    failure = err;
    for (const { reject } of waiters.values()) reject(err);
    waiters.clear();
  };
  child.stdout.on('data', (chunk) => { log += chunk; });
  child.stderr.on('data', (chunk) => { log += chunk; });
  child.on('error', fail);
  child.on('exit', (code, signal) => fail(new Error(`server exited: ${code ?? signal}\n${log}`)));
  child.on('message', (message) => {
    const waiter = waiters.get(message.type);
    if (waiter) {
      waiters.delete(message.type);
      waiter.resolve(message);
    } else queued.push(message);
  });
  const wait = (type) => {
    const index = queued.findIndex((message) => message.type === type);
    if (index !== -1) return Promise.resolve(queued.splice(index, 1)[0]);
    if (failure) return Promise.reject(failure);
    return new Promise((resolve, reject) => waiters.set(type, { resolve, reject }));
  };
  t.after(async () => {
    if (child.exitCode !== null || child.signalCode !== null) return;
    const exited = once(child, 'exit');
    child.kill('SIGTERM');
    await exited;
  });
  const { port } = await wait('listening');
  return { child, port, wait, release: (type) => child.send({ type }) };
}

async function connectTunnel(t, port, targetPort) {
  const raw = await connectTls(port);
  t.after(() => raw.destroy());
  const tunnel = await clientHandshake(raw, TOKEN);
  t.after(() => tunnel.destroy());
  tunnel.write(encodeTarget('cancel-target.test', targetPort));
  return tunnel;
}

function finishWrite(tunnel) {
  return new Promise((resolve, reject) => {
    tunnel.end((error) => error ? reject(error) : resolve());
  });
}

async function finishTargetResponses(target) {
  // 先验证出口释放了上游 fd，目标端保留的响应方向由夹具自行关闭。
  await Promise.all([...target.sockets].map((socket) => new Promise((resolve) => {
    socket.once('close', resolve);
    socket.resume();
    if (!socket.destroyed) socket.end();
  })));
}

test('客户端关闭取消服务器仍在 DNS 中的目标拨号', { timeout: 5000 }, async (t) => {
  const target = await targetServer(t);
  const server = await startServer(t, 'dns');
  const tunnel = await connectTunnel(t, server.port, target.port);
  await server.wait('lookup-held');
  tunnel.destroy();
  await server.wait('ingress-close');
  assert.equal((await server.wait('dial-rejected')).code, 'ABORT_ERR');
  await server.wait('upstream-close');
  server.release('release-lookup');
  await server.wait('lookup-released');
  assert.equal(target.accepted(), 0);
  assert.equal(target.sockets.size, 0);
});

test('服务器目标连接刚成功时的取消不会遗留上游', { timeout: 5000 }, async (t) => {
  const target = await targetServer(t);
  const server = await startServer(t, 'connect');
  const tunnel = await connectTunnel(t, server.port, target.port);
  await Promise.all([server.wait('connect-held'), target.first]);
  tunnel.destroy();
  await server.wait('ingress-close');
  server.release('release-connect');
  await server.wait('upstream-close');
  assert.equal(target.accepted(), 1);
  await finishTargetResponses(target);
  assert.equal(target.sockets.size, 0);
});

for (const [name, cancellation] of [
  ['普通销毁', () => undefined],
  ['错误销毁', () => new Error('cancel after request half-close')],
]) {
  test(`END 后${name}仍取消服务器 DNS 中的目标拨号`, { timeout: 5000 }, async (t) => {
    const target = await targetServer(t);
    const server = await startServer(t, 'dns');
    const tunnel = await connectTunnel(t, server.port, target.port);
    await finishWrite(tunnel);
    await server.wait('lookup-held');
    tunnel.destroy(cancellation());
    await server.wait('ingress-close');
    assert.equal((await server.wait('dial-rejected')).code, 'ABORT_ERR');
    await server.wait('upstream-close');
    server.release('release-lookup');
    await server.wait('lookup-released');
    assert.equal(target.accepted(), 0);
    assert.equal(target.sockets.size, 0);
    assert.equal(server.child.exitCode, null);
  });

  test(`END 后${name}仍回收刚成功的迟到目标连接`, { timeout: 5000 }, async (t) => {
    const target = await targetServer(t);
    const server = await startServer(t, 'connect');
    const tunnel = await connectTunnel(t, server.port, target.port);
    await Promise.all([server.wait('connect-held'), target.first]);
    await finishWrite(tunnel);
    tunnel.destroy(cancellation());
    await server.wait('ingress-close');
    server.release('release-connect');
    await server.wait('upstream-close');
    assert.equal(target.accepted(), 1);
    await finishTargetResponses(target);
    assert.equal(target.sockets.size, 0);
    assert.equal(server.child.exitCode, null);
  });

  test(`目标已收到 FIN 后${name}仍清理服务器的空闲上游`, { timeout: 5000 }, async (t) => {
    let receivedEnd;
    let targetSocket;
    const halfClosed = new Promise((resolve) => { receivedEnd = resolve; });
    const target = await targetServer(t, (socket) => {
      targetSocket = socket;
      socket.resume();
      socket.once('end', receivedEnd);
    });
    const server = await startServer(t);
    const tunnel = await connectTunnel(t, server.port, target.port);
    assert.equal((await tunnel.readExactly(1))[0], STATUS.OK);
    await finishWrite(tunnel);
    await halfClosed;
    assert.equal(targetSocket.destroyed, false, '目标必须保留响应方向，不能由夹具自动关闭');
    assert.equal(targetSocket.writableEnded, false);
    const targetClosed = new Promise((resolve) => targetSocket.once('close', resolve));
    tunnel.destroy(cancellation());
    await Promise.all([server.wait('ingress-close'), server.wait('upstream-close')]);
    assert.equal(target.accepted(), 1);
    assert.equal(server.child.exitCode, null);
    // 已收到 TCP FIN 的目标未必能立即感知出口完整关闭。
    if (!targetSocket.destroyed) targetSocket.end();
    await targetClosed;
    assert.equal(target.sockets.size, 0);
  });
}

test('CONNECT 半关闭后的本地错误仍通过 relay 取消服务器上游', { timeout: 5000 }, async (t) => {
  let receivedEnd;
  let targetSocket;
  const halfClosed = new Promise((resolve) => { receivedEnd = resolve; });
  const target = await targetServer(t, (socket) => {
    targetSocket = socket;
    socket.resume();
    socket.once('end', receivedEnd);
  });
  const server = await startServer(t);
  const accept = createHttpProxy(clientConfig(server.port));
  let local;
  const proxy = net.createServer({ allowHalfOpen: true }, (socket) => {
    local = socket;
    socket.on('error', () => {});
    accept(socket, new SocketReader(socket));
  });
  await new Promise((resolve) => proxy.listen(0, '127.0.0.1', resolve));
  const app = net.connect({ host: '127.0.0.1', port: proxy.address().port, allowHalfOpen: true });
  app.on('error', () => {});
  t.after(() => {
    app.destroy();
    local?.destroy();
    return new Promise((resolve) => proxy.close(resolve));
  });
  await once(app, 'connect');
  const reader = new SocketReader(app);
  t.after(() => reader.release());
  app.write(`CONNECT cancel-target.test:${target.port} HTTP/1.1\r\nHost: cancel-target.test:${target.port}\r\n\r\n`);
  const success = 'HTTP/1.1 200 Connection Established\r\n\r\n';
  assert.equal((await reader.read(Buffer.byteLength(success))).toString(), success);
  reader.release();
  app.end('complete request');
  await halfClosed;
  assert.equal(targetSocket.writableEnded, false);
  const targetClosed = new Promise((resolve) => targetSocket.once('close', resolve));
  // 直接向代理侧 socket 注入异步错误，避开各平台在 FIN 后处理 RST 的差异。
  local.destroy(new Error('local TCP failure after CONNECT half-close'));
  await Promise.all([server.wait('ingress-close'), server.wait('upstream-close')]);
  assert.equal(local.destroyed, true);
  assert.equal(target.accepted(), 1);
  assert.equal(server.child.exitCode, null);
  if (!targetSocket.destroyed) targetSocket.end();
  await targetClosed;
});

test('等待目标连接时的合法认证半关闭仍可接收响应', { timeout: 5000 }, async (t) => {
  const target = await targetServer(t, (socket) => {
    socket.resume();
    socket.on('end', () => socket.end('response after half-close'));
  });
  const server = await startServer(t, 'dns');
  const tunnel = await connectTunnel(t, server.port, target.port);
  tunnel.end();
  await server.wait('lookup-held');
  server.release('release-lookup');
  assert.equal((await tunnel.readExactly(1))[0], STATUS.OK);
  const chunks = [];
  for await (const chunk of tunnel) chunks.push(chunk);
  assert.equal(Buffer.concat(chunks).toString(), 'response after half-close');
  assert.equal(target.accepted(), 1);
  assert.equal(server.child.exitCode, null);
});

test('目标在拨号完成到接管之间复位时不能报告连接成功', { timeout: 5000 }, async (t) => {
  const target = await targetServer(t);
  const server = await startServer(t, 'connect');
  const tunnel = await connectTunnel(t, server.port, target.port);
  // TCP connect 和另一进程的 accept 回调没有固定的先后顺序。
  const [socket] = await Promise.all([target.first, server.wait('connect-held')]);
  socket.resetAndDestroy();
  await server.wait('upstream-close');
  server.release('release-connect');
  assert.equal((await tunnel.readExactly(1))[0], STATUS.GENERAL_FAILURE);
  await server.wait('ingress-close');
  assert.equal(server.child.exitCode, null);
});
