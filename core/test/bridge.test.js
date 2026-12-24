'use strict';

const assert = require('node:assert/strict');
const test = require('node:test');
const { once } = require('node:events');
const { randomBytes } = require('node:crypto');
const dgram = require('node:dgram');
const net = require('node:net');
const { SocketReader } = require('../src/shared/socket-reader.js');
const { createTlsServer } = require('../src/tunnel/tls-transport.js');
const { serverHandshake } = require('../src/tunnel/handshake.js');
const { readRequest, encodeResult } = require('../src/packet/protocol.js');
const { createBridgeIdentity } = require('../src/client/bridge-identity.js');
const { bridgeSocket, pinnedSocket } = require('./fixtures/bridge.js');
const { wrongBridge } = require('./fixtures/network-extension.js');
const { TOKEN, serverOptions } = require('./fixtures/tls.js');
const { HOST, FIRST, SECOND, temporary, startExit, profile, desktop, eventual } = require('./fixtures/routing-lab.js');

function data(payload, tcp) {
  const size = Buffer.alloc(tcp ? 3 : 2);
  size.writeUInt16BE(payload.length, size.length - 2);
  return Buffer.concat([size, payload]);
}

async function begin(bridge, request) {
  const socket = await bridgeSocket(bridge);
  const closed = new Promise((resolve) => socket.once('close', resolve));
  const reader = new SocketReader(socket);
  assert.equal(socket.alpnProtocol, 'twinferry/local-2');
  const bytes = Buffer.from(JSON.stringify(request) + '\n');
  socket.write(bytes.subarray(0, 7));
  socket.write(bytes.subarray(7));
  const reply = async () => {
    const header = await reader.waitFor(() => {
      const index = reader.buffered().indexOf(10);
      return index < 0 ? null : reader.take(index + 1);
    });
    return JSON.parse(header);
  };
  return { socket, closed, reader, reply };
}

async function destinations(t) {
  const hits = [];
  let port = 0;
  for (const host of [HOST, FIRST, SECOND]) {
    const tcp = net.createServer({ allowHalfOpen: true }, (socket) => {
      const data = [];
      socket.on('error', () => {});
      socket.on('data', (part) => data.push(part));
      socket.on('end', () => {
        hits.push([host, 'tcp', Buffer.concat(data)]);
        socket.end(host);
      });
    });
    tcp.listen(port, host);
    await once(tcp, 'listening');
    port = tcp.address().port;
    const udp = dgram.createSocket('udp4');
    udp.on('message', (message, peer) => {
      hits.push([host, 'udp', message]);
      udp.send(host, peer.port, peer.address);
    });
    udp.bind(port, host);
    await once(udp, 'listening');
    t.after(() => { udp.close(); tcp.close(); });
  }
  return { hits, port };
}

for (const [mode, error] of [
  ['wrongCertificate', { code: /^(DEPTH_ZERO_SELF_SIGNED_CERT|ERR_BRIDGE_IDENTITY)$/ }],
  ['missingALPN', { code: 'ERR_BRIDGE_IDENTITY' }],
  ['badAck', { code: 'ERR_BRIDGE_ACK' }],
  ['eofAck', /读取完成前关闭/],
  ['joinedAck', { code: 'ERR_BRIDGE_ACK' }],
]) {
  test('扩展对端不能在身份或令牌应答无效时收到目标：' + mode, { timeout: 5000 }, async () => {
    const identity = createBridgeIdentity();
    const peer = await wrongBridge(identity, mode);
    try {
      const request = { kind: 'tcp', host: 'private.test', port: 53, app: 'org.example.private' };
      const bridge = { bridgePort: peer.port, certificate: identity.certificate, token: identity.token };
      await assert.rejects(begin(bridge, request).then(({ socket }) => socket.destroy()), error);
    } finally {
      await peer.verify();
    }
  });
}

test('真实桥在完整认证前不访问目标；拒绝错误令牌、截断和与令牌同批的请求', { timeout: 15000 }, async (t) => {
  const root = temporary(t);
  let visits = 0;
  const target = net.createServer((socket) => {
    visits++;
    socket.end();
  });
  target.listen(0, HOST);
  await once(target, 'listening');
  t.after(() => target.close());
  const control = await desktop(t, root, profile(root, 1, {
    capture: { mode: 'transparent' }, policy: { mode: 'direct' },
  }));
  const { bridge } = control.expected;
  const token = Buffer.from(bridge.token, 'base64');
  const stale = Buffer.from(token);
  stale[0] ^= 1;
  const destination = Buffer.from(JSON.stringify({ kind: 'tcp', host: HOST, port: target.address().port }) + '\n');
  for (const [bytes, expected] of [
    [token.subarray(0, 31), []],
    [stale, [1]],
    [Buffer.concat([token, destination]), [1]],
  ]) {
    const socket = await pinnedSocket(bridge);
    try {
      const reader = new SocketReader(socket);
      const closed = once(socket, 'close');
      if (bytes.length < 32) socket.end(bytes);
      else socket.write(bytes);
      await closed;
      assert.deepEqual(reader.buffered(), Buffer.from(expected));
      assert.equal(visits, 0);
    } finally {
      socket.destroy();
    }
  }
  const socket = await pinnedSocket(bridge);
  try {
    const reader = new SocketReader(socket);
    socket.write(token.subarray(0, 7));
    socket.write(token.subarray(7));
    assert.deepEqual(await reader.read(1), Buffer.of(0));
    assert.equal(visits, 0);
    socket.write(destination);
    const ok = Buffer.from('{"ok":true}\n');
    assert.deepEqual(await reader.read(ok.length), ok);
    socket.write(Buffer.of(1, 0, 0));
    assert.deepEqual(await reader.read(3), Buffer.of(1, 0, 0));
    const closed = once(socket, 'close');
    socket.end();
    await closed;
    assert.equal(visits, 1);
  } finally {
    socket.destroy();
  }
});

test('应用身份改变相同域名的真实 TCP/UDP 路径和解析位置，故障仍归指定的非默认线路', { timeout: 20000 }, async (t) => {
  const root = temporary(t);
  const site = await destinations(t);
  const a = await startExit(t, root, FIRST, ['--udp', '1']);
  const b = await startExit(t, root, SECOND, ['--udp', '1']);
  const selected = 'org.test.proxy';
  const fallback = 'org.test.local';
  const control = await desktop(t, root, profile(root, a.port, {
    capture: { mode: 'transparent', dnsProxy: true },
    policy: { mode: 'direct', rules: [{ id: 'named', type: 'app', value: selected, action: 'proxy', routeID: 'b' }] },
    routes: [{ id: 'a', kind: 'tcp', dialHost: HOST, dialPort: a.port },
      { id: 'b', kind: 'tcp', dialHost: HOST, dialPort: b.port }],
  }));
  const { bridge } = control.expected;
  const connect = (kind, app) => begin(bridge, { kind, app, host: 'github.com', port: site.port });
  const expectedHits = [];
  const body = randomBytes(1300);
  for (const [app, address] of [[fallback, HOST], [selected, SECOND]]) {
    for (const kind of ['tcp', 'udp']) {
      const channel = await connect(kind, app);
      assert.deepEqual(await channel.reply(), { ok: true });
      const { metrics } = await control.snapshot();
      const row = metrics.tunnels.find((item) => item.app === app && item.protocol === kind.toUpperCase());
      assert.equal(row.action, app === fallback ? 'direct' : 'proxy');
      assert.equal(row.ruleID, app === fallback ? undefined : 'named');
      assert.equal(row.routeID, app === fallback ? undefined : 'b');
      assert.equal(row.capture, 'transparent');
      const tcp = kind === 'tcp';
      const frame = data(body, tcp);
      channel.socket.write(frame.subarray(0, 1));
      channel.socket.write(frame.subarray(1));
      if (tcp) channel.socket.write(Buffer.from([1, 0, 0]));
      const answer = data(Buffer.from(address), tcp);
      assert.deepEqual(await channel.reader.read(answer.length), answer);
      if (tcp) assert.deepEqual(await channel.reader.read(3), Buffer.from([1, 0, 0]));
      channel.socket.end();
      await channel.closed;
      expectedHits.push([address, kind, body]);
    }
  }
  assert.deepEqual(site.hits, expectedHits);
  assert.deepEqual(control.dns(), ['github.com', 'github.com']);
  assert.deepEqual(a.dns(), []);
  assert.ok(b.dns().length >= 1);
  await b.stop();
  for (const kind of ['tcp', 'udp']) {
    const channel = await connect(kind, selected);
    assert.deepEqual(await channel.reply(), { ok: false, code: 'ECONNREFUSED' });
    await channel.closed;
  }
  const { metrics, events } = await control.snapshot();
  assert.equal(metrics.activeCount, 0);
  assert.equal(metrics.directUpBytes, body.length * 2);
  assert.equal(metrics.proxyUpBytes, body.length * 2);
  assert.equal(metrics.directDownBytes, HOST.length * 2);
  assert.equal(metrics.proxyDownBytes, SECOND.length * 2);
  const failures = events.filter((event) => event.kind === 'tunnel.failed');
  assert.equal(failures.length, 2);
  for (const failure of failures) {
    assert.equal(failure.app, selected);
    assert.equal(failure.routeID, 'b');
    assert.equal(failure.action, 'proxy');
    assert.equal(failure.ruleID, 'named');
  }
  assert.deepEqual(site.hits, expectedHits);
  assert.deepEqual(a.dns(), []);
  assert.deepEqual(control.dns(), ['github.com', 'github.com']);
});

for (const kind of ['tcp', 'udp', 'ip']) {
  test('等待授权或目标时扩展取消 ' + kind + '，清理对端，不等待建链超时', { timeout: 15000 }, async (t) => {
    const root = temporary(t);
    const entered = Promise.withResolvers();
    const released = Promise.withResolvers();
    const gate = Promise.withResolvers();
    const finished = [];
    let opened = false;
    const server = createTlsServer(serverOptions({ allowPackets: true }), (raw) => {
      const run = async () => {
        if (raw.alpnProtocol === 'simple-tunnel/6') {
          entered.resolve();
          const reader = new SocketReader(raw);
          await reader.read(37);
          await gate.promise;
          raw.write(Buffer.from([0, 0, 0, 35, 40]));
          try { await reader.read(1); opened = true; } catch {}
          raw.destroy();
          released.resolve();
          return;
        }
        const tunnel = await serverHandshake(raw, TOKEN, 5000, 'twinferry/7');
        const request = await readRequest(tunnel);
        if (request.kind === 'probe') {
          tunnel.end(encodeResult(0, { udp: true, tunHelper: 'available', mtu: 1280 }));
          tunnel.resume();
          return;
        }
        assert.equal(request.kind, kind);
        entered.resolve();
        await new Promise((resolve) => tunnel.once('close', resolve));
        assert.equal(tunnel.failure?.code, 'ERR_PACKET_CANCELLED');
        released.resolve();
      };
      finished.push(run().catch(released.reject));
    });
    server.listen(0, HOST);
    await once(server, 'listening');
    t.after(() => server.close());
    const config = profile(root, server.address().port, { capture: { mode: kind === 'ip' ? 'tun' : 'transparent', mtu: 1280 },
      policy: { mode: 'proxy' }, connectTimeoutMs: 9000 });
    const control = await desktop(t, root, config);
    const channel = await begin(control.expected.bridge, { kind, host: 'github.com', port: 80 });
    await entered.promise;
    channel.socket.end();
    await channel.closed;
    gate.resolve();
    const deadline = setTimeout(() => released.reject(new Error('未及时撤销扩展建链')), 2000);
    try { await released.promise; } finally { clearTimeout(deadline); }
    assert.equal(opened, false);
    await Promise.all(finished);
    await eventual(async () => !(await control.snapshot()).metrics.activeCount);
  });
}
