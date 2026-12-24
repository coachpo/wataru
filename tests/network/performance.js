'use strict';

// 只从指定的内核副本加载现有 TLS 及出口 DNS 测试夹具，旧版本无需改动源码。
const assert = require('node:assert/strict');
const { randomBytes } = require('node:crypto');
const { join } = require('node:path');
const test = require('node:test');
const { setTimeout: delay } = require('node:timers/promises');
const { latency, resources } = require('./performance-stats.js');

process.chdir(process.argv[2] ?? 'core');
const { createPath, exchange, listen, open, roundtrip } = require(join(process.cwd(), 'test/fixtures/path.js'));
const policy = process.argv[3] === 'policy';

for (const model of ['A', 'B']) {
  test(`v6 模型 ${model}：独立建链、持久连接和并发回传`, { timeout: 120000 }, async (t) => {
    const route = await createPath(model, { heartbeat: 90000, connect: 15000, idle: 300000 });
    t.after(() => route.close());
    if (policy) {
      await route.client.stop();
      await route.startClient(['--policy-file', join(__dirname, 'performance-policy.json')]);
    }
    const echo = await listen((socket) => socket.pipe(socket));
    t.after(() => echo.close());
    const sample = () => [route.client, route.exit].map((role) => resources(role.child.pid));
    const idle = async () => {
      // 转发器关闭和两个角色释放 TLS 资源是不同进程的事件。等三个位置都无活动流，
      // 再以相同的 GC 和 FD 采样口径比较；周期性健康探测仍必须在期限内结束。
      const deadline = performance.now() + 5000;
      for (;;) {
        await route.drained();
        const states = await Promise.all([route.client.sample(), route.exit.sample()]);
        if (!echo.sockets.size && states.every((s) => !s.resources.TCPSocketWrap)) {
          return sample().map((row, i) => ({ ...row, heapKiB: Math.round(states[i].memory.heapUsed / 1024) }));
        }
        assert.ok(performance.now() < deadline, JSON.stringify(states));
        await delay(10);
      }
    };
    const small = randomBytes(64);
    for (let i = 0; i < 10; i++) await roundtrip(route.proxy, echo.port, small);
    const before = await idle();
    const connect = [];
    for (let i = 0; i < 50; i++) {
      const start = performance.now();
      const app = await open(route.proxy, echo.port);
      connect.push(performance.now() - start);
      await exchange(app, small);
      app.socket.end();
      assert.equal(await app.closed, false);
    }

    const streams = await Promise.all(['SOCKS5', 'CONNECT', 'SOCKS5', 'CONNECT']
      .map((protocol) => open(route.proxy, echo.port, protocol)));
    t.after(() => streams.forEach((s) => s.socket.destroy()));
    const echoTimes = [];
    for (let i = 0; i < 100; i++) {
      const start = performance.now();
      await exchange(streams[0], small);
      echoTimes.push(performance.now() - start);
    }
    // 每条流独立随机正文且每轮带序号。只计已完成字节对比的单向应用载荷。
    const blocks = streams.map(() => randomBytes(128 * 1024));
    const iterations = 256;
    const bytes = blocks.length * iterations * blocks[0].length;
    const samples = [];
    for (let run = 0; run < 3; run++) {
      const startStats = sample();
      const start = performance.now();
      await Promise.all(streams.map(async (app, index) => {
        const block = blocks[index];
        for (let i = 0; i < iterations; i++) {
          block.writeUInt32BE(run * iterations + i);
          await exchange(app, block);
        }
      }));
      const tookMs = performance.now() - start;
      const roles = sample().map((row, i) => ({ ...row, cpuMs: row.cpuMs - startStats[i].cpuMs }));
      samples.push({ bytes, elapsedMs: Math.round(tookMs), mbit: Math.round(bytes * 8 / tookMs / 1000), roles });
    }
    for (const app of streams) {
      app.socket.end();
      assert.equal(await app.closed, false);
      assert.equal(app.reader.length, 0);
    }
    const after = await idle();
    assert.deepEqual(after.map((v) => v.fd), before.map((v) => v.fd));
    assert.equal((await route.client.sample()).resolutions, 0);
    assert.ok((await route.exit.sample()).resolutions > 0);
    console.log(JSON.stringify({ node: process.version, model, policy, connectUs: latency(connect),
      echoUs: latency(echoTimes), before, samples, after }));
  });
}
