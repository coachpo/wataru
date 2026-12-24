'use strict';

// 仅供 docs/transports.md 中的隔离容器检查。Edge 和连接器由回环 WSS 转发点代替；
// 入口是未经修改的官方 cloudflared，内层是实际的客户端协议和 Linux 出口进程。
const assert = require('node:assert/strict');
const { fork } = require('node:child_process');
const { createHash, randomBytes } = require('node:crypto');
const dgram = require('node:dgram');
const { once } = require('node:events');
const fs = require('node:fs');
const https = require('node:https');
const net = require('node:net');
const path = require('node:path');
const { buffer } = require('node:stream/consumers');
const { finished } = require('node:stream/promises');
const { checkCloudflare } = require('../../src/control/cloudflare.js');
const { createTransportPool } = require('../../src/control/transports.js');
const { openRemote } = require('../../src/client/open-tunnel.js');
const { openPacket } = require('../../src/packet/client.js');
const { SocketReader } = require('../../src/shared/socket-reader.js');
const { childEnv, clientConfig, serverArgs, WRONG_TOKEN } = require('./tls.js');
const { listen, until } = require('./path.js');

const HOSTNAME = 'edge.twinferry.test';
const LOOPBACK = '127.0.0.1';

function frame(data, opcode = 2) {
  const header = Buffer.from([0x80 | opcode, data.length < 126 ? data.length : 126, 0, 0]);
  if (data.length < 126) return Buffer.concat([header.subarray(0, 2), data]);
  header.writeUInt16BE(data.length, 2);
  return Buffer.concat([header, data]);
}

async function bridge(request, socket, head, exitPort) {
  assert.equal(request.headers.host, HOSTNAME);
  const accept = createHash('sha1').update(request.headers['sec-websocket-key'] +
    '258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest('base64');
  socket.write('HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n' +
    'Sec-WebSocket-Accept: ' + accept + '\r\n\r\n');
  const upstream = net.connect(exitPort, LOOPBACK);
  const reader = new SocketReader(socket);
  reader.unshift(head);
  upstream.on('error', () => socket.destroy());
  upstream.once('close', () => socket.end());
  upstream.on('data', (data) => {
    for (let i = 0; i < data.length; i += 16384) {
      if (!socket.write(frame(data.subarray(i, i + 16384)))) upstream.pause();
    }
  });
  socket.on('drain', () => upstream.resume());
  try {
    while (!socket.destroyed) {
      const [first, second] = await reader.read(2);
      assert.ok(second & 0x80, '客户端 WebSocket 帧缺少掩码');
      const opcode = first & 15;
      let n = second & 127;
      if (n === 126) n = (await reader.read(2)).readUInt16BE();
      else if (n === 127) n = Number((await reader.read(8)).readBigUInt64BE());
      const mask = await reader.read(4);
      const data = await reader.read(n);
      for (let i = 0; i < n; i++) data[i] ^= mask[i % 4];
      if (opcode === 8) return;
      if (opcode === 9) socket.write(frame(data, 10));
      else {
        assert.ok(opcode === 2 || opcode === 0, '只接受二进制和续帧');
        if (!upstream.write(data)) await once(upstream, 'drain');
      }
    }
  } catch (error) {
    if (error instanceof assert.AssertionError || !(reader.ended || socket.destroyed)) throw error;
  } finally {
    reader.release();
    upstream.destroy();
    socket.destroy();
  }
}

async function tcp(config, pool, snapshots) {
  const echo = await listen((socket) => socket.pipe(socket));
  const block = randomBytes(256 * 1024);
  try {
    const tunnel = await openRemote(config, { host: LOOPBACK, port: echo.port }, AbortSignal.timeout(10_000));
    const [active] = await pool.refreshOutside();
    assert.deepEqual(active.outside, [HOSTNAME, LOOPBACK]);
    const before = snapshots.length;
    await pool.networkChanged();
    assert.ok(snapshots.length > before, '切网后未发布新线路状态');
    for (const outside of snapshots.slice(before)) {
      assert.deepEqual(outside, active.outside, '切网期间不得临时移除正在使用的 WebSocket 对端');
    }
    assert.deepEqual(pool.snapshot()[0].outside, active.outside);
    tunnel.end(block);
    assert.deepEqual(await buffer(tunnel), block);
    return block.length;
  } finally {
    await echo.close();
  }
}

async function udp(config, version) {
  const host = version === 4 ? LOOPBACK : '::1';
  const echo = dgram.createSocket('udp' + version);
  echo.on('message', (message, peer) => echo.send(message, peer.port, peer.address));
  echo.bind(0, host);
  await once(echo, 'listening');
  let session;
  const sizes = [0, 1, 1200, 16_384, 32_000];
  try {
    session = await openPacket(config, { kind: 'udp', target: { host, port: echo.address().port } });
    const reader = new SocketReader(session.stream);
    for (const size of sizes) {
      const block = randomBytes(size + 2);
      block.writeUInt16BE(size);
      session.stream.write(block.subarray(0, 1));
      session.stream.write(block.subarray(1));
      assert.deepEqual(await reader.read(block.length), block);
    }
    reader.release();
    session.stream.end();
    await finished(session.stream, { cleanup: true });
    return sizes;
  } finally {
    session?.stream.destroy();
    echo.close();
  }
}

async function main(helper, tun) {
  assert.ok(fs.existsSync('/.dockerenv'), '需要一次性 Docker 容器');
  assert.deepEqual(fs.readdirSync('/sys/class/net'), ['lo'], '需要 --network none');
  const cloudflare = { hostname: HOSTNAME, helper, stateDir: '/tmp/cloudflare-test' };
  await checkCloudflare(cloudflare);
  const snapshots = [];
  const pool = createTransportPool({
    routes: [{ id: 'cf', endpointID: 'exit', kind: 'cloudflare', cloudflare }],
    onChange: ([state]) => snapshots.push(state.outside),
  });
  const edge = https.createServer({
    cert: fs.readFileSync('/etc/ssl/certs/twinferry-edge.pem'), key: fs.readFileSync('/tmp/edge.key'),
  });
  const [script, ...args] = serverArgs(0, ['--udp', '1', ...(tun ? ['--tun-helper', tun] : [])]);
  const server = fork(script, args, {
    cwd: path.join(__dirname, '../..'), env: childEnv(), stdio: ['ignore', 'inherit', 'inherit', 'ipc'],
  });
  const exited = once(server, 'exit');
  const sockets = new Set();
  let connections = 0;
  try {
    const [{ port }] = await once(server, 'message', { signal: AbortSignal.timeout(10_000) });
    edge.on('upgrade', (request, socket, head) => {
      connections++;
      sockets.add(socket);
      socket.on('error', () => {});
      socket.once('close', () => sockets.delete(socket));
      bridge(request, socket, head, port);
    });
    edge.listen(443, LOOPBACK);
    await once(edge, 'listening');
    pool.start();
    await until(() => pool.snapshot()[0].state === 'ready', 'cloudflared 没有交付回环端点');
    const config = clientConfig(pool.snapshot()[0].dialPort, 10_000);
    await assert.rejects(openPacket({ ...config, token: WRONG_TOKEN }, { kind: 'probe' }), { code: 'ERR_TUNNEL_AUTH' });
    const { capabilities } = await openPacket(config, { kind: 'probe' });
    assert.deepEqual(capabilities, { udp: true, ip: !!tun });
    const result = { tcpBytes: await tcp(config, pool, snapshots), udp4: await udp(config, 4), udp6: await udp(config, 6) };
    if (tun) {
      const { exercise } = require('../../../tests/network/quic.js');
      for (const kind of ['udp', 'ip']) {
        for (const version of [4, 6]) console.log(JSON.stringify(await exercise(config, kind, version)));
      }
    }
    assert.equal(connections, tun ? 9 : 5);
    await until(() => !sockets.size, 'WSS 连接未回收');
    console.log(JSON.stringify({ ...result, connections, capabilities }));
  } finally {
    await pool.stop();
    for (const socket of sockets) socket.destroy();
    edge.close();
    server.kill('SIGTERM');
    await exited;
  }
}

if (require.main === module) {
  main(...process.argv.slice(2)).catch((error) => { console.error(error); process.exitCode = 1; });
}

module.exports = { bridge };
