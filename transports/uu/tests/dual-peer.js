'use strict';

// Only the cloud edge and packetFlow are fixtures. The bridge identity and test
// packets travel over private pipes, never on a process command line.
const assert = require('node:assert/strict');
const { once } = require('node:events');
const fs = require('node:fs');
const https = require('node:https');
const { createInterface } = require('node:readline');
const { bridge } = require('../../../core/test/fixtures/cloudflare-edge.js');
const { bridgeSocket } = require('../../../core/test/fixtures/bridge.js');
const { SocketReader } = require('../../../core/src/shared/socket-reader.js');
const { coalesce, contains, parseIP, parseRange } = require('../../../networking/policy/address.js');

async function openIP(settings) {
  const socket = await bridgeSocket(settings);
  const reader = new SocketReader(socket);
  const closed = new Promise((resolve) => socket.once('close', resolve));
  socket.write('{"kind":"ip"}\n');
  const hello = await reader.waitFor(() => {
    const end = reader.buffered().indexOf(10);
    return end < 0 ? null : reader.take(end + 1);
  });
  const plan = JSON.parse(hello);
  assert.ok(plan.ok, plan.code);
  assert.equal(plan.mtu, 1280);
  assert.deepEqual(plan.dnsServers, []); // An independent DNS provider was selected.
  assert.deepEqual(plan.includedRoutes, ['0.0.0.0/0', '::/0']);
  const outside = coalesce(plan.excludedRoutes.map(parseRange));
  for (const host of ['127.0.0.1', '::1']) assert.ok(contains(outside, parseIP(host)), host);
  assert.ok(!contains(outside, parseIP('8.8.8.8')));
  return { socket, reader, closed, prefixes: plan.excludedRoutes.length };
}

async function main() {
  assert.ok(fs.existsSync('/.dockerenv'));
  assert.deepEqual(fs.readdirSync('/sys/class/net'), ['lo']);
  const sockets = new Set();
  const edge = https.createServer({
    cert: fs.readFileSync('/etc/ssl/certs/twinferry-edge.pem'), key: fs.readFileSync('/tmp/edge.key'),
  });
  let upgrades = 0;
  edge.on('upgrade', (request, socket, head) => {
    upgrades++;
    sockets.add(socket);
    socket.on('error', () => {});
    socket.once('close', () => sockets.delete(socket));
    bridge(request, socket, head, Number(process.argv[2]));
  });
  async function stopEdge() {
    if (!edge.listening) return;
    const closed = once(edge, 'close');
    edge.close();
    for (const socket of sockets) socket.destroy();
    await closed;
  }
  let ip;
  try {
    for await (const line of createInterface({ input: process.stdin })) {
      const { action, settings, packet } = JSON.parse(line);
      let data = {};
      switch (action) {
        case 'start':
          edge.listen(443, '127.0.0.1');
          await once(edge, 'listening');
          break;
        case 'stop':
          await stopEdge();
          break;
        case 'open':
          ip = await openIP(settings);
          data.prefixes = ip.prefixes;
          break;
        case 'echo':
          ip.socket.write(Buffer.from(packet, 'base64'));
          data.packet = (await ip.reader.read((await ip.reader.read(2)).readUInt16BE())).toString('base64');
          break;
        case 'close':
        case 'lost':
          if (action === 'close') ip.socket.end();
          await ip.closed;
          ip = undefined;
          break;
        case 'status':
          break;
        default:
          throw new Error('unknown fixture operation');
      }
      console.log(JSON.stringify({ upgrades, active: sockets.size, ...data }));
    }
  } finally {
    ip?.socket.destroy();
    await stopEdge();
  }
}

main().catch((error) => { console.error(error); process.exitCode = 1; });
