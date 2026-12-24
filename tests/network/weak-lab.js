'use strict';

const assert = require('node:assert/strict');
const { execFileSync, fork } = require('node:child_process');
const { randomBytes } = require('node:crypto');
const dgram = require('node:dgram');
const { once } = require('node:events');
const { join } = require('node:path');
const { openPacket } = require('../../core/src/packet/client.js');
const { SocketReader } = require('../../core/src/shared/socket-reader.js');
const { childEnv, clientConfig, serverArgs } = require('../../core/test/fixtures/tls.js');
const { resources } = require('./performance-stats.js');
const { isolated } = require('./quic.js');

const TRANSIT = '127.0.0.2';
const TARGET = '127.0.0.3';
const tc = (args) => execFileSync('tc', args.split(' '), { encoding: 'utf8' });

function install(t, returnBand = 3) {
  isolated();
  assert.match(tc('qdisc show dev lo'), /^qdisc noqueue 0: root/);
  tc('qdisc add dev lo root handle 1: prio bands 3 priomap 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0');
  t.after(() => tc('qdisc del dev lo root handle 1:'));
  // 30: 只损伤外层 TCP。20: 单独限制目标，或在队头实验中独立控制 ACK。
  tc('qdisc add dev lo parent 1:3 handle 30: netem');
  tc('qdisc add dev lo parent 1:2 handle 20: netem');
  tc(`filter add dev lo parent 1: protocol ip prio 1 u32 match ip dst ${TRANSIT}/32 flowid 1:3`);
  tc(`filter add dev lo parent 1: protocol ip prio 2 u32 match ip src ${TRANSIT}/32 flowid 1:${returnBand}`);
}

async function laboratory(t, helper) {
  isolated();
  const [entry, ...args] = serverArgs(0, ['--host', TRANSIT, '--udp', '1',
    ...(helper ? ['--tun-helper', helper, '--mtu', '1280'] : [])]);
  const child = fork(join(__dirname, '../../core', entry), args, { env: childEnv(), silent: true });
  let logs = '';
  child.stdout.on('data', (data) => { logs = (logs + data).slice(-4096); });
  child.stderr.pipe(process.stderr);
  const exit = once(child, 'exit');
  t.after(async () => {
    if (!t.passed) t.diagnostic(logs);
    if (child.exitCode === null && child.signalCode === null) child.kill();
    await exit;
  });
  const [ready] = await Promise.race([once(child, 'message'), exit]);
  assert.equal(ready?.type, 'listening', logs);
  const config = clientConfig(ready.port, 20000, { server: { host: TRANSIT, port: ready.port } });
  const server = () => resources(child.pid);
  const change = (params, band = 3) => tc(`qdisc change dev lo parent 1:${band} handle ${band}0: netem ${params}`);
  const stats = (band = 3) => {
    const row = JSON.parse(tc('-j -s qdisc show dev lo')).find((q) => q.handle === `${band}0:`);
    return { packets: row.packets, drops: row.drops };
  };
  return { config, server, change, stats };
}

async function echo(t, host) {
  const socket = dgram.createSocket(host === '::1' ? 'udp6' : 'udp4');
  const target = { host };
  const counts = new Map();
  socket.bind(0, host);
  await once(socket, 'listening');
  t.after(() => socket.close());
  target.port = socket.address().port;
  socket.on('message', (data, peer) => {
    const id = data.readUInt32BE();
    counts.set(id, (counts.get(id) ?? 0) + 1);
    socket.send(data, peer.port, peer.address);
  });
  return { target, counts };
}

async function session(t, config, target) {
  const { stream } = await openPacket(config, { kind: 'udp', target });
  t.after(() => stream.destroy());
  const reader = new SocketReader(stream);
  const closed = new Promise((resolve) => stream.once('close', resolve));
  const send = (seq, bytes = 1200) => {
    const frame = randomBytes(2 + bytes);
    frame.writeUInt16BE(bytes);
    frame.writeUInt32BE(seq, 2);
    stream.write(frame);
    return frame;
  };
  const receive = async (frame) => {
    const actual = await reader.read(frame.length);
    assert.equal(actual.readUInt32BE(2), frame.readUInt32BE(2), '回传数据报序号错误');
    assert.ok(actual.equals(frame), '回传数据报载荷损坏');
  };
  return { stream, send, receive, closed };
}

module.exports = { laboratory, install, echo, session, TARGET, tc };
