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
const { fixedForward } = require('../src/client/fixed-forward.js');
const { createHttpProxy } = require('../src/client/http-proxy.js');
const { acceptSocks } = require('../src/client/socks5.js');
const { createMetrics } = require('../src/control/metrics.js');
const { createProbeRegistry } = require('../src/control/client-probes.js');
const { conflicts, lookupWithoutListener } = require('../src/shared/listener.js');
const { SocketReader } = require('../src/shared/socket-reader.js');
const { clientHandshake, serverHandshake } = require('../src/tunnel/handshake.js');
const { encodeTarget, STATUS } = require('../src/tunnel/protocol.js');
const { createTlsServer } = require('../src/tunnel/tls-transport.js');
const { application, createPath, exchange, greeting, listen, until, HOST, EXIT_NAME } = require('./fixtures/path.js');
const {
  childEnv, clientArgs, clientConfig, serverArgs, serverOptions, connectTls, TOKEN, WRONG_TOKEN, CERT_FILE, KEY_FILE, CA_FILE,
} = require('./fixtures/tls.js');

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

test('出口目标限制：SOCKS5、HTTP 和 CONNECT 均不能用同址域名绕过，拒绝前不解析或拨号', { timeout: 15000 }, async (t) => {
  let accepted = 0;
  const target = await listen((socket) => { accepted++; socket.end(); });
  t.after(() => target.close());
  const route = await createPath('B', { allowTarget: `${HOST}:${target.port}` });
  t.after(() => route.close());
  const address = `${EXIT_NAME}:${target.port}`;
  for (const protocol of ['SOCKS5', 'HTTP', 'CONNECT']) {
    const app = await application(route.proxy);
    try {
      app.socket.end(protocol === 'HTTP'
        ? `GET http://${address}/ HTTP/1.1\r\nHost: ${address}\r\nConnection: close\r\n\r\n`
        : greeting(target.port, protocol));
      assert.equal(await app.closed, false);
      const reply = app.reader.buffered();
      if (protocol === 'SOCKS5') {
        assert.deepEqual(reply, Buffer.from([5, 0, 5, STATUS.NOT_ALLOWED, 0, 1, 0, 0, 0, 0, 0, 0]));
      } else {
        assert.match(reply.toString(), /^HTTP\/1\.1 502 Bad Gateway\r\n/, protocol);
      }
      assert.equal((await route.client.sample()).resolutions, 0, protocol);
      assert.equal((await route.exit.sample()).resolutions, 0, protocol);
      assert.equal(accepted, 0, protocol);
    } finally {
      app.socket.destroy();
    }
  }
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

// 让应用先填满入口的读取队列。由测试决定何时回复 AUTH 和 RESULT，不依赖 TCP 分段或延时。
async function backpressuredEntry(t, protocol = 'TCP', holdTLS = false) {
  const exit = holdTLS ? net.createServer((socket) => socket.on('error', () => {})) : createTlsServer(serverOptions());
  exit.listen(0, HOST);
  await once(exit, 'listening');
  const connected = once(exit, holdTLS ? 'connection' : 'secureConnection');
  let raw;
  t.after(() => {
    raw?.destroy();
    return new Promise((resolve) => exit.close(resolve));
  });
  const accepted = Promise.withResolvers();
  const entry = await listen(accepted.resolve);
  t.after(() => entry.close());
  const app = await application(entry.port);
  t.after(() => app.socket.destroy());
  const client = await accepted.promise;
  const target = { host: EXIT_NAME, port: 8080 };
  const events = [];
  const metrics = createMetrics((event) => events.push(event), createProbeRegistry());
  const config = clientConfig(exit.address().port, 5000, { metrics });
  let pending;
  if (protocol === 'TCP') {
    pending = fixedForward(client, { ...config, target }, 'local');
  } else {
    const reader = new SocketReader(client);
    if (protocol === 'SOCKS5') pending = acceptSocks(client, reader, config, 'local');
    else createHttpProxy(config)(client, reader);
    // 普通 HTTP 还会在 IncomingMessage 中缓存一部分上传。
    const payload = randomBytes(client.readableHighWaterMark * 4);
    const authority = `${target.host}:${target.port}`;
    app.socket.write(protocol === 'HTTP'
      ? `POST http://${authority}/job HTTP/1.1\r\nHost: ${authority}\r\nContent-Length: ${payload.length}\r\n\r\n`
      : greeting(target.port, protocol));
    [raw] = await connected;
    app.socket.write(payload);
    // 增加 readable 监听会改变 HTTP 解析器的流动状态。
    await until(() => client.isPaused() && client.readableLength >= client.readableHighWaterMark, '入口未停读');
    return { app, client, raw, target, events, metrics, pending, payload };
  }
  [raw] = await connected;
  const full = Promise.withResolvers();
  client.on('readable', function ready() {
    if (client.readableLength < client.readableHighWaterMark) return;
    client.off('readable', ready);
    full.resolve();
  });
  const payload = randomBytes(client.readableHighWaterMark);
  app.socket.write(payload);
  await full.promise;
  return { app, client, raw, target, events, metrics, pending, payload };
}

for (const protocol of ['TCP', 'SOCKS5', 'CONNECT', 'HTTP']) {
  const name = protocol === 'TCP' ? '固定 TCP' : protocol;
  for (const stage of ['TLS', 'AUTH', 'RESULT']) {
    test(`${name} 停读：${stage} 持续静默时也能回收已复位的入口`, { timeout: 10000 }, async (t) => {
      const { app, client, raw, target, events, metrics, pending } = await backpressuredEntry(t, protocol, stage === 'TLS');
      if (stage === 'RESULT') {
        const peer = await serverHandshake(raw, TOKEN);
        assert.deepEqual(await peer.readTarget(), target);
      } else {
        // 收到 ClientHello 或 AUTH 即保持静默，不释放等待中的握手。
        await new SocketReader(raw).read(stage === 'TLS' ? 1 : 1 + TOKEN.length + 4);
      }
      app.socket.resetAndDestroy();
      await app.closed;
      // 不能靠 5 秒建链期限或对端答复唤醒回收，下一条连接还要使用本地名额。
      await until(() => client.closed && (raw.readableEnded || raw.destroyed) && events.length,
        '静默期间未回收已复位的入口与上游', 2500);
      await pending;
      assert.deepEqual(events.map(({ kind, code }) => [kind, code]), [['tunnel.failed', 'ABORT_ERR']]);
      const sample = metrics.sample();
      assert.deepEqual([sample.activeCount, sample.upBytes, sample.downBytes], [0, 0, 0]);
    });
  }

  for (const stage of ['AUTH', 'RESULT']) {
    test(`${name} 停读：等待 ${stage} 时应用复位，不提交后续字节或报告交接`, { timeout: 10000 }, async (t) => {
      const { app, raw, target, events, metrics, pending } = await backpressuredEntry(t, protocol);
      let peer;
      if (stage === 'RESULT') {
        peer = await serverHandshake(raw, TOKEN);
        assert.deepEqual(await peer.readTarget(), target);
      }
      app.socket.resetAndDestroy();
      await app.closed;
      if (stage === 'AUTH') peer = await serverHandshake(raw, TOKEN);
      else peer.write(Buffer.from([STATUS.OK]));
      // AUTH 后不应送达 OPEN 的首字节；RESULT 后不应送达任何早到的业务字节。
      await assert.rejects(peer.readExactly(1));
      await pending;
      await until(() => events.length, '未发布交接失败');
      assert.deepEqual(events.map((event) => event.kind), ['tunnel.failed']);
      assert.notEqual(events[0].code, 'ETIMEDOUT');
      const sample = metrics.sample();
      assert.deepEqual([sample.activeCount, sample.upBytes, sample.downBytes], [0, 0, 0]);
    });
  }
}

for (const protocol of ['SOCKS5', 'CONNECT', 'HTTP']) {
  test(`${protocol} 停读：合法 FIN 不丢上传和反向响应`, { timeout: 10000 }, async (t) => {
    const { app, raw, target, events, metrics, payload } = await backpressuredEntry(t, protocol);
    app.socket.end();
    const peer = await serverHandshake(raw, TOKEN);
    assert.deepEqual(await peer.readTarget(), target);
    peer.write(Buffer.from([STATUS.OK]));
    const incoming = new SocketReader(peer);
    if (protocol === 'HTTP') {
      const head = await incoming.waitFor(() => {
        const index = incoming.buffered().indexOf('\r\n\r\n');
        return index === -1 ? null : incoming.take(index + 4);
      });
      assert.match(head.toString(), /^POST /);
    }
    assert.ok((await incoming.read(payload.length)).equals(payload));
    peer.end(protocol === 'HTTP' ? 'HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok' : 'ok');
    assert.equal(await app.closed, false);
    assert.equal(app.reader.buffered().subarray(-2).toString(), 'ok');
    await until(() => !metrics.sample().activeCount, '未完成排空');
    assert.deepEqual(events.map((event) => event.kind), ['tunnel.opened', 'tunnel.closed']);
  });
}

for (const expires of [false, true]) {
  const outcome = expires ? '保留建链总期限' : '保留合法 FIN 和反向响应';
  test('固定 TCP 停读：持续等待期间检查本地复位，' + outcome, { timeout: 10000 }, async (t) => {
    t.mock.timers.enable({ apis: ['setInterval', 'setTimeout'] });
    const { app, raw, target, events, pending, payload } = await backpressuredEntry(t);
    await new Promise((resolve) => app.socket.end(resolve));
    const peer = await serverHandshake(raw, TOKEN);
    assert.deepEqual(await peer.readTarget(), target);
    for (const ms of [1000, 1000, 2999]) {
      t.mock.timers.tick(ms);
      await new Promise(setImmediate);
      assert.equal(app.reader.length, 0);
      assert.deepEqual(events, []);
    }
    if (expires) {
      t.mock.timers.tick(1);
      await pending;
      assert.deepEqual(events.map(({ kind, code }) => [kind, code]), [['tunnel.failed', 'ETIMEDOUT']]);
      return;
    }
    peer.end(Buffer.from([STATUS.OK, 0x41]));
    await pending;
    assert.deepEqual(await peer.readExactly(payload.length), payload);
    peer.resume();
    assert.equal(await app.closed, false);
    assert.deepEqual(app.reader.buffered(), Buffer.from([0x41]));
  });
}

test('固定 TCP 停读：交接前的写队列等待仍受原建链期限约束', { timeout: 5000 }, async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const { client, raw, target, events, pending } = await backpressuredEntry(t);
  const peer = await serverHandshake(raw, TOKEN);
  assert.deepEqual(await peer.readTarget(), target);
  const queued = Promise.withResolvers();
  const write = client.write;
  client.cork();
  t.mock.method(client, 'write', function (...args) {
    const ready = write.apply(this, args);
    queued.resolve('queued');
    return ready;
  });
  t.mock.timers.tick(4999);
  peer.write(Buffer.from([STATUS.OK]));
  assert.equal(await Promise.race([pending, queued.promise]), 'queued');
  t.mock.timers.tick(1);
  await pending;
  await assert.rejects(peer.readExactly(1));
  assert.deepEqual(events.map(({ kind, code }) => [kind, code]), [['tunnel.failed', 'ETIMEDOUT']]);
});

for (const size of [0, 4 * 1024 * 1024]) {
  const action = size ? '继续大上传' : '立即发 FIN';
  test('固定 TCP 停读：到达高水位后' + action + '，双向仍完整排空', { timeout: 10000 }, async (t) => {
    const { app, raw, target, pending, payload } = await backpressuredEntry(t);
    const tail = randomBytes(size);
    if (size) app.socket.end(tail);
    else await new Promise((resolve) => app.socket.end(resolve));
    const peer = await serverHandshake(raw, TOKEN);
    assert.deepEqual(await peer.readTarget(), target);
    const closed = once(peer, 'close');
    peer.end(Buffer.from([STATUS.OK, 0x41]));
    await pending;
    assert.ok((await peer.readExactly(payload.length)).equals(payload));
    if (size) assert.ok((await peer.readExactly(size)).equals(tail));
    peer.resume();
    await closed;
    assert.equal(peer.readableEnded, true);
    assert.equal(await app.closed, false);
    assert.deepEqual(app.reader.buffered(), Buffer.from([0x41]));
  });
}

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

async function scriptFixture(t, settings) {
  const state = await fs.mkdtemp(path.join(os.tmpdir(), 'simple-tunnel-fixed-'));
  const env = childEnv({
    TUNNEL_STATE_DIR: state, TUNNEL_ENV: path.join(state, 'unused.env'),
    TUNNEL_TLS_CERT_FILE: CERT_FILE, TUNNEL_TLS_KEY_FILE: KEY_FILE,
    TUNNEL_TLS_CA_FILE: CA_FILE, TUNNEL_TLS_SERVER_NAME: 'localhost',
    ...settings,
  });
  const script = (...args) => run('bin/tunnel', args, { env, timeout: 10000 });
  t.after(async () => {
    for (const role of ['client', 'server']) {
      if ((await fs.readdir(state)).includes(`${role}.pid`)) await script('stop', role);
    }
    await fs.rm(state, { recursive: true });
  });
  return { env, script };
}

test('bin/tunnel：动态监听端口不提示未分配的应用地址', { timeout: 15000 }, async (t) => {
  const { env, script } = await scriptFixture(t, { TUNNEL_LOCAL_PORT: '0000', TUNNEL_SERVER: `${HOST}:1` });
  for (const target of [`${HOST}:8080`, undefined]) {
    env.TUNNEL_TARGET = target;
    const { stdout } = await script('start', 'client');
    await script('stop', 'client');
    assert.match(stdout, /运行中 监听 127\.0\.0\.1:[1-9]\d+/);
    assert.doesNotMatch(stdout, /固定 TCP 映射:|本机代理用法:|:0000/);
  }
});

test('bin/tunnel：通配监听提示同地址族回环，其余地址保留原样', { timeout: 30000 }, async (t) => {
  const { env, script } = await scriptFixture(t, { TUNNEL_TARGET: `${HOST}:8080`, TUNNEL_SERVER: `${HOST}:1` });
  for (const [host, expected] of [
    ['0.0.0.0', '127.0.0.1'], ['0:0:0:0:0:0:0:0', '[::1]'],
    ['::ffff:0:0', '[::ffff:127.0.0.1]'], ['::ffff:0.0.0.0', '[::ffff:127.0.0.1]'],
    ['0:0:0:0:0:0:0:1', '[0:0:0:0:0:0:0:1]'], ['::ffff:7f00:1', '[::ffff:7f00:1]'],
  ]) {
    const slot = net.createServer();
    slot.listen(0, host);
    await once(slot, 'listening');
    const { port } = slot.address();
    await new Promise((resolve) => slot.close(resolve));
    env.TUNNEL_LOCAL_HOST = host;
    env.TUNNEL_LOCAL_PORT = String(port);
    const { stdout } = await run(path.resolve('bin/tunnel'), ['start', 'client'], {
      cwd: env.TUNNEL_STATE_DIR, env, timeout: 10000,
    });
    await script('stop', 'client');
    assert.ok(stdout.includes(`固定 TCP 映射: ${expected}:${port} → ${env.TUNNEL_TARGET}`), stdout);
  }
});

test('bin/tunnel：固定端口配置对两端生效，提示不要求应用使用代理', { timeout: 30000 }, async (t) => {
  const echo = await listen((socket) => socket.pipe(socket));
  t.after(() => echo.close());
  const { env, script } = await scriptFixture(t, {
    TUNNEL_SERVER_PORT: '0', TUNNEL_TARGET: `${HOST}:${echo.port}`, TUNNEL_ALLOW_TARGET: `${HOST}:${echo.port}`,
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
