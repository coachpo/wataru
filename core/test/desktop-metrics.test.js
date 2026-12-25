'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const { EventEmitter, on, once } = require('node:events');
const { finished } = require('node:stream/promises');
const net = require('node:net');
const tls = require('node:tls');
const { serverHandshake } = require('../src/tunnel/handshake.js');
const { STATUS } = require('../src/tunnel/protocol.js');
const { SocketReader } = require('../src/shared/socket-reader.js');
const { fixedForward } = require('../src/client/fixed-forward.js');
const { createHttpProxy } = require('../src/client/http-proxy.js');
const { acceptSocks } = require('../src/client/socks5.js');
const { openTunnel, claimTunnel } = require('../src/client/open-tunnel.js');
const { createMetrics } = require('../src/control/metrics.js');
const { createProbeRegistry } = require('../src/control/client-probes.js');
const { HOST, EXIT_NAME, application, listen, open, until } = require('./fixtures/path.js');
const { TOKEN, TOKEN_TEXT, clientConfig, serverOptions } = require('./fixtures/tls.js');
const { startDesktopClient } = require('./fixtures/desktop-client.js');

const TARGET = { host: EXIT_NAME, port: 443 };

// 真实 TLS 对端逐条控制 RESULT、DATA 和 END，观察采样时的交接边界。
async function controlledExit(t) {
  const sockets = new Set();
  const server = tls.createServer(serverOptions(), (socket) => {
    socket.on('error', () => {});
    sockets.add(socket);
    socket.once('close', () => sockets.delete(socket));
  });
  server.listen(0, HOST);
  await once(server, 'listening');
  t.after(() => {
    for (const socket of sockets) socket.destroy();
    return new Promise((resolve) => server.close(resolve));
  });
  const clients = on(server, 'secureConnection');
  async function next() {
    const [socket] = (await clients.next()).value;
    const tunnel = await serverHandshake(socket, TOKEN);
    assert.deepEqual(await tunnel.readTarget(), TARGET);
    return tunnel;
  }
  return { port: server.address().port, next };
}

async function localPair(t) {
  const accepted = Promise.withResolvers();
  const entry = await listen(accepted.resolve);
  t.after(() => entry.close());
  const app = await application(entry.port);
  t.after(() => app.socket.destroy());
  return { app, client: await accepted.promise };
}

test('桌面端点只出现在内存采样，直连取实际对端，代理、扩展桥及报文不能推断应用四元组或目标 IP', async (t) => {
  const { client, app } = await localPair(t);
  const { app: upstream } = await localPair(t);
  const events = [];
  const metrics = createMetrics((e) => events.push(e), createProbeRegistry());
  const server = upstream.socket;
  const target = { host: 'unit.test', port: server.remotePort };
  const trace = metrics.begin(client, target, 'SOCKS5');
  trace.path({ action: 'direct', capture: 'manual' });
  trace.handoff(server);
  const [live] = metrics.sample().tunnels;
  assert.deepEqual([live.peerHost, live.peerPort, live.localHost, live.localPort],
    [app.socket.localAddress, app.socket.localPort, app.socket.remoteAddress, app.socket.remotePort]);
  assert.equal(live.realIP, server.remoteAddress);
  const closed = Promise.all([once(client, 'close'), once(server, 'close')]);
  client.destroy();
  server.destroy();
  await closed;
  const [receipt] = metrics.sample().recentClosed;
  assert.deepEqual(receipt, { ...live, phase: 'closed', elapsedMs: events.at(-1).elapsedMs });
  for (const [protocol, capture] of [['TCP', 'transparent'], ['UDP', 'transparent'], ['IP', 'tun']]) {
    const bridge = Object.assign(new EventEmitter(), { remoteAddress: HOST, remotePort: 30001,
      localAddress: HOST, localPort: 30002 });
    const flow = metrics.begin(bridge, { ...target, capture }, protocol);
    flow.path({ action: 'proxy', capture });
    const tunnel = Object.assign(new EventEmitter(), { remoteAddress: HOST, remotePort: target.port });
    flow.handoff(tunnel, { upBytes: 2, downBytes: 3 });
    bridge.emit('close');
    tunnel.emit('close');
  }
  for (const item of [...metrics.sample().recentClosed.slice(1), ...events]) {
    for (const key of ['peerHost', 'peerPort', 'localHost', 'localPort', 'realIP']) {
      assert.equal(item[key], undefined);
    }
  }
});

test('短连接回执按时间、条数和编码字节限量，重复采样不计重，换代不沿用', (t) => {
  let now = 0;
  t.mock.method(performance, 'now', () => now);
  const make = () => createMetrics(() => {}, createProbeRegistry());
  const metrics = make();
  function finish(port, reason = '') {
    const tunnel = new EventEmitter();
    const trace = metrics.begin(new EventEmitter(), { host: 'test.invalid', port }, 'HTTP');
    trace.path({ action: 'proxy', reason });
    trace.handoff(tunnel, { upBytes: 12, downBytes: 42 });
    trace.requestFinished();
    tunnel.emit('close');
  }
  for (let i = 1; i <= 130; i++) finish(i);
  const { recentClosed } = metrics.sample();
  assert.equal(recentClosed.length, 128);
  assert.equal(recentClosed[0].port, 3);
  assert.equal(recentClosed.at(-1).port, 130);
  assert.deepEqual(make().sample().recentClosed, []);
  now += 1_000;
  assert.deepEqual(metrics.sample().recentClosed, recentClosed);
  for (let i = 131; i <= 150; i++) finish(i, '中'.repeat(4096));
  const clipped = metrics.sample().recentClosed;
  assert.ok(Buffer.byteLength(JSON.stringify(clipped)) <= 96 * 1024);
  assert.equal(clipped.at(-1).port, 150);
  now += 5_000;
  const expired = metrics.sample();
  assert.deepEqual(expired.recentClosed, []);
  assert.deepEqual([expired.activeCount, expired.upBytes, expired.downBytes], [0, 150 * 12, 150 * 42]);
});

test('桌面固定 TCP：应用 FIN 后停止观察读取队列，保留反向响应', { timeout: 10000 }, async (t) => {
  const exit = await controlledExit(t);
  const { app, client } = await localPair(t);
  const watching = () => ['pause', 'resume'].map((event) => client.listenerCount(event));
  const baseline = watching();
  const opening = fixedForward(client, { ...clientConfig(exit.port), target: TARGET }, 'local');
  const peer = await exit.next();
  peer.write(Buffer.from([STATUS.OK]));
  await opening;
  const finishedUpload = once(peer, 'end');
  peer.resume();
  app.socket.end('upload');
  await finishedUpload;
  assert.ok(client.readableEnded && !client.writableEnded);
  assert.deepEqual(watching(), baseline);
  peer.end('ok');
  assert.equal(await app.closed, false);
  assert.equal(app.reader.buffered().toString(), 'ok');
});

// 首个 GET 已交接，下一项尚未获准建链。此时没有 openTunnel 在等待。
for (const queued of ['CONNECT', 'PUT']) {
  for (const reset of [true, false]) {
    const outcome = reset ? '复位释放活动隧道，不拨排队目标' : '正常 FIN 不丢后续正文';
    test(`桌面 HTTP：排队 ${queued} 的早到数据填满读取队列，${outcome}`, { timeout: 10000 }, async (t) => {
      const exit = await controlledExit(t);
      const { app, client } = await localPair(t);
      const events = [];
      const metrics = createMetrics((event) => events.push(event), createProbeRegistry());
      const config = clientConfig(exit.port, 5000, { metrics, stallTimeoutMs: 10000 });
      createHttpProxy(config)(client, new SocketReader(client));
      const authority = EXIT_NAME + ':443';
      app.socket.write(`GET http://${authority}/first HTTP/1.1\r\nHost: ${authority}\r\n\r\n`);
      const first = await exit.next();
      first.write(Buffer.from([STATUS.OK]));
      const request = new SocketReader(first);
      await request.waitFor(() => request.buffered().includes('\r\n\r\n') ? true : null);
      const payload = Buffer.alloc(client.readableHighWaterMark * 4, 97);
      app.socket.write(queued === 'CONNECT'
        ? `CONNECT ${authority} HTTP/1.1\r\nHost: ${authority}\r\n\r\n`
        : `PUT http://${authority}/second HTTP/1.1\r\nHost: ${authority}\r\nContent-Length: ${payload.length}\r\n\r\n`);
      await until(() => client.isPaused(), '未等待前序响应');
      app.socket.write(payload);
      await until(() => client.readableLength >= client.readableHighWaterMark, '读取队列未满');
      assert.equal(metrics.sample().activeCount, 1);
      if (reset) {
        app.socket.resetAndDestroy();
        await app.closed;
        await until(() => client.closed && first.closed && !metrics.sample().activeCount,
          '应用复位后仍保留已交接的 HTTP 请求', 2500);
        assert.deepEqual(events.map((e) => e.kind), ['tunnel.opened', 'tunnel.interrupted']);
        assert.equal(events[1].code, 'ABORT_ERR');
        return;
      }

      app.socket.end();
      first.end('HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n');
      const second = await exit.next();
      second.write(Buffer.from([STATUS.OK]));
      const incoming = new SocketReader(second);
      if (queued === 'PUT') {
        await incoming.waitFor(() => {
          const index = incoming.buffered().indexOf('\r\n\r\n');
          return index < 0 ? null : incoming.take(index + 4);
        });
      }
      assert.deepEqual(await incoming.read(payload.length), payload);
      second.end(queued === 'PUT' ? 'HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok' : 'ok');
      assert.equal(await app.closed, false);
      assert.equal(app.reader.buffered().subarray(-2).toString(), 'ok');
      await until(() => !metrics.sample().activeCount, '仍有未排空的请求');
      assert.equal(events.filter((e) => e.kind === 'tunnel.closed').length, 2);
    });
  }
}

for (const protocol of ['TCP', 'HTTP']) {
  test(`桌面 ${protocol}：隧道已交接，上传背压停读时应用复位仍能回收`, { timeout: 10000 }, async (t) => {
    const exit = await controlledExit(t);
    const { app, client } = await localPair(t);
    const events = [];
    const metrics = createMetrics((event) => events.push(event), createProbeRegistry());
    const begin = metrics.begin;
    // 仅阻塞已交接的 TLS 写队列，不依赖平台 TCP 发送缓冲区大小。
    t.mock.method(metrics, 'begin', (...args) => {
      const trace = begin(...args);
      const handoff = trace.handoff;
      trace.handoff = (tunnel) => {
        handoff(tunnel);
        tunnel.raw.cork();
      };
      return trace;
    });
    const config = clientConfig(exit.port, 5000, { metrics, stallTimeoutMs: 10000 });
    const payload = Buffer.alloc(client.readableHighWaterMark * 8, 97);
    if (protocol === 'TCP') {
      const pending = fixedForward(client, { ...config, target: TARGET }, 'local');
      const peer = await exit.next();
      peer.write(Buffer.from([STATUS.OK]));
      await pending;
    } else {
      createHttpProxy(config)(client, new SocketReader(client));
      app.socket.write(`POST http://${EXIT_NAME}:443/ HTTP/1.1\r\nHost: ${EXIT_NAME}:443\r\nContent-Length: ${payload.length}\r\n\r\n`);
      const peer = await exit.next();
      peer.write(Buffer.from([STATUS.OK]));
      await until(() => metrics.sample().activeCount === 1, '未交接上传');
    }
    app.socket.write(payload);
    await until(() => client.isPaused() && client.readableLength >= client.readableHighWaterMark, '上传未停读');
    app.socket.resetAndDestroy();
    await app.closed;
    await until(() => client.closed && !metrics.sample().activeCount, '上传取消未回收', 2500);
    assert.deepEqual(events.map((e) => e.kind), ['tunnel.opened', 'tunnel.interrupted']);
  });
}

// 后序请求已停读，但前序响应仍占用同一条本地 TCP 的写队列。
for (const stage of ['AUTH', 'RESULT', 'RST']) {
  test('桌面普通 HTTP：共享写队列背压不占用后序建链期限 · ' + stage, { timeout: 15000 }, async (t) => {
    const exit = await controlledExit(t);
    const accepted = Promise.withResolvers();
    const entry = await listen(accepted.resolve);
    t.after(() => entry.close());
    const app = await application(entry.port);
    t.after(() => app.socket.destroy());
    const client = await accepted.promise;
    const events = [];
    const metrics = createMetrics((event) => events.push(event), createProbeRegistry());
    const config = clientConfig(exit.port, 2000, { metrics, stallTimeoutMs: 10000 });
    createHttpProxy(config)(client, new SocketReader(client));
    app.socket.pause();
    const authority = EXIT_NAME + ':443';
    app.socket.write('GET http://' + authority + '/first HTTP/1.1\r\nHost: ' + authority + '\r\n\r\n');
    const first = await exit.next();
    const reader = new SocketReader(first);
    first.write(Buffer.from([STATUS.OK]));
    await reader.waitFor(() => reader.buffered().includes('\r\n\r\n') ? true : null);
    reader.release();

    const payload = Buffer.alloc(client.readableHighWaterMark * 4, 83);
    app.socket.write('GET http://' + authority + '/second HTTP/1.1\r\nHost: ' + authority +
      '\r\nContent-Length: ' + payload.length + '\r\nConnection: close\r\n\r\n');
    let second;
    if (stage !== 'AUTH') second = await exit.next();
    app.socket.write(payload);
    await until(() => client.isPaused() && client.readableLength >= client.readableHighWaterMark, '入口未停读');
    const big = Buffer.alloc(10 * 1024 * 1024, 65);
    first.write('HTTP/1.1 200 OK\r\nContent-Length: ' + big.length + '\r\n\r\n');
    first.end(big);
    await until(() => client.writableLength > 0 && client.writableNeedDrain, '前序响应未遇到背压');

    if (stage === 'AUTH') second = await exit.next();
    if (stage === 'RST') {
      app.socket.resetAndDestroy();
      await app.closed;
      if (!second.destroyed) second.write(Buffer.from([STATUS.OK]));
      await assert.rejects(second.readExactly(1));
      await until(() => metrics.sample().activeCount === 0, '取消未收尾');
      assert.equal(events.filter((event) => event.kind === 'tunnel.opened').length, 1);
      assert.equal(events.filter((event) => event.kind === 'tunnel.failed').length, 1);
      return;
    }
    const upload = new SocketReader(second);
    second.write(Buffer.from([STATUS.OK]));
    // 应用尚未恢复读取时，第二个独立目标就应该收到完整请求。
    await upload.waitFor(() => {
      const offset = upload.buffered().indexOf('\r\n\r\n');
      return offset < 0 ? null : upload.take(offset + 4);
    });
    assert.ok((await upload.read(payload.length)).equals(payload));
    second.end('HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok');
    app.socket.once('end', () => app.socket.end());
    app.socket.resume();
    assert.equal(await app.closed, false);
    const bytes = app.reader.buffered();
    const start = bytes.indexOf('\r\n\r\n') + 4;
    assert.ok(start > 3 && bytes.subarray(start, start + big.length).equals(big));
    assert.match(bytes.subarray(start + big.length).toString(), /^HTTP\/1\.1 200 [\s\S]*\r\n\r\nok$/);
    await until(() => metrics.sample().activeCount === 0, '两个响应未收尾');
    assert.equal(events.filter((event) => event.kind === 'tunnel.closed').length, 2);
  });
}

for (const reason of ['close', 'reset', 'malformed']) {
  test('桌面 SOCKS5：握手中途关闭不重复报告协议拒绝 · ' + reason, { timeout: 5000 }, async (t) => {
    const accepted = Promise.withResolvers();
    const entry = await listen(accepted.resolve);
    t.after(() => entry.close());
    const app = await application(entry.port);
    t.after(() => app.socket.destroy());
    const client = await accepted.promise;
    const events = [];
    const metrics = createMetrics((event) => events.push(event), createProbeRegistry());
    const pending = acceptSocks(client, new SocketReader(client), { metrics }, 'local');
    app.socket.write(Buffer.from([5, 1, 0]));
    assert.deepEqual(await app.reader.read(2), Buffer.from([5, 0]));
    if (reason === 'close') client.destroy(); // 握手期限的处理方负责报告超时。
    if (reason === 'reset') app.socket.resetAndDestroy();
    if (reason === 'malformed') app.socket.end(Buffer.from([4, 1, 0, 1]));
    await pending;
    const rejected = events.map(({ kind, stage, code }) => [kind, stage, code]);
    assert.deepEqual(rejected, reason === 'malformed' ? [['client.rejected', 'LOCAL', 'ERR_SOCKS_REQUEST']] : []);
    assert.equal(metrics.sample().activeCount, 0);
  });
}

function probeRequest() {
  return {
    type: 'probe', id: 'check',
    probe: {
      probeID: 'probe-1', mode: 'quick', deadlineMs: 3000,
      cases: [{ caseID: 'connect', protocol: 'CONNECT', url: `https://${EXIT_NAME}/` }],
    },
  };
}

function fullProbe() {
  const request = probeRequest();
  request.probe.mode = 'full';
  const url = `http://${EXIT_NAME}:443/`;
  request.probe.cases.unshift(
    { caseID: 'socks', protocol: 'SOCKS5', url, expectedText: 'other' },
    { caseID: 'http', protocol: 'HTTP', url, expectedStatus: 404 },
  );
  return request;
}

// 交付完整响应，但保留出口的 END。检查应先关闭自己的写侧，不能直接截断 TLS。
async function holdProbeEnd(exit) {
  const peer = await exit.next();
  const reader = new SocketReader(peer);
  peer.write(Buffer.from([STATUS.OK]));
  const get = await reader.waitFor(() => reader.buffered().includes('\r\n\r\n') ? reader.buffered() : null);
  reader.release();
  assert.match(get.toString(), /^GET /);
  const ended = once(peer, 'end');
  peer.write('HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\nok');
  await ended;
  return peer;
}

test('完整检查：即使预期不匹配，也要等前项隧道排空再开始下一项', { timeout: 10000 }, async (t) => {
  const exit = await controlledExit(t);
  const { client, sample, receive, progress } = await startDesktopClient(t, exit.port, {}, ['--max-connections', '1']);
  client.send(fullProbe());
  for (const protocol of ['SOCKS5', 'HTTP']) {
    const peer = await holdProbeEnd(exit);
    // 采样应答排在已发进度之后。出口尚未交付 END，下一项不能开始抢占入口或出口名额。
    const metrics = await sample();
    assert.deepEqual([metrics.activeCount, metrics.upBytes, metrics.downBytes], [0, 0, 0]);
    assert.equal(progress.at(-1).protocol, protocol);
    const closed = once(peer, 'close');
    peer.end();
    await closed;
    assert.equal(peer.errored, null);
  }
  const final = await exit.next();
  final.end(Buffer.from([STATUS.NOT_ALLOWED]));
  const { data } = await receive('probeResult');
  assert.deepEqual(data.results.map((r) => r.code), ['ERR_BODY_MISMATCH', 'ERR_HTTP_STATUS', 'ERR_TARGET']);
});

test('完整检查：排空时撤销立即回收检查隧道，不发送下一项', { timeout: 5000 }, async (t) => {
  const exit = await controlledExit(t);
  const { client, sample, receive, progress } = await startDesktopClient(t, exit.port);
  client.send(fullProbe());
  // SOCKS5 透传时，出口收到 END 说明检查端已经读完响应并发出了 FIN。
  const peer = await holdProbeEnd(exit);
  const closed = new Promise((resolve) => peer.once('close', resolve));
  client.send({ type: 'cancelProbe', id: 'check' });
  const { data } = await receive('probeResult');
  assert.deepEqual(data.results.map((r) => [r.outcome, r.httpStatus, r.code]), [['cancelled', 200, 'ABORT_ERR']]);
  assert.ok(progress.every((item) => item.protocol === 'SOCKS5'));
  await closed;
  assert.equal((await sample()).activeCount, 0);
});

test('完整检查：源站不回 FIN 时有界回收，不改变完整响应的检查结论', { timeout: 5000 }, async (t) => {
  const exit = await controlledExit(t);
  const { client, receive } = await startDesktopClient(t, exit.port);
  const request = fullProbe();
  request.probe.deadlineMs = 75_000;
  request.probe.cases[1].expectedStatus = 200;
  client.send(request);
  const first = await holdProbeEnd(exit);
  first.end();
  const peer = await holdProbeEnd(exit);
  await new Promise((resolve) => peer.once('close', resolve));
  const final = await exit.next();
  final.end(Buffer.from([STATUS.NOT_ALLOWED]));
  const { data } = await receive('probeResult');
  assert.equal(data.results[1].outcome, 'succeeded');
  assert.equal(data.results[1].httpStatus, 200);
});

function fixedProbe(id = 'fixed') {
  return {
    type: 'probe', id,
    probe: { probeID: id, mode: 'fixed', deadlineMs: 3000, cases: [{ caseID: 'fixed', protocol: 'TCP' }] },
  };
}

test('固定建链检查：只等映射的真实目标应答，不发送应用字节或计量目标欢迎语', { timeout: 10000 }, async (t) => {
  const exit = await controlledExit(t);
  const { client, sample, receive, events, progress } = await startDesktopClient(t, exit.port, {},
    ['--target', `${TARGET.host}:${TARGET.port}`]);
  for (const [status, outcome] of [[STATUS.OK, 'succeeded'], [STATUS.NOT_ALLOWED, 'failed']]) {
    const id = 'fixed-' + status;
    client.send(fixedProbe(id));
    const peer = await exit.next();
    const closed = new Promise((resolve) => peer.once('close', resolve));
    const ended = new Promise((resolve) => {
      peer.once('end', () => resolve(true));
      peer.once('close', () => resolve(false));
    });
    let bytes = 0;
    peer.on('data', (data) => { bytes += data.length; });
    if (status === STATUS.OK) peer.write(Buffer.concat([Buffer.from([status]), Buffer.from('welcome')]));
    else peer.end(Buffer.from([status]));
    const { data, error } = await receive('probeResult');
    assert.equal(error, undefined);
    const [result] = data.results;
    assert.equal(result.outcome, outcome);
    assert.equal(result.protocol, 'TCP');
    assert.equal(result.stage, 'OPEN/RESULT');
    assert.equal(result.code, status ? 'ERR_TARGET' : undefined);
    assert.equal(result.resultByte, status || undefined);
    assert.equal(result.httpStatus, undefined);
    const stages = progress.filter((e) => e.probeID === id && !e.outcome);
    assert.deepEqual(stages.map((s) => s.stage), ['LOCAL', 'TCP/TLS', 'AUTH', 'OPEN/RESULT']);
    const summaries = events.filter((e) => e.probeID === id && e.kind === 'probe.summary');
    assert.equal(summaries.length, 1);
    assert.equal(summaries[0].outcome, outcome);
    if (status === STATUS.OK) {
      assert.equal(await ended, true, '接通后检查应该正常发送 END 而非截断 TLS');
      peer.end();
    }
    await closed;
    if (status === STATUS.OK) assert.equal(peer.errored, null);
    assert.equal(bytes, 0);
    assert.equal(events.some((e) => e.kind.startsWith('tunnel.')), false);
    const metrics = await sample();
    assert.deepEqual([metrics.activeCount, metrics.upBytes, metrics.downBytes], [0, 0, 0]);
  }
});

test('通配监听：固定检查匹配实际接入地址，目标欢迎语不计入业务', { timeout: 10000 }, async (t) => {
  const exit = await controlledExit(t);
  for (const host of ['0.0.0.0', '::', '::ffff:0:0']) {
    const { client, sample, receive, events } = await startDesktopClient(t, exit.port, {},
      ['--host', host, '--target', `${TARGET.host}:${TARGET.port}`]);
    client.send(fixedProbe());
    const peer = await exit.next();
    peer.resume();
    peer.end(Buffer.concat([Buffer.from([STATUS.OK]), Buffer.from('welcome')]));
    const { data } = await receive('probeResult');
    const [result] = data.results;
    const metrics = await sample();
    assert.deepEqual([result.outcome, result.stage, metrics.downBytes], ['succeeded', 'OPEN/RESULT', 0], host);
    assert.equal(events.some((e) => e.kind.startsWith('tunnel.')), false, host);
  }
});

test('固定建链检查：接通后不阻塞结果，但只在原始期限内后台排空', { timeout: 5000 }, async (t) => {
  const exit = await controlledExit(t);
  const { client, sample, receive } = await startDesktopClient(t, exit.port, {},
    ['--target', `${TARGET.host}:${TARGET.port}`, '--max-connections', '1']);
  const request = fixedProbe();
  request.probe.deadlineMs = 1000;
  client.send(request);
  const peer = await exit.next();
  const closed = new Promise((resolve) => peer.once('close', resolve));
  // 对端读完检查的 END 后故意不回 END，模拟不退出的目标。
  peer.resume();
  peer.write(Buffer.from([STATUS.OK]));
  const { data } = await receive('probeResult');
  assert.equal(data.results[0].outcome, 'succeeded');
  assert.equal(peer.destroyed, false);
  await closed;
  assert.equal(peer.readableEnded, true);
  assert.equal((await sample()).activeCount, 0);
});

test('固定入口：检查与真实业务并发，取消、接入满员不会结束或误算业务', { timeout: 10000 }, async (t) => {
  const exit = await controlledExit(t);
  const { client, sample, receive, events, port } = await startDesktopClient(t, exit.port, {},
    ['--target', `${TARGET.host}:${TARGET.port}`, '--max-connections', '2']);
  client.send(fixedProbe('cancel'));
  const checked = await exit.next();
  const closed = new Promise((resolve) => checked.once('close', resolve));
  const app = await application(port);
  t.after(() => app.socket.destroy());
  const transfer = await exit.next();
  transfer.write(Buffer.from([STATUS.OK, 0x41]));
  assert.deepEqual(await app.reader.read(1), Buffer.from('A'));
  client.send(fixedProbe('full'));
  const { data: { results: [rejected] } } = await receive('probeResult');
  assert.equal(rejected.probeID, 'full');
  assert.equal(rejected.outcome, 'failed');
  assert.equal(rejected.stage, 'LOCAL');
  assert.notEqual(rejected.code, 'ETIMEDOUT');
  client.send({ type: 'cancelProbe', id: 'cancel' });
  const { data: { results: [cancelled] } } = await receive('probeResult');
  assert.equal(cancelled.probeID, 'cancel');
  assert.equal(cancelled.outcome, 'cancelled');
  await closed;
  app.socket.write('B');
  assert.deepEqual(await transfer.readExactly(1), Buffer.from('B'));
  const metrics = await sample();
  assert.equal(metrics.tunnels[0].protocol, 'TCP');
  assert.equal(metrics.tunnels[0].peerPort, app.socket.localPort);
  assert.deepEqual(metrics.recentClosed, []);
  assert.deepEqual([metrics.activeCount, metrics.upBytes, metrics.downBytes], [1, 1, 1]);
  assert.deepEqual(events.filter((e) => e.kind.startsWith('tunnel.')).map((e) => e.kind), ['tunnel.opened']);
});

test('桌面 CONNECT 计数含乐观发送和同帧早到的业务数据，半关闭仍占一行，心跳与握手不计', { timeout: 10000 }, async (t) => {
  const exit = await controlledExit(t);
  const { port, sample, receive } = await startDesktopClient(t, exit.port);
  const early = Buffer.from('application upload');
  const reply = Buffer.from('response before handoff');
  const pending = open(port, TARGET.port, 'CONNECT', early);
  const peer = await exit.next();
  const opening = await sample();
  assert.equal(opening.activeCount, 0);
  peer.write(Buffer.concat([Buffer.from([STATUS.OK]), reply]));
  peer.sendHeartbeat();
  const app = await pending;
  t.after(() => app.socket.destroy());
  assert.deepEqual(await app.reader.read(reply.length), reply);
  assert.deepEqual(await peer.readExactly(early.length), early);
  const { event } = await receive('event', ({ event }) => event.kind === 'tunnel.opened');
  const live = await sample();
  const [row] = live.tunnels;
  assert.equal(live.seq, opening.seq + 1);
  assert.equal(live.activeCount, 1);
  assert.equal(row.tunnelID, event.tunnelID);
  assert.equal(row.protocol, 'CONNECT');
  assert.equal(row.host, TARGET.host);
  assert.deepEqual([row.peerHost, row.peerPort, row.localHost, row.localPort], [HOST, app.socket.localPort, HOST, port]);
  assert.equal(row.realIP, undefined);
  assert.equal(row.phase, 'forwarding');
  assert.deepEqual([row.upBytes, row.downBytes], [early.length, reply.length]);
  assert.ok(Number.isInteger(row.elapsedMs) && Number.isInteger(row.openMs));
  assert.ok(Number.isFinite(Date.parse(row.openedAt)));
  app.socket.end();
  peer.resume();
  await once(peer, 'end');
  assert.equal((await sample()).tunnels[0].phase, 'halfClosed');
  peer.sendHeartbeat();
  peer.end('!');
  assert.equal((await app.reader.read(1)).toString(), '!');
  await app.closed;
  const closed = await receive('event', ({ event }) => event.kind === 'tunnel.closed');
  assert.equal(closed.event.tunnelID, row.tunnelID);
  const total = await sample();
  assert.equal(total.activeCount, 0);
  assert.deepEqual([total.upBytes, total.downBytes], [early.length, reply.length + 1]);
  assert.deepEqual(total.recentClosed, [{ ...row, phase: 'closed', elapsedMs: closed.event.elapsedMs,
    downBytes: reply.length + 1 }]);
});

test('桌面业务与相同目标的检查并发，取消检查不影响在途连接或计数', { timeout: 10000 }, async (t) => {
  const exit = await controlledExit(t);
  const { port, sample, receive, client, events } = await startDesktopClient(t, exit.port);
  client.send(probeRequest());
  const probe = await exit.next();
  const cancelled = new Promise((resolve) => probe.once('close', resolve));
  probe.write(Buffer.from([STATUS.OK]));
  // 等到代理连接已交接，目标 HTTPS 仍在等待握手；这批 DATA 不属于业务。
  await once(probe, 'data');
  const payload = Buffer.from('ordinary transfer');
  const pending = open(port, TARGET.port, 'SOCKS5', payload);
  const peer = await exit.next();
  peer.write(Buffer.from([STATUS.OK]));
  const app = await pending;
  t.after(() => app.socket.destroy());
  assert.deepEqual(await peer.readExactly(payload.length), payload);
  const live = await sample();
  assert.equal(live.activeCount, 1);
  assert.equal(live.tunnels[0].protocol, 'SOCKS5');
  assert.equal(live.tunnels[0].peerPort, app.socket.localPort);
  assert.equal(live.upBytes, payload.length);
  client.send({ type: 'cancelProbe', id: 'check' });
  const { data } = await receive('probeResult');
  assert.equal(data.results[0].outcome, 'cancelled');
  const summaries = events.filter((event) => event.kind === 'probe.summary');
  assert.equal(summaries.length, 1);
  const [summary] = summaries;
  assert.equal(summary.probeID, 'probe-1');
  assert.equal(summary.caseID, undefined);
  assert.deepEqual([summary.passedCount, summary.totalCount, summary.outcome], [0, 1, 'cancelled']);
  await cancelled;
  assert.equal(events.filter((e) => e.kind === 'tunnel.opened').length, 1);
  const after = await sample();
  assert.equal(after.tunnels[0].tunnelID, live.tunnels[0].tunnelID);
  peer.write('ok');
  assert.equal((await app.reader.read(2)).toString(), 'ok');
  assert.ok(!JSON.stringify(events).includes(payload.toString()));
});

test('桌面目标不可达：失败阶段和原始结果可定位，不声称 DNS 失败或累加业务隧道', { timeout: 10000 }, async (t) => {
  const exit = await controlledExit(t);
  const { client, sample, events, receive } = await startDesktopClient(t, exit.port);
  client.send(probeRequest());
  const peer = await exit.next();
  peer.end(Buffer.from([STATUS.HOST_UNREACHABLE]));
  const { data } = await receive('probeResult');
  const failure = data.results[0];
  assert.equal(failure.stage, 'OPEN/RESULT');
  assert.equal(failure.outcome, 'failed');
  const event = events.find((e) => e.kind === 'probe.failed');
  assert.equal(event.probeID, 'probe-1');
  assert.equal(event.caseID, 'connect');
  assert.equal(event.message, '目标主机不可达');
  assert.equal(event.resultByte, 4);
  assert.ok(!JSON.stringify(events).includes(TOKEN_TEXT));
  const total = await sample();
  assert.deepEqual([total.activeCount, total.upBytes, total.downBytes], [0, 0, 0]);
});

test('桌面本机接入名额已满：检查在本机失败，不影响原应用或挂起到建链期限', { timeout: 10000 }, async (t) => {
  const exit = await controlledExit(t);
  const { port, client, receive, sample } = await startDesktopClient(t, exit.port, {}, ['--max-connections', '1']);
  const pending = open(port, TARGET.port);
  const peer = await exit.next();
  peer.write(Buffer.from([STATUS.OK]));
  const app = await pending;
  t.after(() => app.socket.destroy());
  client.send(probeRequest());
  const { data } = await receive('probeResult');
  const failure = data.results[0];
  assert.equal(failure.stage, 'LOCAL');
  assert.equal(failure.outcome, 'failed');
  assert.notEqual(failure.code, 'ETIMEDOUT');
  assert.equal((await sample()).activeCount, 1);
});

test('桌面隧道中断：匹配已交接的隧道 ID，保留终态和此前累计量', { timeout: 10000 }, async (t) => {
  const exit = await controlledExit(t);
  const { port, receive, sample } = await startDesktopClient(t, exit.port);
  const pending = open(port, TARGET.port);
  const peer = await exit.next();
  peer.write(Buffer.from([STATUS.OK, 0x41]));
  const app = await pending;
  t.after(() => app.socket.destroy());
  await app.reader.read(1);
  const initial = await sample();
  peer.destroy();
  const { event } = await receive('event', ({ event }) => event.kind === 'tunnel.interrupted');
  assert.equal(event.tunnelID, initial.tunnels[0].tunnelID);
  assert.equal(event.level, 'ERROR');
  const final = await sample();
  assert.deepEqual([final.activeCount, final.upBytes, final.downBytes], [0, 0, 1]);
});

test('桌面普通 HTTP：同一 socket 上的两条请求各自占用隧道，结束后保留总量', { timeout: 10000 }, async (t) => {
  const exit = await controlledExit(t);
  const { port, sample, receive } = await startDesktopClient(t, exit.port);
  const app = await application(port);
  t.after(() => app.socket.destroy());
  const request = (n) => `GET http://${EXIT_NAME}:443/${n} HTTP/1.1\r\nHost: ${EXIT_NAME}:443\r\n\r\n`;
  app.socket.write(request(1) + request(2));
  const peers = [await exit.next(), await exit.next()];
  const uploads = await Promise.all(peers.map(async (peer) => {
    peer.write(Buffer.from([STATUS.OK]));
    const reader = new SocketReader(peer);
    const request = await reader.waitFor(() => {
      const end = reader.buffered().indexOf('\r\n\r\n');
      return end < 0 ? null : reader.take(end + 4);
    });
    reader.release();
    return request.length;
  }));
  const { tunnels } = await sample();
  assert.equal(tunnels.length, 2);
  assert.notEqual(tunnels[0].tunnelID, tunnels[1].tunnelID);
  assert.ok(tunnels.every((row) => row.protocol === 'HTTP'));
  assert.ok(tunnels.every((row) => row.peerPort === app.socket.localPort && row.localPort === port));
  const response = 'HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok';
  for (const peer of peers) peer.end(response);
  for (let i = 0; i < 2; i++) await receive('event', ({ event }) => event.kind === 'tunnel.closed');
  const total = await sample();
  assert.deepEqual([total.activeCount, total.upBytes, total.downBytes], [0, uploads[0] + uploads[1], 2 * response.length]);
  assert.deepEqual(total.recentClosed.map((row) => row.tunnelID).sort(), tunnels.map((row) => row.tunnelID).sort());
});

test('桌面普通 HTTP：后序响应等候写回时仍占一行，取消不先报正常关闭', { timeout: 10000 }, async (t) => {
  const exit = await controlledExit(t);
  const { port, sample, receive, events } = await startDesktopClient(t, exit.port);
  const app = await application(port);
  t.after(() => app.socket.destroy());
  async function send(n) {
    app.socket.write(`GET http://${EXIT_NAME}:443/${n} HTTP/1.1\r\nHost: ${EXIT_NAME}:443\r\n\r\n`);
    const peer = await exit.next();
    const reader = new SocketReader(peer);
    peer.write(Buffer.from([STATUS.OK]));
    await reader.waitFor(() => reader.buffered().includes('\r\n\r\n') ? true : null);
    reader.release();
    return peer;
  }
  await send(1);
  const second = await send(2);
  const closed = once(second, 'close');
  const response = 'HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok';
  second.end(response);
  await closed;
  const held = await sample();
  assert.equal(held.activeCount, 2);
  assert.equal(held.tunnels.find((row) => row.downBytes === response.length).phase, 'draining');
  assert.equal(app.reader.length, 0);
  app.socket.resetAndDestroy();
  for (let i = 0; i < 2; i++) await receive('event', ({ event }) => event.kind === 'tunnel.interrupted');
  const total = await sample();
  assert.deepEqual([total.activeCount, total.downBytes], [0, response.length]);
  assert.equal(events.some((e) => e.kind === 'client.rejected'), false);
  for (const { tunnelID } of held.tunnels) {
    assert.deepEqual(events.filter((e) => e.tunnelID === tunnelID).map((e) => [e.kind, e.code]),
      [['tunnel.opened', undefined], ['tunnel.interrupted', 'ABORT_ERR']]);
  }
});

test('桌面普通 HTTP：空闲连接复位不算新请求被拒，解析失败仍记录拒绝', { timeout: 5000 }, async (t) => {
  const exit = await controlledExit(t);
  const events = [];
  const completed = Promise.withResolvers();
  const metrics = createMetrics((event) => {
    events.push(event);
    if (event.kind === 'tunnel.closed') completed.resolve();
  }, createProbeRegistry());
  const accept = createHttpProxy(clientConfig(exit.port, 5000, { metrics }));
  const closed = Promise.withResolvers();
  const entry = await listen((client) => {
    client.once('close', closed.resolve);
    accept(client, new SocketReader(client));
  });
  t.after(() => entry.close());

  const app = await application(entry.port);
  t.after(() => app.socket.destroy());
  app.socket.write(`GET http://${EXIT_NAME}:443/ HTTP/1.1\r\nHost: ${EXIT_NAME}:443\r\n\r\n`);
  const peer = await exit.next();
  peer.write(Buffer.from([STATUS.OK]));
  await once(peer, 'data');
  peer.end('HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok');
  await app.reader.waitFor(() => app.reader.buffered().includes('\r\n\r\nok') ? true : null);
  await completed.promise;
  app.socket.resetAndDestroy();
  await closed.promise;
  assert.deepEqual(events.map((e) => e.kind), ['tunnel.opened', 'tunnel.closed']);

  const malformed = await application(entry.port);
  t.after(() => malformed.socket.destroy());
  malformed.socket.write('GET / HTTP/1.1\r\nX-Long: ' + 'x'.repeat(16 * 1024) + '\r\n\r\n');
  assert.equal((await malformed.reader.read(12)).toString(), 'HTTP/1.1 400');
  assert.deepEqual(events.slice(2).map((e) => [e.kind, e.stage, e.code]),
    [['client.rejected', 'LOCAL', 'HPE_HEADER_OVERFLOW']]);
});

test('桌面 HTTP 无响应：网关 504 不算下载流量，终态保留无进展原因', { timeout: 5000 }, async (t) => {
  const exit = await controlledExit(t);
  const { port, sample, receive } = await startDesktopClient(t, exit.port, { TUNNEL_STALL_TIMEOUT_MS: '100' });
  const app = await application(port);
  t.after(() => app.socket.destroy());
  app.socket.write(`GET http://${EXIT_NAME}:443 HTTP/1.1\r\nHost: ${EXIT_NAME}:443\r\n\r\n`);
  const peer = await exit.next();
  peer.write(Buffer.from([STATUS.OK]));
  assert.equal((await app.reader.read(12)).toString(), 'HTTP/1.1 504');
  const { event } = await receive('event', ({ event }) => event.kind === 'tunnel.interrupted');
  assert.equal(event.message, '请求无进展');
  assert.equal(event.code, 'ETIMEDOUT');
  assert.equal(event.stage, 'RESPONSE');
  const current = await sample();
  assert.equal(current.downBytes, 0);
  assert.equal(current.activeCount, 0);
});

test('桌面 HTTP 请求方取消、源站提前响应与转发失败保留各自的结束原因', { timeout: 10000 }, async (t) => {
  const exit = await controlledExit(t);
  const { port, receive, sample, events } = await startDesktopClient(t, exit.port, { TUNNEL_STALL_TIMEOUT_MS: '500' });
  for (const [mode, code] of [
    ['等待响应时取消', 'ABORT_ERR'], ['上传中取消', 'ABORT_ERR'], ['正常提前响应', undefined],
    ['响应头后停顿', 'ETIMEDOUT'], ['源站响应截断', 'ERR_INCOMPLETE_RESPONSE'],
  ]) {
    const app = await application(port);
    t.after(() => app.socket.destroy());
    const uploading = mode === '上传中取消' || mode === '正常提前响应';
    const length = uploading ? 2 : 1;
    app.socket.write(`POST http://${EXIT_NAME}:443 HTTP/1.1\r\nHost: ${EXIT_NAME}:443\r\nContent-Length: ${length}\r\n\r\nA`);
    const peer = await exit.next();
    peer.write(Buffer.from([STATUS.OK]));
    const reader = new SocketReader(peer);
    await reader.waitFor(() => reader.buffered().includes('\r\n\r\nA') ? reader.buffered() : null);
    reader.release();
    const { tunnels: [row] } = await sample();
    if (mode === '正常提前响应') {
      peer.end('HTTP/1.1 413 Payload Too Large\r\nContent-Length: 0\r\n\r\n');
      assert.equal((await app.reader.read(12)).toString(), 'HTTP/1.1 413');
      app.socket.end('B');
    } else if (mode === '响应头后停顿' || mode === '源站响应截断') {
      peer.write('HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nA');
      assert.equal((await app.reader.read(12)).toString(), 'HTTP/1.1 200');
      if (mode === '源站响应截断') peer.end();
    } else {
      app.socket.resetAndDestroy();
    }
    const matches = (event) => event.tunnelID === row.tunnelID && event.kind !== 'tunnel.opened';
    const { event } = await receive('event', (packet) => matches(packet.event));
    assert.equal(event.kind, code ? 'tunnel.interrupted' : 'tunnel.closed', mode);
    assert.equal(event.code, code, mode);
    assert.equal((await sample()).activeCount, 0);
    assert.equal(events.filter(matches).length, 1, mode);
    app.socket.destroy();
  }
});

// 让 TLS 先关闭，本地 TCP 最后一块停在低于高水位的写队列内。
for (const protocol of ['TCP', 'SOCKS5', 'CONNECT']) {
  for (const timeout of [false, true]) {
    const outcome = timeout ? '超时复位' : '正常排空';
    test(`桌面 ${protocol}：TLS 先关闭时，保留本地 TCP 尾块至${outcome}`, { timeout: 10000 }, async (t) => {
      t.mock.timers.enable({ apis: ['setTimeout'] });
      const exit = await controlledExit(t);
      const events = [];
      const metrics = createMetrics((event) => events.push(event), createProbeRegistry());
      const config = clientConfig(exit.port, 5000, { metrics, stallTimeoutMs: 1000 });
      const accepted = Promise.withResolvers();
      const entry = await listen(accepted.resolve);
      t.after(() => entry.close());
      const pending = protocol === 'TCP' ? application(entry.port) : open(entry.port, TARGET.port, protocol);
      const client = await accepted.promise;
      const piped = once(client, 'pipe');
      let handoff;
      if (protocol === 'TCP') handoff = fixedForward(client, { ...config, target: TARGET }, 'local');
      else if (protocol === 'SOCKS5') handoff = acceptSocks(client, new SocketReader(client), config, 'local');
      else createHttpProxy(config)(client, new SocketReader(client));
      const peer = await exit.next();
      peer.write(Buffer.from([STATUS.OK]));
      const app = await pending;
      t.after(() => app.socket.destroy());
      await handoff;
      const [tunnel] = await piped;
      const closed = once(tunnel, 'close');
      client.cork();
      app.socket.end('go');
      assert.equal((await peer.readExactly(2)).toString(), 'go');
      const ended = once(peer, 'end');
      peer.resume();
      await ended;
      peer.end('tail');
      await closed;
      assert.equal(client.writableLength, 4);
      assert.equal(app.reader.length, 0);
      const held = metrics.sample();
      assert.deepEqual([held.activeCount, held.upBytes, held.downBytes], [1, 2, 4]);
      const [row] = held.tunnels;
      assert.deepEqual([row.protocol, row.phase, row.tunnelID], [protocol, 'draining', events[0].tunnelID]);
      assert.deepEqual(events.map((e) => e.kind), ['tunnel.opened']);

      const localClosed = once(client, 'close');
      if (timeout) t.mock.timers.tick(config.stallTimeoutMs);
      else client.uncork();
      await localClosed;
      assert.equal(await app.closed, timeout);
      assert.equal(app.reader.error?.code, timeout ? 'ECONNRESET' : undefined);
      assert.equal(app.reader.buffered().toString(), timeout ? '' : 'tail');
      const total = metrics.sample();
      assert.deepEqual([total.activeCount, total.upBytes, total.downBytes], [0, 2, 4]);
      assert.deepEqual(events.slice(1).map((e) => [e.tunnelID, e.kind, e.code]),
        [[row.tunnelID, timeout ? 'tunnel.interrupted' : 'tunnel.closed', timeout ? 'ETIMEDOUT' : undefined]]);
    });
  }
}

test('桌面计数在双向 END 后仍保留排空行，直至真实 TLS 关闭完成', { timeout: 5000 }, async (t) => {
  const exit = await controlledExit(t);
  const metrics = createMetrics(() => {}, createProbeRegistry());
  const client = new net.Socket();
  t.after(() => client.destroy());
  const pending = openTunnel({ ...clientConfig(exit.port), metrics }, TARGET, 'local', 'SOCKS5', client);
  const peer = await exit.next();
  peer.raw.pause();
  peer.end(Buffer.from([STATUS.OK]));
  const tunnel = claimTunnel(await pending, client);
  t.after(() => tunnel.destroy());
  const completion = finished(tunnel);
  const ends = Promise.all([once(tunnel, 'end'), once(tunnel, 'finish')]);
  tunnel.resume();
  tunnel.end();
  await ends;
  const localClosed = once(client, 'close');
  client.destroy();
  await localClosed;
  assert.equal(metrics.sample().tunnels[0].phase, 'draining');
  peer.resume();
  peer.raw.resume();
  await completion;
  assert.equal(metrics.sample().activeCount, 0);
});

test('桌面上传背压：只累计 TLS 已接受的 DATA，取消丢弃后续，排空不重复计数', { timeout: 10000 }, async (t) => {
  const exit = await controlledExit(t);
  const payload = Buffer.alloc(512 * 1024, 97);
  for (const cancel of [true, false]) {
    const metrics = createMetrics(() => {}, createProbeRegistry());
    const config = { ...clientConfig(exit.port), metrics };
    const client = new net.Socket();
    t.after(() => client.destroy());
    const pending = openTunnel(config, TARGET, 'local', 'SOCKS5', client);
    const peer = await exit.next();
    peer.write(Buffer.from([STATUS.OK]));
    const tunnel = claimTunnel(await pending, client);
    t.after(() => tunnel.destroy());
    // cork 使底层 TLS 在可预测的高水位上停住，而不是等待真实 TCP 缓冲区填满。
    tunnel.raw.cork();
    tunnel.write(payload);
    const partial = metrics.sample().upBytes;
    assert.ok(partial > 0 && partial < payload.length);
    assert.equal(tunnel.raw.writableNeedDrain, true);
    const localClosed = once(client, 'close');
    client.destroy();
    await localClosed;
    if (cancel) {
      const closed = once(tunnel, 'close');
      tunnel.destroy();
      await closed;
      assert.equal(metrics.sample().upBytes, partial);
    } else {
      const complete = finished(tunnel);
      tunnel.raw.uncork();
      tunnel.resume();
      tunnel.end();
      assert.deepEqual(await peer.readExactly(payload.length), payload);
      peer.resume();
      peer.end();
      await complete;
      assert.equal(metrics.sample().upBytes, payload.length);
    }
    assert.equal(metrics.sample().activeCount, 0);
  }
});
