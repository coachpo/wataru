'use strict';

const assert = require('node:assert/strict');
const { mkdtempSync, rmSync, writeFileSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const test = require('node:test');
const { createGroups } = require('../../networking/local-tun/groups.js');
const { createDecider } = require('../../networking/local-tun/policy.js');

const entries = [{ id: 'a', port: 32001 }, { id: 'b', port: 32002 }, { id: 'c', port: 32003 }];
const pair = { id: 'pair', mode: 'fallback', members: ['a', 'b'] };
const group = 'group:pair';

function lab(mode, members = pair.members) {
  let time = 0;
  const { candidates, report } = createGroups({ entries, groups: [{ ...pair, mode, members }] }, { now: () => time });
  return {
    next: (options) => candidates(group, options),
    advance(ms) { time += ms; },
    fail: (entry, id) => report(entry, { ok: false, id }),
    pass: (entry, latencyMs, id) => report(entry, { ok: true, latencyMs, id }),
  };
}

test('策略组不嵌套、不允许直连成员或重复成员，禁用组可保留离线入口但不能选用', () => {
  for (const members of [[], ['a', 'a'], ['a', 'direct'], ['a', 'reject'], ['group:pair', 'b']]) {
    assert.throws(() => createGroups({ entries, groups: [{ ...pair, members }] }));
  }
  assert.throws(() => createGroups({ entries, groups: [pair, pair] }));
  assert.throws(() => createGroups({ entries, groups: [{ ...pair, mode: 'unknown' }] }));
  const disabled = { ...pair, id: 'off', enabled: false, members: ['missing'] };
  const unused = { ...pair, id: 'unused', members: ['unselected'] };
  const chooser = createGroups({ entries, groups: [{ ...pair, members: ['missing', 'b'] }, disabled, unused] });
  assert.equal(chooser.validate(group), true);
  assert.deepEqual(chooser.candidates(group), ['b']);
  assert.deepEqual(chooser.candidates('direct'), ['direct']);
  for (const target of ['group:off', 'missing', 'group:unknown', 'group:unused']) {
    assert.throws(() => chooser.validate(target));
    assert.deepEqual(chooser.candidates(target), []);
  }
});

test('优先转移按入口健康退避，重复故障和迟到结果不会覆盖更新的观测', () => {
  const x = lab('fallback');
  const first = x.next();
  x.fail('a', 1);
  x.fail('a', 2);
  assert.deepEqual(first, ['a', 'b']); // 已发出的选择不被后续反馈重写。
  assert.deepEqual(x.next(), ['b']);
  x.advance(1000);
  assert.deepEqual(x.next(), ['a', 'b']);
  x.fail('a', 4);
  x.pass('a', 30, 3);
  x.advance(1500);
  assert.deepEqual(x.next(), ['b']);
  x.advance(500);
  assert.deepEqual(x.next(), ['a', 'b']);
  x.pass('a', 150, 6);
  x.pass('b', 1, 7);
  x.fail('a', 5);
  assert.deepEqual(x.next(), ['a', 'b']);
});

test('负载均衡只对新连接轮转，预览不占槽，跳过故障入口，恢复后重新分配', () => {
  const x = lab('balance', ['b', 'c', 'a']);
  assert.deepEqual(x.next({ preview: true }), ['b', 'c', 'a']);
  assert.deepEqual(x.next(), ['b', 'c', 'a']);
  x.fail('c');
  assert.deepEqual(x.next(), ['a', 'b']);
  assert.deepEqual(x.next(), ['b', 'a']);
  x.advance(1000);
  assert.deepEqual(x.next(), ['c', 'a', 'b']);
  const batch = Array.from({ length: 60 }, () => x.next()[0]);
  for (const id of pair.members.concat('c')) assert.equal(batch.filter((first) => first === id).length, 20);
});

test('端口撤销在候选排序前生效，只轮转当前可用成员，固定目标不得转用另一入口', () => {
  const active = new Set(['b', 'c']);
  const x = createGroups({ entries, groups: [{ ...pair, mode: 'balance', members: ['a', 'b', 'c'] }] });
  assert.deepEqual(x.candidates('a', { active }), []);
  const previous = x.candidates(group, { active });
  assert.deepEqual(previous, ['b', 'c']);
  assert.deepEqual(x.candidates(group, { active }), ['c', 'b']);
  assert.deepEqual(x.candidates(group, { active }), ['b', 'c']);
  active.clear();
  assert.deepEqual(x.candidates(group, { active }), []);
  assert.deepEqual(previous, ['b', 'c']);
  assert.deepEqual(x.candidates('direct', { active }), ['direct']);
});

test('自动选择分散首次采样，压制抖动与孤立慢样本，主动用后续新连接复验旧样本', () => {
  const x = lab('auto');
  assert.deepEqual(x.next({ preview: true }), ['a', 'b']);
  assert.deepEqual(x.next(), ['a', 'b']);
  assert.deepEqual(x.next(), ['b', 'a']);
  x.pass('a', 120);
  x.pass('b', 40);
  assert.equal(x.next()[0], 'b');
  x.pass('b', 41);
  x.pass('b', 1400);
  assert.equal(x.next()[0], 'b');
  x.pass('a', 39);
  x.pass('a', 39);
  assert.equal(x.next()[0], 'b');
  x.advance(25_000);
  x.pass('b', 42);
  x.advance(5_001);
  assert.equal(x.next({ preview: true })[0], 'a');
  assert.equal(x.next()[0], 'a');
  assert.equal(x.next()[0], 'b');
  x.pass('a', 12);
  x.pass('a', 14);
  x.pass('a', 13);
  assert.equal(x.next()[0], 'a');
  x.fail('a');
  assert.deepEqual(x.next(), ['b']);
});

test('代理组耗尽时拒绝，指定入口不被改写；共享入口故障不混用各组轮转位置', () => {
  const groups = [
    { ...pair, mode: 'balance' },
    { ...pair, id: 'other', mode: 'balance' },
    { ...pair, id: 'speed', mode: 'auto' },
    { ...pair, id: 'ordered' },
  ];
  const x = createGroups({ entries, groups }, { now: () => 10 });
  assert.equal(x.candidates(group)[0], 'a');
  assert.equal(x.candidates('group:other')[0], 'a');
  x.report('a', { ok: false });
  assert.deepEqual(x.candidates('a'), ['a']);
  for (const { id } of groups) assert.deepEqual(x.candidates('group:' + id), ['b']);
  x.report('b', { ok: false });
  for (const { id } of groups) assert.deepEqual(x.candidates('group:' + id), []);
  assert.deepEqual(x.candidates('c'), ['c']);
});

test('自动组只采纳本次请求的合法回执，替换端口后按稳定入口标识重选', async (t) => {
  const config = { entries, groups: [{ ...pair, mode: 'auto' }], defaultEntry: group, networks: ['203.0.113.8/32'] };
  const request = (id) => ({ type: 'tcp', id, ip: '203.0.113.8', port: 443 });
  const result = (id, port, latencyMs) => ({
    type: 'result', id, port, success: true, latencyMs,
  });
  const [a, b] = entries.map((entry) => entry.port);
  assert.throws(() => createDecider({ ...config, entries: [entries[0], { id: 'b', port: a }] }));
  const old = createDecider(config, { now: () => 0 });
  t.after(() => old.close());
  assert.deepEqual(await old.dispatch(request(1)), {
    id: 1, action: 'proxy', port: a, alternatives: [b], target: '203.0.113.8',
  });
  await old.dispatch(result(1, b, 1000)); // 未尝试的备用入口。
  await old.dispatch(result(1, a, 120));
  await old.dispatch(result(1, a, 1)); // 已完成请求的重复回执。
  const second = await old.dispatch(request(2));
  assert.equal(second.port, b);
  assert.deepEqual(second.alternatives, [a]);
  await old.dispatch(result(2, b, 72));
  assert.equal((await old.dispatch(request(3))).port, b);

  const current = createDecider({ ...config, entries: [{ id: 'a', port: b }, { id: 'b', port: a }] });
  t.after(() => current.close());
  await current.dispatch(result(3, b, 2000)); // 上次启动中的回执，即便端口被新入口复用也无效。
  assert.equal((await current.dispatch(request(1))).port, b);
});

function measured(t, groups, options = {}) {
  const dir = mkdtempSync(join(tmpdir(), 'wataru-group-'));
  t.after(() => rmSync(dir, { recursive: true }));
  const healthPath = join(dir, 'health.json');
  let time = 0;
  const clock = { now: () => time, wallClock: () => 1_800_000_000_000 + time };
  const health = { intervalSeconds: 30, timeoutSeconds: 5, toleranceMs: 20, holdSeconds: 10, ...options };
  const config = { entries, groups, healthPath, health };
  return {
    config, clock, ...createGroups(config, clock),
    advance(ms) { time += ms; },
    publish(seq, ...samples) {
      writeFileSync(healthPath, JSON.stringify(samples.map(([id, latencyMs, available = true]) =>
        ({ id, seq, checkedAtMs: clock.wallClock(), ok: latencyMs != null, latencyMs, available }))));
    },
  };
}

test('URL-Test 依据真实探测而非业务采样，遵守容差与保持期；不可用时不等待保持期结束', (t) => {
  const x = measured(t, [{ ...pair, mode: 'auto' }]);
  assert.deepEqual(x.candidates(group), []); // 启用探测但还没有结果。
  x.publish(1, ['a', 130], ['b', 60]);
  assert.deepEqual(x.candidates(group), ['b', 'a']);
  x.report('a', { id: 1, ok: true, latencyMs: 1 });
  x.report('b', { id: 2, ok: true, latencyMs: 999 });
  x.advance(4_000);
  x.publish(2, ['a', 10], ['b', 90]);
  assert.equal(x.candidates(group)[0], 'b');
  x.advance(6_000);
  x.publish(3, ['a', 70], ['b', 90]);
  assert.equal(x.candidates(group)[0], 'b');
  x.publish(4, ['a', 69], ['b', 90]);
  assert.equal(x.candidates(group)[0], 'a');
  x.advance(1_000);
  x.publish(5, ['a', null], ['b', 90]); // 尚未达到连续失败阈值。
  for (let i = 0; i < 10; i++) assert.equal(x.candidates(group)[0], 'a');
  x.publish(6, ['a', null, false], ['b', 90]);
  assert.deepEqual(x.candidates(group), ['b']);
  x.publish(7, ['a', 30, false], ['b', 90]); // 恢复中，还未达到连续成功阈值。
  assert.deepEqual(x.candidates(group), ['b']);
  x.publish(8, ['a', 30], ['b', 90]);
  assert.deepEqual(x.candidates(group), ['b', 'a']);
  x.advance(10_000);
  assert.deepEqual(x.candidates(group), ['a', 'b']);
});

test('主入口恢复可回切或保持备用；稳定组只在失效时切换，均衡组只分配给可用入口', (t) => {
  const x = measured(t, [
    pair,
    { ...pair, id: 'session', mode: 'stable' },
    { ...pair, id: 'rotate', mode: 'balance' },
  ], { preferPrimary: true });
  const keepBackup = createGroups({ ...x.config, health: { ...x.config.health, preferPrimary: false } }, x.clock);
  const choices = [group, 'group:session', 'group:rotate'];
  x.publish(1, ['a', 20], ['b', 200]);
  assert.equal(keepBackup.candidates(group)[0], 'a');
  for (const id of choices) assert.equal(x.candidates(id)[0], 'a');
  x.publish(2, ['a', 2000], ['b', 5]);
  assert.equal(x.candidates('group:session')[0], 'a');
  x.publish(3, ['a', null, false], ['b', 5]);
  assert.deepEqual(keepBackup.candidates(group), ['b']);
  for (const id of choices) assert.deepEqual(x.candidates(id), ['b']);
  x.publish(4, ['a', 15], ['b', 2000]);
  assert.equal(keepBackup.candidates(group)[0], 'b');
  assert.equal(x.candidates(group)[0], 'a');
  assert.equal(x.candidates('group:session')[0], 'b');
  assert.equal(x.candidates('group:rotate')[0], 'a');
  x.publish(5, ['a', null, false], ['b', null, false]);
  for (const id of choices) assert.deepEqual(x.candidates(id), []);
  assert.deepEqual(x.candidates('a'), ['a']);
  assert.deepEqual(x.candidates('reject'), []);
});

test('探测文件陈旧、缺失、回滚或不可读均不会把代理组降为直连或重新信任本地端口', (t) => {
  const x = measured(t, [pair]);
  x.publish(4, ['a', 50], ['b', 70, false]);
  assert.deepEqual(x.candidates(group), ['a']);
  x.publish(3, ['a', 20], ['b', 10]);
  assert.deepEqual(x.candidates(group), []);
  x.publish(5, ['b', 10]);
  assert.deepEqual(x.candidates(group), ['b']);
  x.advance(40_000); // 相邻两轮中较慢成员都用满 5 秒，不能误删先完成的结果。
  assert.deepEqual(x.candidates(group), ['b']);
  x.advance(3_001);
  assert.deepEqual(x.candidates(group), []);
  x.publish(5, ['b', 10]); // 不能重复使用同序号快照延长有效期。
  assert.deepEqual(x.candidates(group), []);
  x.publish(6, ['a', 20]);
  assert.deepEqual(x.candidates(group), ['a']);
  writeFileSync(x.config.healthPath, 'invalid');
  assert.deepEqual(x.candidates(group), []);
});

test('主动测量不替代入口归属检查，旧探测不能覆盖刚发生的监听故障', (t) => {
  const x = measured(t, [pair]);
  x.publish(1, ['a', 50], ['b', 60]);
  const active = new Set(['b']);
  assert.deepEqual(x.candidates(group, { active }), ['b']);
  active.add('a');
  assert.deepEqual(x.candidates(group, { active }), ['a', 'b']);
  x.advance(10);
  x.report('a', { id: 1, ok: false });
  assert.deepEqual(x.candidates(group, { active }), ['b']);
  x.advance(10);
  x.publish(2, ['a', 50], ['b', 60]);
  assert.deepEqual(x.candidates(group, { active }), ['a', 'b']);
});

test('稳定组记录实际交接的备用入口；重启新会话不沿用旧入口或冷却历史', async (t) => {
  const x = measured(t, [{ ...pair, mode: 'stable' }]);
  x.publish(1, ['a', 5], ['b', 120]);
  const config = { ...x.config, defaultEntry: group, networks: ['203.0.113.8/32'] };
  const current = createDecider(config, x.clock);
  t.after(() => current.close());
  const request = (id) => ({ type: 'tcp', id, ip: '203.0.113.8', port: 443 });
  const [a, b] = entries.map((entry) => entry.port);
  assert.equal((await current.dispatch(request(1))).port, a);
  await current.dispatch({ id: 1, type: 'result', port: a, success: false, unavailable: true, latencyMs: 0 });
  await current.dispatch({ id: 1, type: 'result', port: b, success: true, latencyMs: 120 });
  x.advance(10_000);
  x.publish(2, ['a', 1], ['b', 2000]);
  assert.equal((await current.dispatch(request(2))).port, b);
  const next = createDecider(config, x.clock);
  t.after(() => next.close());
  assert.equal((await next.dispatch(request(1))).port, a);
});
