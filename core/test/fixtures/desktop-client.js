'use strict';

const assert = require('node:assert/strict');
const { fork } = require('node:child_process');
const { on, once } = require('node:events');
const { clientArgs, childEnv } = require('./tls.js');

/** 用监管者同样的 IPC 接口观测真实入口进程，按收到的先后顺序读取。 */
async function startDesktopClient(t, remotePort, env = {}, options = []) {
  const [entry, ...args] = clientArgs(remotePort, 0, options);
  const client = fork(entry, args, {
    silent: true, env: childEnv({ SIMPLE_TUNNEL_DESKTOP: '1', SIMPLE_TUNNEL_SUPERVISED: '1', ...env }),
  });
  client.stdout.resume();
  client.stderr.pipe(process.stderr, { end: false });
  const exited = once(client, 'exit');
  t.after(async () => {
    if (client.connected) client.disconnect();
    await exited;
  });
  const messages = on(client, 'message', { close: ['exit'] });
  const events = [];
  const progress = [];
  async function receive(type, matches = () => true) {
    for (;;) {
      const { value, done } = await messages.next();
      assert.equal(done, false, '客户端提前退出');
      const [packet] = value;
      if (packet.type === 'event' || packet.type === 'probeProgress') events.push(packet.event);
      if (packet.type === 'probeProgress') progress.push(packet.data);
      if (packet.type === type && matches(packet)) return packet;
    }
  }
  let requests = 0;
  async function sample() {
    const id = String(++requests);
    client.send({ type: 'sample', id });
    const response = await receive('metrics');
    assert.equal(response.id, id);
    return response.metrics;
  }
  const { port } = await receive('listening');
  assert.ok(port > 0);
  return { client, receive, events, progress, port, sample };
}

module.exports = { startDesktopClient };
