'use strict';

const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const test = require('node:test');
const { setTimeout: delay } = require('node:timers/promises');
const { openPacket } = require('../../core/src/packet/client.js');
const { until } = require('../../core/test/fixtures/path.js');
const { query, address, response } = require('../dns/messages.js');
const { resources, latency } = require('./performance-stats.js');
const { exercise } = require('./quic.js');
const { laboratory, install, echo, session, TARGET, tc } = require('./weak-lab.js');

test('v7 UDP：双栈并发、目标限制、短暂中断和连续断线恢复', { timeout: 120000 }, async (t) => {
  const { config, server, change, stats } = await laboratory(t);
  const ipv4 = await echo(t, TARGET);
  const ipv6 = await echo(t, '::1');
  const empty = server();
  const open = (id) => session(t, config, id % 2 ? ipv6.target : ipv4.target);
  const streams = await Promise.all([0, 1, 2, 3].map(open));
  const times = [];
  for (let i = 0; i < 100; i++) {
    const start = performance.now();
    await streams[0].receive(streams[0].send(i, 64));
    times.push(performance.now() - start);
  }
  const before = [resources(process.pid), server()];
  const start = performance.now();
  const rounds = 256;
  const batch = 8;
  await Promise.all(streams.map(async (channel, id) => {
    for (let i = 0; i < rounds; i++) {
      const frames = Array.from({ length: batch }, (_, n) => channel.send(100 + (id * rounds + i) * batch + n));
      for (const frame of frames) await channel.receive(frame);
    }
  }));
  const ms = performance.now() - start;
  const roles = [resources(process.pid), server()].map((row, i) => ({ ...row, cpuMs: row.cpuMs - before[i].cpuMs }));
  const bytes = 1200 * streams.length * rounds * batch;
  t.diagnostic(JSON.stringify({ echoUs: latency(times), bytes, elapsedMs: Math.round(ms),
    mbit: Math.round(bytes * 8 / ms / 1000), roles }));

  // prio 本身也会改变 UDP 调度顺序；无损基线不经过实验队列。
  install(t);
  change('loss 100%', 2);
  tc(`filter add dev lo parent 1: protocol ip prio 3 u32 match ip dst ${TARGET}/32 match ip protocol 17 0xff flowid 1:2`);
  const targetDrops = stats(2).drops;
  streams[0].send(10000);
  await streams[1].receive(streams[1].send(10001));
  await until(() => stats(2).drops > targetDrops, '目标 UDP 包没有被丢弃');
  tc('filter del dev lo parent 1: protocol ip prio 3');
  await streams[0].receive(streams[0].send(10002));
  assert.equal(ipv4.counts.has(10000), false, '不得在其他路径重放丢失的数据报');

  change('loss 100%');
  const beforeLoss = stats();
  const queued = [streams[0].send(10003), streams[0].send(10004)];
  await delay(500);
  assert.ok(stats().drops > beforeLoss.drops);
  for (const id of [10003, 10004]) assert.equal(ipv4.counts.has(id), false);
  change('delay 60ms 12ms loss 1% rate 8mbit');
  for (const frame of queued) await streams[0].receive(frame);
  for (const id of [10003, 10004]) assert.equal(ipv4.counts.get(id), 1);
  change('delay 100ms 15ms loss 1% rate 2mbit');
  await Promise.all(streams.map((s, i) => s.receive(s.send(10010 + i))));
  change('delay 0ms loss 0%');
  for (const channel of streams) channel.stream.destroy();
  await Promise.all(streams.map((s) => s.closed));
  await until(() => server().fd === empty.fd, '并发会话结束后出口 fd 未回收');

  for (let cycle = 0; cycle < 3; cycle++) {
    const id = 20000 + cycle * 4;
    const old = await session(t, { ...config, heartbeatTimeoutMs: 1500 }, ipv4.target);
    await old.receive(old.send(id));
    change('loss 100%');
    old.send(id + 1);
    await old.closed;
    assert.ok(old.stream.errored, '持续断网必须结束旧会话并传播错误');
    await assert.rejects(openPacket({ ...config, connectTimeoutMs: 600 }, { kind: 'probe' }), { code: 'ETIMEDOUT' });
    change('loss 0%');
    const fresh = await open(0);
    await fresh.receive(fresh.send(id + 2));
    fresh.stream.destroy();
    await fresh.closed;
    await until(() => server().fd === empty.fd, '恢复后旧出口 UDP 或 TLS 会话未回收', 15000);
    assert.equal(ipv4.counts.get(id + 2), 1);
  }
  for (const { counts } of [ipv4, ipv6]) assert.ok([...counts.values()].every((count) => count === 1));
  t.diagnostic(JSON.stringify({ outer: stats(), target: stats(2), initial: empty, final: server() }));
});

test('v7 队头阻塞：外层 TCP 已收到乱序数据但必须等到缺口修复才交付第二个数据报', { timeout: 15000 }, async (t) => {
  const { config, change, stats } = await laboratory(t);
  const udp = await echo(t, TARGET);
  const channel = await session(t, config, udp.target);
  install(t, 2);
  const queued = () => {
    const [names, values] = readFileSync('/proc/net/netstat', 'utf8').split('\n')
      .filter((line) => line.startsWith('TcpExt:')).map((line) => line.split(/\s+/));
    return Number(values[names.indexOf('TCPOFOQueue')]);
  };
  // 暂缓回程 ACK 以免快速重传在观察乱序队列前修复缺口。
  change('loss 100%', 2);
  change('loss 100%');
  const before = queued();
  const first = channel.send(1);
  await until(() => stats().drops > 0, '首个数据报没有遇到 TCP 丢包');
  change('loss 0%');
  const start = performance.now();
  const second = channel.send(2);
  await until(() => queued() > before, '第二个数据报未进入内核乱序队列');
  assert.equal(udp.counts.size, 0, '缺口未修复时业务目标不应收到后序数据');
  change('loss 0%', 2);
  await channel.receive(first);
  await channel.receive(second);
  assert.deepEqual([...udp.counts], [[1, 1], [2, 1]]);
  t.diagnostic(JSON.stringify({ queued: queued() - before, elapsedMs: Math.round(performance.now() - start) }));
});

test('v7 QUIC 经 UDP 及真实 IP 隧道，双栈 DNS、TCP-over-TCP、延迟抖动与随机丢包', { timeout: 420000 }, async (t) => {
  const helper = process.argv[2];
  assert.ok(helper, '需传入已构建的 twinferry-tun 的绝对路径');
  const { config, server, change, stats } = await laboratory(t, helper);
  const dns = [4, 6].map((version) => {
    const request = query('tunnel.test', version === 4 ? 1 : 28, version);
    return [request.toString('hex'), response(request, [address(version)]).toString('hex')];
  });
  install(t);
  for (const shaped of [false, true]) {
    if (shaped) change('delay 60ms 12ms loss 1% rate 8mbit');
    for (const kind of ['udp', 'ip']) {
      for (const version of [4, 6]) {
        const before = server();
        const result = await exercise(config, kind, version, kind === 'ip' ? dns : []);
        if (kind === 'ip') assert.ok(result.dnsWireBytes);
        await until(() => server().fd === before.fd, 'QUIC 结束后出口 fd 未回收', 15000);
        const after = server();
        t.diagnostic(JSON.stringify({ shaped, ...result,
          server: { ...after, cpuMs: after.cpuMs - before.cpuMs }, outer: stats() }));
      }
    }
  }
});
