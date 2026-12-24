'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const { randomBytes } = require('node:crypto');
const { once } = require('node:events');
const http = require('node:http');
const { setTimeout: delay } = require('node:timers/promises');
const { HOST, MODELS, createPath, listen, open, exchange, roundtrip, post, until } = require('./fixtures/path.js');

const model = process.argv[2];
const seconds = Number(process.argv[3] ?? 1800);
assert.ok(MODELS.includes(model) && Number.isSafeInteger(seconds) && seconds > 0, '用法: node test/soak.js A|B [秒数]');

function snapshot(sample) {
  const { fds, resources, memory } = sample;
  return {
    fds, tcp: resources.TCPSocketWrap ?? 0, timers: resources.Timeout ?? 0,
    heapKiB: Math.round(memory.heapUsed / 1024), buffersKiB: Math.round(memory.arrayBuffers / 1024),
    rssKiB: Math.round(memory.rss / 1024),
  };
}

test(`${model} 独立路径持续传输、连接轮换与故障循环`, { timeout: seconds * 1000 + 60000 }, async (t) => {
  const route = await createPath(model, { heartbeat: 90000, connect: 15000, idle: 300000 });
  t.after(() => {
    if (!t.passed) t.diagnostic(route.client.output() + route.exit.output());
  });
  t.after(() => route.close());
  const echo = await listen((socket) => socket.pipe(socket));
  t.after(() => echo.close());
  const origin = http.createServer((request, response) => request.pipe(response));
  origin.listen(0, HOST);
  await once(origin, 'listening');
  t.after(() => { origin.closeAllConnections(); origin.close(); });
  const start = performance.now();
  const elapsed = () => Math.round((performance.now() - start) / 1000);
  const counters = { success: 0, failures: 0, cycles: 0, exchanges: 0, bytes: 0 };

  async function sample(phase, kept) {
    await until(() => echo.sockets.size === kept && route.hops.every((h) => h.sockets.size === kept * 2),
      '转发或目标连接没有回到稳定数量');
    // 父进程和两个角色分别接收自己的 close 事件，回收完成后再取内存样本。
    const deadline = performance.now() + 5000;
    let client;
    let exit;
    for (;;) {
      [client, exit] = await Promise.all([route.client.sample(), route.exit.sample()]);
      if ([client, exit].every((v) => (v.resources.TCPSocketWrap ?? 0) === kept * 2)) break;
      assert.ok(performance.now() < deadline, JSON.stringify({ client, exit }));
      await delay(50);
    }
    assert.equal(client.resolutions, 0);
    const values = [snapshot(client), snapshot(exit)];
    console.log(JSON.stringify({ model, phase, seconds: elapsed(), ...counters, client: values[0], exit: values[1] }));
    return values;
  }

  async function check(phase, kept, baseline) {
    const values = await sample(phase, kept);
    for (const [i, role] of values.entries()) {
      // 只比较相同工作集的系统资源，堆和 RSS 留给多次采样判断。
      assert.equal(role.fds, baseline[i].fds);
      assert.equal(role.tcp, baseline[i].tcp);
      assert.equal(role.timers, baseline[i].timers);
    }
  }

  async function batch() {
    await Promise.all(['SOCKS5', 'CONNECT', 'HTTP'].map(async (method) => {
      const bytes = randomBytes(16384);
      if (method === 'HTTP') {
        const response = await post(route.proxy, origin.address().port, bytes);
        assert.equal(response.status, 200);
        assert.deepEqual(response.data, bytes);
      } else {
        await roundtrip(route.proxy, echo.port, bytes, method);
      }
      counters.bytes += bytes.length;
      counters.success++;
    }));
  }

  for (let i = 0; i < 5; i++) await batch();
  const empty = await sample('warm', 0);
  const active = await open(route.proxy, echo.port);
  t.after(() => active.socket.destroy());
  const idle = await open(route.proxy, echo.port, 'CONNECT');
  t.after(() => idle.socket.destroy());
  const held = await sample('open', 2);
  const transferStart = performance.now();
  const transferEnd = transferStart + seconds * 700;
  const end = transferStart + seconds * 1000;
  let next = transferStart + 60000;
  do {
    const tick = performance.now();
    const block = randomBytes(128 * 1024);
    await Promise.all([exchange(active, block), batch()]);
    counters.exchanges++;
    counters.bytes += block.length;
    if (performance.now() >= next) {
      await check('stream', 2, held);
      next += 60000;
    }
    await delay(Math.max(0, tick + 800 - performance.now()));
  } while (performance.now() < transferEnd);
  for (const app of [active, idle]) {
    const payload = randomBytes(512);
    await exchange(app, payload);
    counters.bytes += payload.length;
    app.socket.end();
    assert.equal(await app.closed, false);
    assert.equal(app.reader.length, 0);
    counters.success++;
  }
  await check('idle-reuse', 0, empty);

  next = performance.now() + 60000;
  do {
    const tick = performance.now();
    const broken = await open(route.proxy, echo.port);
    const hop = counters.cycles % route.hops.length;
    try {
      await route.hops[hop].close();
      await broken.closed;
      assert.equal(broken.reader.error?.code, 'ECONNRESET');
    } finally {
      broken.socket.destroy();
    }
    counters.failures++;
    for (let i = 0; i < 3; i++) {
      const result = await post(route.proxy, origin.address().port, Buffer.from('offline'));
      assert.equal(result.status, 502);
      assert.equal(result.data.length, 0);
      counters.failures++;
    }
    await route.restore(hop);
    await batch();
    counters.cycles++;
    if (performance.now() >= next) {
      await check('recovery', 0, empty);
      next += 60000;
    }
    await delay(Math.max(0, tick + 1000 - performance.now()));
  } while (performance.now() < end);
  await batch();
  await check('final', 0, empty);
  assert.ok((await route.exit.sample()).resolutions > 0);
});
