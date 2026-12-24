'use strict';

const assert = require('node:assert/strict');
const { fork } = require('node:child_process');
const dgram = require('node:dgram');
const { once } = require('node:events');
const fs = require('node:fs');
const net = require('node:net');
const os = require('node:os');
const path = require('node:path');
const { text } = require('node:stream/consumers');
const { SocketReader } = require('../../core/src/shared/socket-reader.js');
const { childEnv, serverArgs } = require('../../core/test/fixtures/tls.js');
const { address, response } = require('./messages.js');

const local = '127.0.0.2';
const remote = '127.0.0.1';

function reply(packet, suffix) {
  const type = packet.readUInt16BE(packet.length - 4);
  return response(packet, [address(type === 1 ? 4 : 6, suffix)]);
}

// 两个独立的合成解析器使用不同地址、传输和返回值。只在独立 Linux 网络空间运行。
async function resolvers(t, hold, target = remote) {
  assert.ok(fs.existsSync('/.dockerenv'), '需要一次性 Docker 容器');
  assert.deepEqual(Object.keys(os.networkInterfaces()), ['lo'], '需要 --network none');
  const requests = { local: [], remote: [] };
  const udp = dgram.createSocket('udp4');
  udp.on('message', (packet, peer) => {
    requests.local.push(packet);
    udp.send(reply(packet, 1), peer.port, peer.address);
  });
  udp.bind(53, local);
  await once(udp, 'listening');
  t.after(() => udp.close());

  const tcp = net.createServer(async (socket) => {
    socket.setTimeout(5000, () => socket.destroy());
    socket.on('error', () => {});
    const reader = new SocketReader(socket);
    const length = (await reader.read(2)).readUInt16BE();
    const packet = await reader.read(length);
    assert.deepEqual(reader.release(), []);
    requests.remote.push(packet);
    if (hold) return hold(socket);
    const result = reply(packet, 2);
    const size = Buffer.alloc(2);
    size.writeUInt16BE(result.length);
    socket.write(size.subarray(0, 1));
    socket.end(Buffer.concat([size.subarray(1), result]));
  });
  tcp.listen(53, target);
  await once(tcp, 'listening');
  t.after(() => new Promise((resolve) => tcp.close(resolve)));
  return requests;
}

async function startExit(t, target = remote, directory = 'core') {
  const host = net.isIPv6(target) ? '[' + target + ']' : target;
  const [entry, ...args] = serverArgs(0, ['--allow-target', host + ':53']);
  const child = fork(path.resolve(directory, entry), args, {
    env: childEnv({ SIMPLE_TUNNEL_SUPERVISED: '1' }),
    stdio: ['ignore', 'pipe', 'inherit', 'ipc'],
  });
  const log = text(child.stdout);
  const exited = once(child, 'exit');
  const stop = async () => {
    if (child.connected) child.disconnect();
    assert.deepEqual(await exited, [0, null]);
    return log;
  };
  t.after(stop);
  const [{ port }] = await once(child, 'message', { signal: AbortSignal.timeout(10_000) });
  return { port, stop, pid: child.pid };
}

module.exports = { local, remote, reply, resolvers, startExit };
