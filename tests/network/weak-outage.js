'use strict';

const assert = require('node:assert/strict');
const { finished } = require('node:stream/promises');
const test = require('node:test');
const { openRemote } = require('../../core/src/client/open-tunnel.js');
const { openPacket } = require('../../core/src/packet/client.js');
const { listen, until } = require('../../core/test/fixtures/path.js');
const { exercise, isolated, tunReleased } = require('./quic.js');
const { laboratory, install, echo, session, TARGET } = require('./weak-lab.js');

test('持续断网：默认存活期限过后 TCP、UDP、TUN 释放，恢复后只用全新会话', { timeout: 210000 }, async (t) => {
  const { config, server, change, stats } = await laboratory(t, process.argv[2]);
  const tcp = await listen((socket) => socket.pipe(socket));
  t.after(() => tcp.close());
  const udp = await echo(t, TARGET);
  const baseline = server();
  install(t);

  const connection = async () => {
    const stream = await openRemote(config, { host: '127.0.0.1', port: tcp.port }, t.signal);
    t.after(() => stream.destroy());
    const block = Buffer.from('TCP');
    stream.write(block);
    assert.deepEqual(await stream.readExactly(block.length), block);
    return stream;
  };
  const before = await connection();
  const old = await session(t, config, udp.target);
  await old.receive(old.send(1));
  const ip = await openPacket(config, { kind: 'ip', mtu: 1280 });
  t.after(() => ip.stream.destroy());
  const started = performance.now();
  change('loss 100%');
  const failures = await Promise.all([before, old.stream, ip.stream].map(async (stream) => {
    const closed = new Promise((resolve) => stream.once('close', resolve));
    await closed;
    assert.equal(stream.errored?.code, 'ETIMEDOUT');
    return Math.round(performance.now() - started);
  }));
  await until(() => !tcp.sockets.size && server().fd === baseline.fd && tunReleased(),
    '持续断网后出口仍有未回收的连接、文件描述符或 TUN 接口');
  isolated();
  await assert.rejects(openPacket({ ...config, connectTimeoutMs: 2000 }, { kind: 'probe' }), { code: 'ETIMEDOUT' });
  assert.ok(stats().drops > 0);
  t.diagnostic(JSON.stringify({ closeMs: failures, outer: stats(), before: baseline, after: server() }));

  change('loss 0%');
  const fresh = await connection();
  fresh.resume();
  fresh.end();
  await finished(fresh, { cleanup: true });
  const next = await session(t, config, udp.target);
  await next.receive(next.send(2));
  next.stream.end();
  await finished(next.stream, { cleanup: true });
  assert.deepEqual([...udp.counts], [[1, 1], [2, 1]]);
  t.diagnostic(JSON.stringify(await exercise(config, 'ip', 6)));
  await until(() => server().fd === baseline.fd, '恢复后新会话未释放');
});
