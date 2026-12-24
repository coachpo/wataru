'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const dns = require('node:dns');
const { setImmediate } = require('node:timers/promises');
const { createDNS } = require('../../networking/dns');
const { resolver, query, rr, address, response } = require('./messages.js');

const proxy = () => ({ action: 'proxy' });

function fixture(t, makeResponse) {
  let now = 0;
  t.mock.method(performance, 'now', () => now);
  const exchange = t.mock.fn(makeResponse);
  const { answer, invalidate } = createDNS({ decide: proxy, exchange });
  return {
    ask: (id) => answer(query('target.test', 1, id), resolver),
    calls: () => exchange.mock.callCount(),
    advance: (ms) => { now += ms; },
    invalidate,
  };
}

test('缓存仅改写事务 ID 并递减各条记录 TTL；首个到期的记录使整包失效', async (t) => {
  const { ask, calls, advance, invalidate } = fixture(t, (packet) => response(packet, [address(4, 1, 12), address(4, 2, 8)]));
  const first = await ask(1);
  first.fill(0);
  advance(7999);
  const second = await ask(2);
  assert.deepEqual(second, response(query('target.test', 1, 2), [address(4, 1, 5), address(4, 2, 1)]));
  assert.equal(calls(), 1);
  advance(1);
  await ask(3);
  assert.equal(calls(), 2);
  invalidate();
  await ask(4);
  assert.equal(calls(), 3);
});

for (const flags of [0x8183, 0x8180]) {
  test((flags === 0x8183 ? 'NXDOMAIN' : 'NODATA') + ' 负缓存遵守 SOA TTL 和 MINIMUM 的较小者', async (t) => {
    const data = Buffer.alloc(24);
    data.writeUInt32BE(0xc00cc00c); // MNAME / RNAME 使用压缩指针。
    data.writeUInt32BE(3, 20);
    const { ask, calls, advance } = fixture(t, (packet) => response(packet, [], [rr(6, data, 9)], flags));
    await ask(1);
    advance(2000);
    assert.deepEqual(await ask(2), response(query('target.test', 1, 2), [], [rr(6, data, 1)], flags));
    assert.equal(calls(), 1);
    advance(1000);
    await ask(3);
    assert.equal(calls(), 2);
  });
}

test('SERVFAIL 只缓存 1 秒，恢复后重新提交', async (t) => {
  const { ask, calls, advance } = fixture(t, (packet) => response(packet, [], [], 0x8182));
  await ask(1);
  advance(999);
  assert.deepEqual(await ask(2), response(query('target.test', 1, 2), [], [], 0x8182));
  assert.equal(calls(), 1);
  advance(1);
  await ask(3);
  assert.equal(calls(), 2);
});

test('截断、无 SOA 的否定应答、TTL 零或高位非零、EDNS 均不复用', async (t) => {
  const plain = query();
  const opt = Buffer.from('00002904d0000080000000', 'hex');
  const edns = Buffer.concat([plain, opt]);
  edns.writeUInt16BE(1, 10);
  const withOPT = Buffer.concat([response(plain), opt]);
  withOPT.writeUInt16BE(1, 10);
  for (const reply of [
    response(plain, [], [], 0x8380), response(plain, [], [], 0x8183), response(plain, []),
    response(plain, [address(4, 1, 0)]), response(plain, [address(4, 1, 0x80000001)]), withOPT,
  ]) {
    const exchange = t.mock.fn(() => reply);
    const { answer } = createDNS({ decide: proxy, exchange });
    const packet = reply === withOPT ? edns : plain;
    assert.deepEqual(await answer(packet, resolver), reply);
    assert.deepEqual(await answer(packet, resolver), reply);
    assert.equal(exchange.mock.callCount(), 2);
  }
});

test('TCP 上游的大应答按原 UDP 容量返回 TC；EDNS 保留 OPT，TCP 重查得到完整记录', async () => {
  const plain = query();
  const opt = Buffer.from('00002904d0000080000000', 'hex');
  function withOPT(packet) {
    const edns = Buffer.concat([packet, opt]);
    edns.writeUInt16BE(1, 10);
    return edns;
  }
  const middle = response(plain, Array(40).fill(address()));
  const large = response(plain, Array(80).fill(address()));
  let upstream = middle;
  const { answer } = createDNS({ decide: proxy, exchange: () => upstream });
  assert.deepEqual(await answer(plain, resolver), response(plain, [], [], 0x8380));
  assert.deepEqual(await answer(plain, { ...resolver, protocol: 'tcp' }), middle);
  upstream = withOPT(middle);
  assert.deepEqual(await answer(withOPT(plain), resolver), upstream);
  upstream = withOPT(large);
  assert.deepEqual(await answer(withOPT(plain), resolver), withOPT(response(plain, [], [], 0x8380)));
  assert.deepEqual(await answer(withOPT(plain), { ...resolver, protocol: 'tcp' }), upstream);
});

test('不同应用、解析器、协议、规则和线路不共享缓存；每次先查策略', async (t) => {
  const decision = { action: 'proxy', endpointID: 'A', routeID: 'UU', ruleID: '1' };
  const exchange = t.mock.fn((packet) => response(packet));
  const { answer } = createDNS({ decide: () => decision, exchange });
  const ask = (extra) => answer(query(), { ...resolver, ...extra });
  await ask();
  await ask({ app: 'org.example.app' });
  await ask({ host: '192.0.2.2' });
  await ask({ protocol: 'tcp' });
  decision.routeID = 'CF';
  await ask();
  decision.endpointID = 'B';
  await ask();
  decision.ruleID = '2';
  await ask();
  decision.action = 'direct';
  await ask();
  await ask();
  assert.equal(exchange.mock.callCount(), 8);
});

test('PTR 只从完整反向问题提取 IP，保留原域名；根域和服务记录可交策略判断', async () => {
  const cases = [
    ['10.0.0.127.in-addr.arpa', '127.0.0.10'],
    ['1.' + '0.'.repeat(31) + 'ip6.arpa', '::1'],
    ['999.0.0.127.in-addr.arpa', undefined], ['1.0.ip6.arpa', undefined], ['.', undefined],
    ['_HTTP._tcp.Local', undefined],
  ];
  const seen = [];
  const { answer } = createDNS({
    decide({ host, ip }) { seen.push([host, ip]); return proxy(); },
    exchange: (packet) => response(packet, []),
  });
  for (const [host] of cases) await answer(query(host, 12), resolver);
  assert.deepEqual(seen, cases.map(([host, ip]) => [host.toLowerCase(), ip]));
});

test('拒绝截断、多问题、含糊标签和非法指针，不能先解析或拨号', async (t) => {
  const exchange = t.mock.fn();
  const decide = t.mock.fn(proxy);
  const { answer } = createDNS({ decide, exchange });
  const valid = query();
  const multi = Buffer.from(valid);
  multi.writeUInt16BE(2, 4);
  const pointer = Buffer.from(valid);
  pointer.writeUInt16BE(0xc00c, 12);
  const dotted = Buffer.from(valid);
  dotted[14] = 46;
  for (const packet of [Buffer.alloc(0), valid.subarray(0, -1), response(valid), multi, pointer, dotted,
    query('a'.repeat(64)), query(Array(5).fill('a'.repeat(53)).join('.')), Buffer.concat([valid, Buffer.alloc(1)])]) {
    await assert.rejects(answer(packet, resolver), { code: 'ERR_DNS_PACKET' });
  }
  assert.equal(decide.mock.callCount(), 0);
  assert.equal(exchange.mock.callCount(), 0);
});

test('不接受错误事务、域名、类型、方向或有残缺记录的回复，下一次仍查询', async () => {
  const packet = query();
  const bad = [
    packet, response(query('other.test')), response(query('target.test', 1, 99)), response(query('target.test', 28)),
    response(packet).subarray(0, -1), response(packet, [rr(28, Buffer.alloc(4))]),
    response(packet, [], [rr(6, Buffer.alloc(4))], 0x8183),
  ];
  const { answer } = createDNS({ decide: proxy, exchange: () => bad.shift() ?? response(packet) });
  while (bad.length) await assert.rejects(answer(packet, resolver), { code: 'ERR_DNS_PACKET' });
  assert.deepEqual(await answer(packet, resolver), response(packet));
});

test('网络或规则改变会撤销在途解析，迟到应答不能覆盖新网络的缓存', async () => {
  const old = Promise.withResolvers();
  let oldSignal;
  let count = 0;
  const { answer, invalidate } = createDNS({
    decide: proxy,
    exchange(packet, { signal }) {
      if (++count === 1) { oldSignal = signal; return old.promise; }
      return response(packet, [address(4, 2)]);
    },
  });
  const stale = assert.rejects(answer(query(), resolver), { code: 'ERR_DNS_CHANGED' });
  invalidate();
  assert.equal(oldSignal.aborted, true);
  await stale;
  const fresh = await answer(query(), resolver);
  old.resolve(response(query()));
  await setImmediate();
  assert.deepEqual(await answer(query(), resolver), fresh);
  assert.equal(fresh.at(-1), 2);
  assert.equal(count, 2);
});

test('出口故障、超时和用户取消不触发本机 DNS、重试或错误缓存', async (t) => {
  const system = t.mock.method(dns, 'lookup');
  const failure = Object.assign(new Error('offline'), { code: 'ERR_ROUTE_UNAVAILABLE' });
  let calls = 0;
  const exchange = async (packet) => {
    if (++calls === 1) throw failure;
    if (calls <= 3) return new Promise(() => {});
    return response(packet);
  };
  const { answer } = createDNS({ decide: proxy, exchange, timeoutMs: 30 });
  await assert.rejects(answer(query(), resolver), (error) => error === failure);
  await assert.rejects(answer(query(), resolver), { code: 'ETIMEDOUT', stage: 'DNS' });
  const client = new AbortController();
  const pending = answer(query(), { ...resolver, signal: client.signal });
  client.abort();
  await assert.rejects(pending, { name: 'AbortError' });
  await assert.rejects(answer(query(), { ...resolver, signal: client.signal }), { name: 'AbortError' });
  assert.deepEqual(await answer(query(), resolver), response(query()));
  assert.equal(calls, 4);
  assert.equal(system.mock.callCount(), 0);
});

test('直连系统查询保留双栈结果，超时/切网带 DNS 阶段，已撤销请求不再回调', async (t) => {
  const held = [];
  t.mock.method(dns, 'lookup', (_host, _options, callback) => held.push(callback));
  const { lookup, invalidate } = createDNS({ timeoutMs: 30 });
  const ask = () => new Promise((resolve, reject) => {
    lookup('lan.test', { all: true }, (error, result) => error ? reject(error) : resolve(result));
  });
  const current = ask();
  const both = [{ address: '::1', family: 6 }, { address: '127.0.0.1', family: 4 }];
  held.shift()(null, both);
  assert.deepEqual(await current, both);
  const stale = ask();
  invalidate();
  await assert.rejects(stale, { code: 'ERR_DNS_CHANGED', stage: 'DNS' });
  await assert.rejects(ask(), { code: 'ETIMEDOUT', stage: 'DNS' });
  const controller = new AbortController();
  const callback = t.mock.fn();
  lookup('other.test', { all: true }, callback, controller.signal);
  controller.abort();
  for (const finish of held) finish(null, both);
  await setImmediate();
  assert.equal(callback.mock.callCount(), 0);
});
