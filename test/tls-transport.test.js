'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const dns = require('node:dns');
const net = require('node:net');
const tls = require('node:tls');
const { once } = require('node:events');
const { dialTls, createTlsServer } = require('../src/tunnel/tls-transport.js');
const { ALPN_PROTOCOL } = require('../src/tunnel/protocol.js');
const { CA, CERT, KEY, WRONG_CA, EXPIRED_CERT, clientOptions } = require('./fixtures/tls.js');

function deferred() {
  let resolve;
  const promise = new Promise((done) => { resolve = done; });
  return { promise, resolve };
}

async function listen(t, server) {
  const sockets = new Set();
  const track = (socket) => {
    sockets.add(socket);
    socket.on('error', () => {});
    socket.once('close', () => sockets.delete(socket));
  };
  server.on('connection', track);
  server.on('secureConnection', track);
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

function options(port, extra = {}) {
  return { host: '127.0.0.1', port, ca: CA, servername: 'localhost', timeoutMs: 1000, ...extra };
}

function connectionCount(server) {
  return new Promise((resolve, reject) => {
    server.getConnections((error, count) => error ? reject(error) : resolve(count));
  });
}

test('TLS 入口与拨号只交接可信 TLS 1.3 / 指定 ALPN，保留双向半关闭', { timeout: 5000 }, async (t) => {
  const accepted = deferred();
  const received = deferred();
  const port = await listen(t, createTlsServer({ key: KEY, cert: CERT }, (socket) => {
    const chunks = [];
    socket.on('data', (chunk) => chunks.push(chunk));
    socket.once('end', () => received.resolve(Buffer.concat(chunks).toString()));
    socket.end('reply before request end');
    accepted.resolve(socket);
  }));
  const socket = await dialTls(options(port));
  t.after(() => socket.destroy());
  const peer = await accepted.promise;
  assert.equal(socket.authorized, true);
  assert.equal(socket.getProtocol(), 'TLSv1.3');
  assert.equal(socket.getCipher().standardName, 'TLS_CHACHA20_POLY1305_SHA256');
  assert.equal(peer.getCipher().standardName, 'TLS_CHACHA20_POLY1305_SHA256');
  assert.equal(socket.alpnProtocol, ALPN_PROTOCOL);
  assert.equal(peer.alpnProtocol, ALPN_PROTOCOL);
  assert.equal(socket.allowHalfOpen, true);
  assert.equal(peer.allowHalfOpen, true);
  const data = [];
  socket.on('data', (chunk) => data.push(chunk));
  await once(socket, 'end');
  assert.equal(Buffer.concat(data).toString(), 'reply before request end');
  assert.equal(socket.writableEnded, false);
  socket.end('request after response end');
  assert.equal(await received.promise, 'request after response end');
});

test('TLS 拨号验证 IP SAN；DNS 主机默认同时设置 SNI 与身份检查', { timeout: 5000 }, async (t) => {
  const names = [];
  const port = await listen(t, createTlsServer({ key: KEY, cert: CERT }, (socket) => {
    names.push(socket.servername);
    socket.on('data', () => {});
    socket.on('end', () => socket.end());
    socket.write('ready');
  }));
  const ip = await dialTls(options(port, { servername: undefined }));
  t.after(() => ip.destroy());
  await once(ip, 'data');
  assert.equal(ip.authorized, true);
  ip.end();
  const host = await dialTls(options(port, { host: 'localhost', servername: undefined }));
  t.after(() => host.destroy());
  await once(host, 'data');
  assert.equal(host.authorized, true);
  assert.deepEqual(names, [false, 'localhost']);
  host.end();
});

for (const scenario of [
  { name: '不可信 CA', server: {}, client: { ca: WRONG_CA, rejectUnauthorized: false }, code: /CERT|VERIFY|SELF_SIGNED/ },
  { name: '错误主机名', server: {}, client: { servername: 'not-localhost.invalid' }, code: /^ERR_TLS_CERT_ALTNAME_INVALID$/ },
  { name: '过期证书', server: { cert: EXPIRED_CERT }, client: {}, code: /^CERT_HAS_EXPIRED$/ },
]) {
  test(`TLS 拒绝${scenario.name}，没有验证绕过选项`, { timeout: 5000 }, async (t) => {
    let application = 0;
    const server = createTlsServer({ key: KEY, cert: CERT, handshakeTimeout: 100, ...scenario.server }, () => { application += 1; });
    const failure = once(server, 'tlsClientError');
    const closed = deferred();
    // tlsClientError 可能就由 close 发出，须在连接被接受时开始观察底层回收。
    server.once('connection', (socket) => socket.once('close', closed.resolve));
    const port = await listen(t, server);
    await assert.rejects(dialTls(options(port, scenario.client)), (error) => scenario.code.test(error.code));
    const [, socket] = await failure;
    if (!socket.closed) await new Promise((resolve) => socket.once('close', resolve));
    await closed.promise;
    assert.equal(socket.destroyed, true);
    assert.equal(await connectionCount(server), 0);
    assert.equal(application, 0);
  });
}

test('TLS 入口回收静默握手超时连接，不依赖应用错误监听清理', { timeout: 5000 }, async (t) => {
  let application = 0;
  const rejected = deferred();
  const closed = deferred();
  const server = createTlsServer({ key: KEY, cert: CERT, handshakeTimeout: 75 }, () => { application += 1; });
  server.once('tlsClientError', (error, socket) => {
    rejected.resolve(error);
    socket.once('close', closed.resolve);
  });
  const port = await listen(t, server);
  const acceptedOnServer = once(server, 'connection');
  const socket = net.connect({ host: '127.0.0.1', port });
  socket.on('error', () => {});
  t.after(() => socket.destroy());
  const peerClosed = once(socket, 'close');
  socket.resume();
  await once(socket, 'connect');
  await acceptedOnServer;
  assert.equal(await connectionCount(server), 1);
  assert.equal((await rejected.promise).code, 'ERR_TLS_HANDSHAKE_TIMEOUT');
  await Promise.all([closed.promise, peerClosed]);
  assert.equal(await connectionCount(server), 0);
  assert.equal(application, 0);
});

test('TLS 拨号拒绝仅支持 TLS 1.2 的服务器且只尝试一次', { timeout: 5000 }, async (t) => {
  let accepted = 0;
  let application = 0;
  const server = tls.createServer({ key: KEY, cert: CERT, minVersion: 'TLSv1.2', maxVersion: 'TLSv1.2' }, () => { application += 1; });
  server.on('connection', () => { accepted += 1; });
  const port = await listen(t, server);
  await assert.rejects(dialTls(options(port)), (error) => /SSL|TLS/.test(error.code));
  assert.equal(accepted, 1);
  assert.equal(application, 0);
});

test('TLS 入口不能通过选项降级到 TLS 1.2', { timeout: 5000 }, async (t) => {
  let application = 0;
  const port = await listen(t, createTlsServer({ key: KEY, cert: CERT, minVersion: 'TLSv1.2' }, () => { application += 1; }));
  const socket = tls.connect(clientOptions(port, { minVersion: 'TLSv1.2', maxVersion: 'TLSv1.2' }));
  t.after(() => socket.destroy());
  socket.on('error', () => {});
  await assert.rejects(once(socket, 'secureConnect'), (error) => /SSL|TLS/.test(error.code));
  assert.equal(application, 0);
});

for (const protocols of [undefined, ['not-simple-tunnel'], ['simple-tunnel/4'], ['simple-tunnel/5']]) {
  test(`TLS 拨号拒绝 ${protocols?.join(',') ?? '缺失'} ALPN`, { timeout: 5000 }, async (t) => {
    const port = await listen(t, tls.createServer({ key: KEY, cert: CERT, minVersion: 'TLSv1.3', ALPNProtocols: protocols }, (socket) => socket.resume()));
    await assert.rejects(dialTls(options(port)), (error) => error.code === 'ERR_TUNNEL_ALPN' || /SSL|TLS/.test(error.code));
  });
}

for (const protocols of [undefined, ['simple-tunnel/4'], ['simple-tunnel/5']]) {
  test(`TLS 入口不交接 ${protocols?.join(',') ?? '缺失'} ALPN 的客户端`, { timeout: 5000 }, async (t) => {
    let application = 0;
    const port = await listen(t, createTlsServer({ key: KEY, cert: CERT }, () => { application += 1; }));
    const socket = tls.connect(clientOptions(port, { ALPNProtocols: protocols }));
    socket.on('error', () => {});
    t.after(() => socket.destroy());
    socket.resume();
    await new Promise((resolve) => {
      socket.once('end', () => { socket.destroy(); resolve(); });
      socket.once('close', resolve);
    });
    assert.equal(application, 0);
  });
}

test('TLS 拨号拒绝明文服务且只尝试一次', { timeout: 5000 }, async (t) => {
  let accepted = 0;
  const port = await listen(t, net.createServer((socket) => {
    accepted += 1;
    socket.on('data', () => {});
    socket.write(Buffer.from([3, 0, 0, 0, 0]));
  }));
  await assert.rejects(dialTls(options(port)), (error) => /SSL|TLS|ECONNRESET/.test(error.code));
  assert.equal(accepted, 1);
});

test('TLS 入口拒绝明文字节，不调用应用处理器', { timeout: 5000 }, async (t) => {
  let application = 0;
  const rejected = deferred();
  const server = createTlsServer({ key: KEY, cert: CERT, handshakeTimeout: 200 }, () => { application += 1; });
  server.once('tlsClientError', rejected.resolve);
  const port = await listen(t, server);
  const socket = net.connect({ host: '127.0.0.1', port });
  socket.on('error', () => {});
  t.after(() => socket.destroy());
  socket.write(Buffer.from([3, 0, 0, 0, 0]));
  await rejected.promise;
  assert.equal(application, 0);
});

test('TLS 共同拨号期限覆盖已建立 TCP 的静默握手', { timeout: 5000 }, async (t) => {
  const accepted = deferred();
  const closed = deferred();
  const port = await listen(t, net.createServer((socket) => {
    socket.once('close', closed.resolve);
    socket.on('data', () => accepted.resolve());
  }));
  const pending = dialTls(options(port, { timeoutMs: 100 }));
  await accepted.promise;
  await assert.rejects(pending, (error) => error.code === 'ETIMEDOUT');
  await closed.promise;
});

test('TLS 取消静默握手并清理远端连接', { timeout: 5000 }, async (t) => {
  const controller = new AbortController();
  const accepted = deferred();
  const closed = deferred();
  const port = await listen(t, net.createServer((socket) => {
    socket.once('close', closed.resolve);
    socket.on('data', () => accepted.resolve());
  }));
  const pending = dialTls(options(port, { timeoutMs: 10000, signal: controller.signal }));
  await accepted.promise;
  const reason = Object.assign(new Error('cancel TLS handshake'), { code: 'ABORT_ERR' });
  controller.abort(reason);
  await assert.rejects(pending, (error) => error === reason);
  await closed.promise;
});

test('TLS 预取消不会连接；构造期间的同步 DNS 取消也不会丢失', { timeout: 5000 }, async (t) => {
  let accepted = 0;
  const port = await listen(t, net.createServer(() => { accepted += 1; }));
  const controller = new AbortController();
  const reason = new Error('pre-cancelled');
  controller.abort(reason);
  await assert.rejects(dialTls(options(port, { signal: controller.signal })), (error) => error === reason);
  assert.equal(accepted, 0);

  const during = new AbortController();
  const originalLookup = dns.lookup;
  dns.lookup = (hostname, lookupOptions, callback) => {
    if (hostname !== 'cancel-lookup.test') return originalLookup(hostname, lookupOptions, callback);
    during.abort(reason);
    if (lookupOptions.all) callback(null, [{ address: '127.0.0.1', family: 4 }]);
    else callback(null, '127.0.0.1', 4);
  };
  try {
    await assert.rejects(dialTls(options(port, { host: 'cancel-lookup.test', signal: during.signal })), (error) => error === reason);
  } finally {
    dns.lookup = originalLookup;
  }
});

test('TLS 成功后移除拨号阶段的取消与期限，不误杀长期空闲连接', { timeout: 5000 }, async (t) => {
  const controller = new AbortController();
  const port = await listen(t, createTlsServer({ key: KEY, cert: CERT }, (socket) => {
    socket.on('data', (chunk) => socket.write(chunk));
    socket.on('end', () => socket.end());
  }));
  const socket = await dialTls(options(port, { timeoutMs: 100, signal: controller.signal }));
  t.after(() => socket.destroy());
  controller.abort(new Error('dial ownership has ended'));
  await new Promise((resolve) => setTimeout(resolve, 200));
  assert.equal(socket.destroyed, false);
  const reply = once(socket, 'data');
  socket.write('still alive');
  assert.equal((await reply)[0].toString(), 'still alive');
  socket.end();
});

test('握手完成前收到 FIN 立即释放唯一名额，已验证的连接保留半关闭', { timeout: 15000 }, async (t) => {
  const hello = deferred();
  const tap = await listen(t, net.createServer((socket) => {
    socket.once('data', (data) => {
      hello.resolve(data);
      socket.end();
    });
  }));
  const probe = tls.connect(clientOptions(tap));
  probe.on('error', () => {});
  t.after(() => probe.destroy());
  const first = await hello.promise;
  assert.equal(first[0], 0x16);
  let accepted = 0;
  const server = createTlsServer({ key: KEY, cert: CERT, handshakeTimeout: 2500 }, (socket) => {
    accepted++;
    socket.resume();
    socket.once('end', () => {
      assert.equal(socket.writableEnded, false);
      socket.end('after peer EOF');
    });
  });
  server.maxConnections = 1;
  const port = await listen(t, server);
  for (const payload of [Buffer.alloc(0), first.subarray(0, 20), first]) {
    const failure = deferred();
    server.once('tlsClientError', (err) => failure.resolve(err));
    const socket = net.connect(port, '127.0.0.1');
    socket.on('error', () => {});
    t.after(() => socket.destroy());
    const closed = new Promise((resolve) => socket.once('close', resolve));
    socket.resume();
    socket.end(payload);
    await closed;
    assert.notEqual((await failure.promise).code, 'ERR_TLS_HANDSHAKE_TIMEOUT');
    assert.equal(accepted, 0);
    assert.equal(await connectionCount(server), 0);
  }
  const client = await dialTls(options(port));
  t.after(() => client.destroy());
  const received = [];
  client.on('data', (chunk) => received.push(chunk));
  const finished = once(client, 'end');
  client.end('done');
  await finished;
  assert.equal(Buffer.concat(received).toString(), 'after peer EOF');
  assert.equal(accepted, 1);
});

test('入口在 TLS 握手完成前收到转发器的 FIN，不能等到拨号超时', { timeout: 5000 }, async (t) => {
  const port = await listen(t, net.createServer((socket) => socket.end()));
  await assert.rejects(dialTls(options(port, { timeoutMs: 2000 })), { code: 'ECONNRESET' });
});
