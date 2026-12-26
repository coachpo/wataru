'use strict';

const assert = require('node:assert/strict');
const tls = require('node:tls');
const test = require('node:test');
const { once } = require('node:events');
const { finished } = require('node:stream/promises');
const { openPacket } = require('../src/packet/client.js');
const { SocketReader } = require('../src/shared/socket-reader.js');
const { clientConfig, serverOptions, TOKEN, WRONG_CA } = require('./fixtures/tls.js');

const timeout = 5000;
const request = { kind: 'udp', target: { host: '127.0.0.1', port: 53 } };

// 对端手工读写线上字节，不复用被测客户端的消息编码与认证。
async function peer(t, alpn = 'wataru/packet-1') {
  const sockets = new Set();
  const server = tls.createServer(serverOptions({ ALPNProtocols: [alpn], allowHalfOpen: false }));
  server.on('tlsClientError', (_, socket) => socket.destroy());
  const accepted = Promise.withResolvers();
  const closed = Promise.withResolvers();
  let attempts = 0;
  let sent = 0;
  server.on('connection', (socket) => {
    attempts++;
    sockets.add(socket);
    socket.once('close', () => {
      sockets.delete(socket);
      closed.resolve();
    });
  });
  server.on('secureConnection', (socket) => {
    socket.on('error', () => {});
    socket.on('data', (data) => { sent += data.length; });
    const reader = new SocketReader(socket);
    accepted.resolve({ socket, reader });
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(() => {
    for (const socket of sockets) socket.destroy();
    return new Promise((resolve) => server.close(resolve));
  });
  const config = clientConfig(server.address().port, 2000, { heartbeatTimeoutMs: 2000 });
  async function handshake() {
    const { socket, reader } = await accepted.promise;
    assert.equal(socket.alpnProtocol, 'wataru/packet-1');
    assert.equal(socket.getCipher().standardName, 'TLS_CHACHA20_POLY1305_SHA256');
    const hello = await reader.read(37);
    assert.equal(hello[0], 1);
    assert.deepEqual(hello.subarray(1, 33), TOKEN);
    assert.equal(hello.readUInt32BE(33), 2000);
    socket.write(Buffer.from([0, 0, 0, 7, 208]));
    const header = await reader.read(3);
    assert.equal(header[0], 0);
    const body = await reader.read(header.readUInt16BE(1));
    return { socket, reader, body };
  }
  return {
    config, handshake, accepted: accepted.promise, closed: closed.promise,
    counts: () => ({ attempts, sent }),
  };
}

for (const [name, alpn, options, code] of [
  ['TCP 协议', 'wataru/tcp-1', {}, /SSL|TLS/],
  ['本机桥协议', 'wataru/local-1', {}, /SSL|TLS/],
  ['证书身份错误', 'wataru/packet-1', { servername: 'other.invalid' }, /^ERR_TLS_CERT_ALTNAME_INVALID$/],
  ['CA 错误', 'wataru/packet-1', { ca: WRONG_CA }, /CERT|VERIFY|SELF_SIGNED/],
]) {
  test(`数据报遇到${name}不发凭据、不重拨`, { timeout }, async (t) => {
    const server = await peer(t, alpn);
    await assert.rejects(openPacket({ ...server.config, ...options }, request), (error) => code.test(error.code));
    await server.closed;
    assert.deepEqual(server.counts(), { attempts: 1, sent: 0 });
  });
}

test('非法能力、MTU、未知应答不得交接给调用方', { timeout }, async (t) => {
  for (const result of [[0, 4, 0, 0], [0, 0, 0, 0], [0, 2, 0, 0], [0, 2, 5, 1], [0, 1, 5, 0], [99, 2, 5, 0]]) {
    const server = await peer(t);
    const denied = assert.rejects(openPacket(server.config, { kind: 'ip' }), { code: 'ERR_PACKET_PROTOCOL' });
    const { socket, body } = await server.handshake();
    assert.deepEqual(body, Buffer.from([2, 5, 0]));
    socket.write(Buffer.from([0, 0, 4, ...result]));
    await denied;
    await server.closed;
  }
});

test('能力探测拒绝 RESULT 后的业务字节', { timeout }, async (t) => {
  const server = await peer(t);
  const denied = assert.rejects(openPacket(server.config, { kind: 'probe' }),
    { code: 'ERR_PACKET_PROTOCOL', stage: 'OPEN/RESULT' });
  const { socket, body } = await server.handshake();
  assert.deepEqual(body, Buffer.alloc(3));
  socket.write(Buffer.from([0, 0, 5, 0, 1, 0, 0, 0xab, 1, 0, 0]));
  await denied;
  await server.closed;
});

test('RESULT 与回包粘连、UDP 回包跨 DATA 及心跳；END 结束整条会话并等待 TLS 关闭', { timeout }, async (t) => {
  const server = await peer(t);
  const opening = openPacket(server.config, request);
  const { socket, reader, body } = await server.handshake();
  assert.deepEqual(body, Buffer.from([1, 0, 0, 1, 127, 0, 0, 1, 0, 53]));
  socket.write(Buffer.from([0, 0, 6, 0, 1, 0, 0, 0, 2, 2, 0, 0, 0, 0, 1, 0x41]));
  const { stream } = await opening;
  const incoming = new SocketReader(stream);
  socket.write(Buffer.from([0, 0, 1, 0x42]));
  assert.deepEqual(await incoming.read(4), Buffer.from([0, 2, 0x41, 0x42]));
  socket.allowHalfOpen = true;
  const peerEnd = once(socket, 'end');
  let closed = false;
  const completion = finished(stream).then(() => { closed = true; });
  socket.write(Buffer.from([1, 0, 0]));
  assert.deepEqual(await reader.read(3), Buffer.from([1, 0, 0]));
  await peerEnd;
  assert.equal(closed, false);
  socket.end();
  await completion;
});

test('收到非法 IP 回包或不完整帧时不向虚拟接口交付任何字节', { timeout }, async (t) => {
  for (const tail of [[0, 0, 2, 5, 1], [0, 0, 2, 0, 20, 1, 0, 0], [0, 0, 22, 0, 20, ...Buffer.alloc(20)]]) {
    const server = await peer(t);
    const opening = openPacket(server.config, { kind: 'ip' });
    const { socket } = await server.handshake();
    socket.write(Buffer.from([0, 0, 4, 0, 2, 5, 0]));
    const { stream } = await opening;
    const data = [];
    stream.on('data', (chunk) => data.push(chunk));
    socket.write(Buffer.from(tail));
    await assert.rejects(finished(stream), { code: 'ERR_PACKET_PROTOCOL' });
    assert.deepEqual(data, []);
    await server.closed;
  }
});

test('数据报取消等待 AUTH 的建链，回收 TLS，不再发送 OPEN', { timeout }, async (t) => {
  const server = await peer(t);
  const controller = new AbortController();
  const reason = new Error('test shutdown');
  const cancelled = assert.rejects(openPacket(server.config, { ...request, signal: controller.signal }), (e) => e === reason);
  const { reader } = await server.accepted;
  await reader.read(37);
  controller.abort(reason);
  await cancelled;
  await server.closed;
  assert.deepEqual(server.counts(), { attempts: 1, sent: 37 });
});

test('数据报认证回调仅在成功应答后触发；在回调内取消时不发 OPEN', { timeout }, async (t) => {
  const server = await peer(t);
  const controller = new AbortController();
  const reason = new Error('test cancellation');
  let calls = 0;
  const cancelled = assert.rejects(openPacket(server.config, {
    ...request, signal: controller.signal,
    onAuthenticated() {
      calls++;
      controller.abort(reason);
    },
  }), (error) => error === reason);
  const { reader, socket } = await server.accepted;
  await reader.read(37);
  assert.equal(calls, 0);
  socket.write(Buffer.from([0, 0, 0, 7, 208]));
  await cancelled;
  assert.deepEqual(await reader.read(3), Buffer.from([3, 0, 0]));
  await server.closed;
  assert.equal(calls, 1);
  assert.equal(reader.length, 0);
});

test('数据报本地主动取消与对端取消都不伪装成正常 END', { timeout }, async (t) => {
  for (const remote of [false, true]) {
    const server = await peer(t);
    const controller = new AbortController();
    const opening = openPacket(server.config, { ...request, signal: controller.signal });
    const { socket, reader } = await server.handshake();
    socket.write(Buffer.from([0, 0, 4, 0, 1, 0, 0]));
    const { stream } = await opening;
    const interrupted = assert.rejects(finished(stream), { code: remote ? 'ERR_PACKET_CANCELLED' : 'ABORT_ERR' });
    if (remote) socket.write(Buffer.from([3, 0, 0]));
    else {
      controller.abort();
      assert.deepEqual(await reader.read(3), Buffer.from([3, 0, 0]));
    }
    await interrupted;
    await server.closed;
    assert.equal(reader.length, 0, '不得回送 CANCEL 或追加 END');
  }
});

test('探测与数据报关闭都有期限，心跳不能代替对端 END', { timeout }, async (t) => {
  for (const kind of ['probe', 'udp']) {
    const server = await peer(t);
    const options = { ...server.config, connectTimeoutMs: 500, stallTimeoutMs: 200 };
    const opening = openPacket(options, { ...request, kind });
    const { socket } = await server.handshake();
    socket.write(Buffer.from([0, 0, 4, 0, 1, 0, 0]));
    const interval = setInterval(() => socket.write(Buffer.from([2, 0, 0])), 50);
    t.after(() => clearInterval(interval));
    if (kind === 'probe') {
      await assert.rejects(opening, { code: 'ETIMEDOUT' });
    } else {
      const { stream } = await opening;
      stream.resume();
      stream.end();
      await assert.rejects(finished(stream), { code: 'ETIMEDOUT' });
    }
    await server.closed;
    clearInterval(interval);
  }
});

test('数据报出站停读时取消，当前、排队和结束回调各收尾一次', { timeout }, async (t) => {
  const server = await peer(t);
  const controller = new AbortController();
  const opening = openPacket(server.config, { ...request, signal: controller.signal });
  const { socket } = await server.handshake();
  socket.pause();
  socket.write(Buffer.from([0, 0, 4, 0, 1, 0, 0]));
  const { stream } = await opening;
  const chunk = Buffer.alloc(8192);
  chunk.writeUInt16BE(chunk.length - 2);
  const calls = [];
  const completion = assert.rejects(finished(stream), { code: 'ABORT_ERR' });
  let blocked;
  for (let n = 0; n < 4096; n++) {
    if (!stream.write(chunk, (error) => { if (error) calls.push(n); })) {
      blocked = n;
      break;
    }
  }
  assert.ok(blocked > 0);
  stream.write(chunk, (error) => { if (error) calls.push('queued'); });
  stream.end((error) => { if (error) calls.push('end'); });
  controller.abort();
  await completion;
  assert.equal(calls.filter((id) => id === blocked).length, 1);
  assert.equal(calls.filter((id) => id === 'queued').length, 1);
  assert.equal(calls.filter((id) => id === 'end').length, 1);
  socket.resume();
  await server.closed;
});
