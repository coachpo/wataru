'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const net = require('node:net');
const path = require('node:path');
const { once } = require('node:events');
const { spawn } = require('node:child_process');
const { derivePsk, clientHandshake, encodeTarget, STATUS } = require('../tunnel.js');

const ROOT = path.join(__dirname, '..');
const PASSWORD = 'server-cancel-test-password';
const PSK = derivePsk(PASSWORD);

async function targetServer(t, handler = () => {}) {
  const sockets = new Set();
  let accepted = 0;
  const server = net.createServer((socket) => {
    accepted += 1;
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
  return { port: server.address().port, sockets, accepted: () => accepted };
}

async function startServer(t, mode) {
  const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => !key.startsWith('TUNNEL_')));
  const child = spawn(process.execPath, [
    '--require', path.join(__dirname, 'fixtures/server-dial-gate.js'),
    path.join(ROOT, 'server.js'), '--host', '127.0.0.1', '--port', '0',
    '--password', PASSWORD, '--dns-ttl', '0', '--connect-timeout', '10000',
  ], { cwd: ROOT, env: { ...env, TUNNEL_TEST_DIAL_GATE: mode }, stdio: ['ignore', 'pipe', 'pipe', 'ipc'] });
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
  const raw = net.connect({ host: '127.0.0.1', port, allowHalfOpen: true });
  raw.on('error', () => {});
  t.after(() => raw.destroy());
  await once(raw, 'connect');
  const tunnel = await clientHandshake(raw, PSK);
  t.after(() => tunnel.destroy());
  tunnel.write(encodeTarget('cancel-target.test', targetPort));
  return tunnel;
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
  await server.wait('connect-held');
  tunnel.destroy();
  await server.wait('ingress-close');
  server.release('release-connect');
  await server.wait('upstream-close');
  assert.equal(target.accepted(), 1);
  if (target.sockets.size > 0) await Promise.all([...target.sockets].map((socket) => once(socket, 'close')));
  assert.equal(target.sockets.size, 0);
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
