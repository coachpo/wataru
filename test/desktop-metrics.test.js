'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const { on, once } = require('node:events');
const { finished } = require('node:stream/promises');
const net = require('node:net');
const tls = require('node:tls');
const { serverHandshake } = require('../src/tunnel/handshake.js');
const { STATUS } = require('../src/tunnel/protocol.js');
const { SocketReader } = require('../src/shared/socket-reader.js');
const { openTunnel, claimTunnel } = require('../src/client/open-tunnel.js');
const { createMetrics } = require('../src/control/metrics.js');
const { createProbeRegistry } = require('../src/control/client-probes.js');
const { HOST, EXIT_NAME, application, open } = require('./fixtures/path.js');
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

function probeRequest() {
  return {
    type: 'probe', id: 'check',
    probe: {
      probeID: 'probe-1', mode: 'quick', deadlineMs: 3000,
      cases: [{ caseID: 'connect', protocol: 'CONNECT', url: `https://${EXIT_NAME}/` }],
    },
  };
}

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
  const response = 'HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok';
  for (const peer of peers) peer.end(response);
  for (let i = 0; i < 2; i++) await receive('event', ({ event }) => event.kind === 'tunnel.closed');
  const total = await sample();
  assert.deepEqual([total.activeCount, total.upBytes, total.downBytes], [0, uploads[0] + uploads[1], 2 * response.length]);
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
