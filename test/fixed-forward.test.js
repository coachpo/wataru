'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const { execFile } = require('node:child_process');
const { randomBytes } = require('node:crypto');
const dns = require('node:dns');
const { once } = require('node:events');
const fs = require('node:fs/promises');
const net = require('node:net');
const os = require('node:os');
const path = require('node:path');
const { promisify } = require('node:util');
const { conflicts, lookupWithoutListener } = require('../src/shared/listener.js');
const { clientHandshake } = require('../src/tunnel/handshake.js');
const { encodeTarget, STATUS } = require('../src/tunnel/protocol.js');
const { application, createPath, exchange, greeting, listen, until, HOST, EXIT_NAME } = require('./fixtures/path.js');
const { childEnv, clientArgs, serverArgs, connectTls, TOKEN, WRONG_TOKEN, CERT_FILE, KEY_FILE, CA_FILE } = require('./fixtures/tls.js');

const run = promisify(execFile);

async function fixedPath(t, target, allowTarget = target) {
  const route = await createPath('B', { target, allowTarget, heartbeat: 5000, idle: 5000 });
  t.after(() => route.close());
  return route;
}

async function rawExchange(port, payload, expected = payload) {
  const app = await application(port);
  try {
    app.socket.end(payload);
    assert.ok((await app.reader.read(expected.length)).equals(expected));
    assert.equal(await app.closed, false);
    assert.equal(app.reader.length, 0);
    assert.equal(app.socket.readableEnded, true);
  } finally {
    app.socket.destroy();
  }
}

test('固定 TCP：不等首字节，收到目标的欢迎消息和 FIN 后仍能回传数据', { timeout: 15000 }, async (t) => {
  const received = Promise.withResolvers();
  const banner = randomBytes(256);
  const target = await listen((socket) => {
    socket.end(banner);
    const data = [];
    socket.on('data', (chunk) => data.push(chunk));
    socket.once('end', () => received.resolve(Buffer.concat(data)));
  });
  t.after(() => target.close());
  const route = await fixedPath(t, `${EXIT_NAME.toUpperCase()}:${target.port}`, `${EXIT_NAME}:${target.port}`);
  const app = await application(route.proxy);
  t.after(() => app.socket.destroy());
  await once(app.socket, 'end');
  assert.deepEqual(app.reader.buffered(), banner);
  const response = randomBytes(8192);
  app.socket.end(response);
  assert.deepEqual(await received.promise, response);
  assert.equal(await app.closed, false);
  assert.equal((await route.client.sample()).resolutions, 0);
  assert.equal((await route.exit.sample()).resolutions, 1);
});

test('固定 TCP：并发早到数据及 FIN 原样转发，不解释 SOCKS5、CONNECT 和 HTTP', { timeout: 20000 }, async (t) => {
  let accepted = 0;
  const target = await listen((socket) => {
    accepted++;
    const data = [];
    socket.on('data', (chunk) => data.push(chunk));
    socket.once('end', () => socket.end(Buffer.concat([...data, Buffer.from('done')])));
  });
  t.after(() => target.close());
  const route = await fixedPath(t, `${HOST}:${target.port}`);
  const inputs = [
    Buffer.alloc(0), greeting(1234), greeting(1234, 'CONNECT'),
    Buffer.from('GET /probe HTTP/1.1\r\nHost: elsewhere.test\r\n\r\n'), randomBytes(4 * 1024 * 1024),
  ];
  await Promise.all(inputs.map((data) => rawExchange(route.proxy, data, Buffer.concat([data, Buffer.from('done')]))));
  assert.equal(accepted, inputs.length);
  await route.drained();
});

test('固定目标：完整 OPEN 后按主机和端口拒绝，既不 DNS 解析也不拨号', { timeout: 15000 }, async (t) => {
  let accepted = 0;
  const target = await listen((socket) => { accepted++; socket.end(); });
  const other = await listen((socket) => { accepted++; socket.end(); });
  t.after(() => Promise.all([target.close(), other.close()]));
  const route = await fixedPath(t, `${EXIT_NAME}:${target.port}`, `${HOST}:${target.port}`);
  for (const [host, port] of [[EXIT_NAME, target.port], [HOST, other.port]]) {
    const tunnel = await clientHandshake(await connectTls(route.entry.port), TOKEN);
    try {
      tunnel.write(encodeTarget(host, port));
      assert.deepEqual(await tunnel.readExactly(1), Buffer.from([STATUS.NOT_ALLOWED]));
    } finally {
      tunnel.destroy();
    }
  }
  // 固定入口的调用方没有协议层协商，不能向它回写隧道状态字节。
  const app = await application(route.proxy);
  app.socket.write('not allowed');
  assert.equal(await app.closed, true);
  assert.equal(app.reader.error?.code, 'ECONNRESET');
  assert.equal(app.reader.length, 0);
  assert.equal((await route.exit.sample()).resolutions, 0);
  assert.equal(accepted, 0);
});

test('固定 TCP：中断后不重放，错误身份或凭据不访问目标，恢复仅接收新连接', { timeout: 20000 }, async (t) => {
  let accepted = 0;
  const target = await listen((socket) => { accepted++; socket.pipe(socket); });
  t.after(() => target.close());
  const route = await fixedPath(t, `${HOST}:${target.port}`);
  const app = await application(route.proxy);
  await exchange(app, randomBytes(32));
  await route.entry.close();
  assert.equal(await app.closed, true);
  assert.equal(app.reader.error?.code, 'ECONNRESET');
  await route.restore(0);
  await rawExchange(route.proxy, randomBytes(32));
  assert.equal(accepted, 2);
  for (const [args, env] of [
    [['--server-name', 'wrong.test'], {}], [[], { TUNNEL_TOKEN: WRONG_TOKEN.toString('base64url') }],
  ]) {
    await route.client.stop();
    await route.startClient(args, env);
    const failed = await application(route.proxy);
    assert.equal(await failed.closed, true);
    assert.equal(failed.reader.length, 0);
    assert.equal(accepted, 2);
  }
  await route.client.stop();
  await route.startClient();
  await rawExchange(route.proxy, randomBytes(64));
  assert.equal(accepted, 3);
});

test('固定 TCP：客户端在 TLS 等待中复位，不等待建链期限即可释放映射', { timeout: 12000 }, async (t) => {
  const first = Promise.withResolvers();
  const silent = await listen((socket) => {
    socket.once('data', first.resolve);
    socket.once('end', () => socket.end());
  });
  t.after(() => silent.close());
  const route = await createPath('B', { target: `${HOST}:8080`, connect: 20000 });
  t.after(() => route.close());
  await route.client.stop();
  await route.startClient(['--server', `${HOST}:${silent.port}`]);
  const app = await application(route.proxy);
  await first.promise;
  app.socket.resetAndDestroy();
  await until(() => silent.sockets.size === 0, '客户端复位未取消 TLS 连接');
});

test('固定目标：IPv6 允许地址按 IP 比较而非逐字符比较', { timeout: 15000 }, async (t) => {
  const target = net.createServer((socket) => socket.pipe(socket));
  target.listen(0, '::1');
  await once(target, 'listening');
  t.after(() => target.close());
  const { port } = target.address();
  const route = await fixedPath(t, `[::1]:${port}`, `[0:0:0:0:0:0:0:1]:${port}`);
  await rawExchange(route.proxy, randomBytes(64));
});

test('固定目标配置错误和本地拨号回环在监听就绪前失败', { timeout: 15000 }, async () => {
  async function reject(args, text, env) {
    await assert.rejects(run(process.execPath, args, { env: childEnv(env), timeout: 5000 }), (err) => {
      assert.equal(err.code, 1);
      assert.match(err.stderr, text);
      assert.doesNotMatch(err.stdout, /已监听/);
      return true;
    });
  }
  for (const address of ['', 'name', 'host:0', 'host:65536', '[hostname]:443', '[::1]:', '[::ffff:127.0.0.1]:1', 'a'.repeat(256) + ':80']) {
    await reject(clientArgs(1, 0, ['--target', address]), /--target/);
  }
  await reject(serverArgs(0), /--allow-target/, { TUNNEL_ALLOW_TARGET: '' });
  const slot = await listen((s) => s.destroy());
  await slot.close();
  await reject(clientArgs(slot.port, slot.port, ['--target', '127.0.0.1:8080']), /指向本地监听/);
  await reject(clientArgs(slot.port, slot.port, ['--target', '127.0.0.1:8080', '--server', `0.0.0.0:${slot.port}`]), /指向本地监听/);
  for (const host of ['0.0.0.0', '[::ffff:0:0]', '[::ffff:0.0.0.0]']) {
    await reject(clientArgs(slot.port, slot.port, [
      '--target', '127.0.0.1:8080', '--host', '::', '--server', `${host}:${slot.port}`,
    ]), /指向本地监听/);
  }
});

test('固定 TCP：实际拨号解析到监听地址时不递归自连', { timeout: 12000 }, async (t) => {
  const route = await createPath('B', { target: `${HOST}:8080`, max: 2 });
  t.after(() => route.close());
  await route.client.stop();
  // 127.1 由系统解析到回环地址，但不是可由 net.isIP 识别的 IP 字面量。
  await route.startClient(['--server', `127.1:${route.proxy}`]);
  const app = await application(route.proxy);
  assert.equal(await app.closed, true);
  await until(() => route.client.output().includes('ERR_SELF'), '应在 TCP 自连之前识别 DNS 别名');
});

test('同端口拨号：排除自指候选但保留其他解析结果及顺序', async (t) => {
  assert.equal(conflicts({ address: '::1', port: 18080 }, { host: '::1%lo', port: 18080 }), true);
  assert.equal(conflicts({ address: HOST, port: 18080 }, { host: '::ffff:7f00:1', port: 18080 }), true);
  const records = [
    { family: 4, address: HOST }, { family: 6, address: '::1' }, { family: 4, address: '127.0.0.2' },
    { family: 4, address: '0.0.0.0' }, { family: 6, address: '::ffff:0:0' },
  ];
  t.mock.method(dns, 'lookup', (_name, options, done) => {
    if (options.all) done(null, records);
    else done(null, HOST, 4);
  });
  const resolve = promisify(lookupWithoutListener({ address: HOST, port: 18080 }));
  assert.deepEqual(await resolve('overlap.test', { all: true }), records.slice(1, 3));
  await assert.rejects(resolve('overlap.test', { all: false }), { code: 'ERR_SELF' });
  const dual = promisify(lookupWithoutListener({ address: '0:0:0:0:0:0:0:0', port: 18080 }));
  await assert.rejects(dual('overlap.test', { all: true }), { code: 'ERR_SELF' });
});

test('bin/tunnel：固定端口配置对两端生效，提示不要求应用使用代理', { timeout: 30000 }, async (t) => {
  const echo = await listen((socket) => socket.pipe(socket));
  t.after(() => echo.close());
  const state = await fs.mkdtemp(path.join(os.tmpdir(), 'simple-tunnel-fixed-'));
  const env = childEnv({
    TUNNEL_STATE_DIR: state, TUNNEL_ENV: path.join(state, 'unused.env'),
    TUNNEL_TLS_CERT_FILE: CERT_FILE, TUNNEL_TLS_KEY_FILE: KEY_FILE,
    TUNNEL_TLS_CA_FILE: CA_FILE, TUNNEL_TLS_SERVER_NAME: 'localhost',
    TUNNEL_SERVER_PORT: '0', TUNNEL_TARGET: `${HOST}:${echo.port}`, TUNNEL_ALLOW_TARGET: `${HOST}:${echo.port}`,
  });
  const script = (...args) => run('bin/tunnel', args, { env, timeout: 10000 });
  t.after(async () => {
    for (const role of ['client', 'server']) {
      if ((await fs.readdir(state)).includes(`${role}.pid`)) await script('stop', role);
    }
    await fs.rm(state, { recursive: true });
  });
  const server = await script('start', 'server');
  env.TUNNEL_SERVER = /运行中 监听 (127\.0\.0\.1:\d+)/.exec(server.stdout)[1];
  const slot = await listen((s) => s.destroy());
  await slot.close();
  env.TUNNEL_LOCAL_PORT = String(slot.port);
  const client = await script('start', 'client');
  assert.match(client.stdout, /固定 TCP 映射/);
  assert.doesNotMatch(client.stdout, /socks5|https_proxy/i);
  await rawExchange(slot.port, randomBytes(128));
  env.TUNNEL_TARGET = `${EXIT_NAME}:${echo.port}`;
  await script('restart', 'client');
  const denied = await application(slot.port);
  assert.equal(await denied.closed, true);
  assert.equal(denied.reader.length, 0);
});
