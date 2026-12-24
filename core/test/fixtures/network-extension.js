'use strict';

// Swift 扩展通道互通测试。除临时回环目标外不配置可用线路，不使用系统 DNS。
const fs = require('node:fs');
const net = require('node:net');
const tls = require('node:tls');
const dgram = require('node:dgram');
const { once } = require('node:events');
const { setTimeout: delay } = require('node:timers/promises');
const { startBridge } = require('../../src/client/bridge.js');
const { createBridgeIdentity } = require('../../src/client/bridge-identity.js');
const { createMetrics } = require('../../src/control/metrics.js');
const { SocketReader } = require('../../src/shared/socket-reader.js');
const { createNetwork } = require('../../../networking/routing');
const assert = require('node:assert/strict');

function tlsOptions({ key, cert }) {
  return {
    key, cert, ALPNProtocols: ['twinferry/local-2'],
    minVersion: 'TLSv1.3', maxVersion: 'TLSv1.3', ciphers: 'TLS_CHACHA20_POLY1305_SHA256',
  };
}

async function scripted() {
  const identity = createBridgeIdentity();
  const { token, certificate } = identity;
  const server = tls.createServer(tlsOptions(identity));
  server.on('tlsClientError', (error) => { throw error; });
  const accepted = once(server, 'secureConnection');
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  publish({ token, certificate, bridgePort: server.address().port });
  const [socket] = await accepted;
  server.close();
  assert.equal(socket.alpnProtocol, 'twinferry/local-2');
  const reader = new SocketReader(socket);
  assert.ok((await reader.read(32)).equals(Buffer.from(token, 'base64')));
  assert.equal(reader.release().length, 0, '应答前不得发送扩展请求');
  socket.write(Buffer.of(0));
  socket.pipe(process.stdout, { end: false });
  process.stdin.pipe(socket);
  await once(socket, 'close');
}

function publish(ports) {
  fs.writeFileSync('ready.tmp', JSON.stringify(ports), { flag: 'wx' });
  fs.renameSync('ready.tmp', 'ready.json');
}

// 对端与客户端独立计数：错误身份不得收到令牌，错误应答不得收到目标。
async function wrongBridge(identity, mode) {
  const options = tlsOptions(mode === 'wrongCertificate' ? createBridgeIdentity() : identity);
  if (mode === 'missingALPN') delete options.ALPNProtocols;
  const trusted = mode !== 'wrongCertificate' && mode !== 'missingALPN';
  const observed = { connections: 0, authenticated: 0 };
  const server = tls.createServer(options, (socket) => {
    socket.on('error', () => {});
    let bytes = Buffer.alloc(0);
    socket.on('data', (data) => {
      if (!trusted) throw new Error(mode + ' 收到了令牌或扩展请求');
      bytes = Buffer.concat([bytes, data]);
      assert.ok(bytes.length <= 32, mode + ' 收到了扩展请求');
      if (bytes.length < 32) return;
      assert.ok(bytes.equals(Buffer.from(identity.token, 'base64')));
      observed.authenticated++;
      if (mode === 'eofAck') socket.end();
      else if (mode === 'badAck') socket.write(Buffer.of(0x7f));
      else socket.write(Buffer.from('\x00{"ok":true}\n'));
    });
  });
  server.on('connection', () => { observed.connections++; });
  server.on('tlsClientError', (_error, socket) => socket.destroy());
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return {
    mode, port: server.address().port,
    async verify() {
      await new Promise((resolve) => server.close(resolve));
      assert.ok(observed.connections, mode + ' 未连接');
      if (trusted) assert.ok(observed.authenticated, mode + ' 未收到完整令牌');
    },
  };
}

async function main() {
  if (fs.readdirSync('.').length) throw new Error('需要空白的原生测试目录');
  if (process.argv[2] === '--scripted') return scripted();
  const config = {
    connectTimeoutMs: 3000, heartbeatTimeoutMs: 3000, stallTimeoutMs: 5000,
    metrics: createMetrics(() => {}, new WeakMap()),
  };
  const path = { id: 'offline', endpointID: 'exit', kind: 'tcp' };
  const profile = {
    capture: { mode: 'transparent', dnsProxy: true }, dnsServers: ['127.0.0.1'],
    routePolicy: 'locked', selectedRouteID: path.id, endpointID: path.endpointID,
    routes: [{ ...path, identity: {} }],
    policy: { mode: 'direct', rules: [{ id: 'app', type: 'app', value: 'org.example.proxy', action: 'proxy' }] },
  };
  config.network = createNetwork(config, { profile, states: [{ ...path, state: 'failed' }] });
  const identity = createBridgeIdentity();
  const bridge = await startBridge(config, 0, identity);
  const host = '127.0.0.1';
  const stream = net.createServer({ allowHalfOpen: true }, (socket) => {
    socket.write('welcome:');
    const bytes = [];
    socket.on('data', (data) => bytes.push(data));
    socket.once('end', () => socket.end(Buffer.concat(bytes)));
  });
  stream.listen(0, host);
  await once(stream, 'listening');
  const packets = dgram.createSocket('udp4');
  packets.on('message', (message, peer) => packets.send(message, peer.port, peer.address));
  packets.bind(0, host);
  await once(packets, 'listening');
  const negative = await Promise.all(['wrongCertificate', 'missingALPN', 'badAck', 'eofAck', 'joinedAck']
    .map((mode) => wrongBridge(identity, mode)));
  const tun = createNetwork(config, {
    profile: {
      ...profile, capture: { mode: 'tun', dnsProxy: true, mtu: 1280 }, policy: { mode: 'proxy' },
      routes: [{ ...path, dialHost: 'bootstrap.test', identity: {} }],
    },
    states: [{ ...path, state: 'failed' }],
  });
  assert.deepEqual(tun.resolvers, []);
  const dnsTunnel = await startBridge({ ...config, network: tun });
  const ports = Object.fromEntries(negative.map(({ mode, port }) => [mode, port]));
  publish({ ...bridge, dnsTunnel, tcp: stream.address().port, udp: packets.address().port, ...ports });
  process.stdin.resume();
  await once(process.stdin, 'end');
  await Promise.all(negative.map((peer) => peer.verify()));
  const until = performance.now() + 3000;
  while (config.metrics.sample().activeCount && performance.now() < until) await delay(10);
  const { activeCount, directUpBytes, directDownBytes } = config.metrics.sample();
  if (activeCount || !directUpBytes || !directDownBytes) throw new Error('扩展连接没有正确转发或收尾');
}

if (require.main === module) {
  setTimeout(() => process.exit(1), 30000).unref();
  main().then(() => process.exit(0), (error) => { console.error(error); process.exit(1); });
}

module.exports = { wrongBridge };
