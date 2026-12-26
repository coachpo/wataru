'use strict';

const assert = require('node:assert/strict');
const { finished } = require('node:stream/promises');
const test = require('node:test');
const { setTimeout: delay } = require('node:timers/promises');
const { openPacket } = require('../../core/src/packet/client.js');
const { until } = require('../../core/test/fixtures/path.js');
const { latency, resources } = require('./performance-stats.js');
const { laboratory, echo, session, TARGET } = require('./weak-lab.js');

const seconds = Number(process.argv[2] ?? 1800);
assert.ok(Number.isSafeInteger(seconds) && seconds > 0, '用法: bin/test-network soak-udp [秒数]');

test('数据报隧道 双栈 UDP 长连接与交替能力探测', { timeout: seconds * 1000 + 30000 }, async (t) => {
  const { config, server } = await laboratory(t);
  const targets = await Promise.all([echo(t, TARGET), echo(t, '::1')]);
  const baseline = server();
  const channels = await Promise.all(targets.map(({ target }) => session(t, config, target)));
  const start = performance.now();
  const current = () => ({ client: resources(process.pid), server: server() });
  const active = current();
  const sample = (phase) => {
    const snapshot = current();
    const seconds = Math.round((performance.now() - start) / 1000);
    const echoUs = times.length ? latency(times) : undefined;
    console.log(JSON.stringify({ phase, seconds, rounds, probes, echoUs, ...snapshot }));
    return snapshot;
  };
  let probes = 0;
  let rounds = 0;
  let next = start + 60000;
  const times = [];
  do {
    const tick = performance.now();
    await Promise.all(channels.map(async (channel, i) => {
      await channel.receive(channel.send(rounds * channels.length + i));
      times.push(performance.now() - tick);
    }));
    for (const { counts } of targets) {
      assert.deepEqual([...counts.values()], [1]);
      counts.clear();
    }
    if (rounds++ % 10 === 0) {
      const { capabilities } = await openPacket(config, { kind: 'probe' });
      assert.equal(capabilities.udp, true);
      probes++;
    }
    if (performance.now() >= next) {
      await until(() => server().fd === active.server.fd, '临时探测未回收');
      const row = sample('active');
      assert.equal(row.client.fd, active.client.fd);
      times.length = 0;
      next += 60000;
    }
    await delay(Math.max(0, tick + 500 - performance.now()));
  } while (performance.now() < start + seconds * 1000);
  await Promise.all(channels.map(async ({ stream }) => {
    stream.end();
    await finished(stream, { cleanup: true });
  }));
  await until(() => server().fd === baseline.fd, 'UDP 会话结束后 fd 未回收');
  const final = sample('final');
  assert.equal(final.client.fd, active.client.fd - channels.length);
});
