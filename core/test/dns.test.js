'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const dns = require('node:dns');
const net = require('node:net');
const { once } = require('node:events');
const { setImmediate } = require('node:timers/promises');
const { createDnsLookup } = require('../src/shared/dns.js');
const { dial } = require('../src/shared/dial.js');

const HOST = 'origin.test';
const LOOPBACK = { address: '127.0.0.1', family: 4 };

function dnsError(code) {
  return Object.assign(new Error(code), { code });
}

function holdQueries(t) {
  const queries = [];
  t.mock.method(dns, 'lookup', (hostname, options, callback) => {
    queries.push({
      hostname,
      resolve(...addresses) {
        if (options.all) callback(null, addresses);
        else callback(null, addresses[0].address, addresses[0].family);
      },
      reject(code) { callback(dnsError(code)); },
    });
  });
  return queries;
}

function resolve(lookup, options = { all: true }) {
  return new Promise((done, reject) => {
    lookup(HOST, options, (err, address, family) => {
      if (err) reject(err);
      else done(options.all ? address : { address, family });
    });
  });
}

async function target(t, lookup) {
  let accepted = 0;
  const server = net.createServer((socket) => {
    accepted += 1;
    socket.on('error', assert.ifError);
    socket.end('ok');
  });
  server.listen(0, LOOPBACK.address);
  await once(server, 'listening');
  t.after(() => new Promise((done) => server.close(done)));
  const request = async (options = {}) => {
    const socket = await dial({ host: HOST, port: server.address().port, lookup, timeoutMs: 2000, ...options });
    socket.end();
    const chunks = [];
    for await (const chunk of socket) chunks.push(chunk);
    return Buffer.concat(chunks).toString();
  };
  return { request, accepted: () => accepted };
}

test('同一域名的并发解析只提交一次，地址列表互不影响，单地址查询独立', async (t) => {
  const lookup = createDnsLookup(60_000, 4);
  const queries = holdQueries(t);
  const requests = Array.from({ length: 20 }, () => resolve(lookup));
  const single = resolve(lookup, { family: 4 });
  assert.equal(queries.length, 2);
  const addresses = [{ address: '::1', family: 6 }, LOOPBACK];
  queries[0].resolve(...structuredClone(addresses));
  queries[1].resolve(LOOPBACK);
  const [first, ...others] = await Promise.all(requests);
  first[0].address = '::2';
  first.pop();
  for (const result of others) assert.deepEqual(result, addresses);
  assert.deepEqual(await resolve(lookup), addresses);
  assert.deepEqual(await single, LOOPBACK);
  assert.deepEqual(await resolve(lookup, { family: 4 }), LOOPBACK);
  assert.equal(queries.length, 2);
});

test('关闭缓存后并发与后续请求都独立解析，成功和失败均不复用', async (t) => {
  const lookup = createDnsLookup(0, 2);
  const queries = holdQueries(t);
  const first = resolve(lookup);
  const second = assert.rejects(resolve(lookup), { code: 'ENOTFOUND' });
  assert.equal(queries.length, 2);
  queries[0].resolve(LOOPBACK);
  queries[1].reject('ENOTFOUND');
  assert.deepEqual(await first, [LOOPBACK]);
  await second;
  const third = resolve(lookup);
  assert.equal(queries.length, 3);
  queries[2].resolve(LOOPBACK);
  assert.deepEqual(await third, [LOOPBACK]);
});

test('排队查询启动时系统解析器同步报错，只失败该请求并继续处理后续查询', async (t) => {
  const lookup = createDnsLookup(0, 1);
  let release;
  let calls = 0;
  t.mock.method(dns, 'lookup', (_hostname, _options, callback) => {
    calls += 1;
    if (calls === 1) release = () => callback(null, [LOOPBACK]);
    else if (calls === 2) throw dnsError('EINVAL');
    else process.nextTick(callback, null, [LOOPBACK]);
  });
  const first = resolve(lookup);
  const second = assert.rejects(resolve(lookup), { code: 'EINVAL' });
  const third = resolve(lookup);
  assert.equal(calls, 1);
  release();
  assert.deepEqual(await first, [LOOPBACK]);
  await second;
  assert.deepEqual(await third, [LOOPBACK]);
  assert.equal(calls, 3);
});

test('临时系统错误不进入负缓存，解析器恢复后下一次请求即可成功', async (t) => {
  const lookup = createDnsLookup(60_000);
  const errors = ['EAI_AGAIN', 'EAI_FAIL', 'EMFILE'];
  let calls = 0;
  t.mock.method(dns, 'lookup', (_hostname, _options, callback) => {
    const code = errors[calls++];
    if (code) process.nextTick(callback, dnsError(code));
    else process.nextTick(callback, null, [LOOPBACK]);
  });
  for (const code of errors) await assert.rejects(resolve(lookup), { code });
  assert.deepEqual(await resolve(lookup), [LOOPBACK]);
  assert.equal(calls, errors.length + 1);
});

test('未找到域名的短期负缓存和成功地址的配置 TTL 各自到期后刷新', async (t) => {
  const lookup = createDnsLookup(60_000);
  let now = Date.now();
  t.mock.method(Date, 'now', () => now);
  let calls = 0;
  t.mock.method(dns, 'lookup', (_hostname, _options, callback) => {
    calls += 1;
    if (calls === 1) process.nextTick(callback, dnsError('ENOTFOUND'));
    else process.nextTick(callback, null, [LOOPBACK]);
  });
  await assert.rejects(resolve(lookup), { code: 'ENOTFOUND' });
  now += 4999;
  await assert.rejects(resolve(lookup), { code: 'ENOTFOUND' });
  assert.equal(calls, 1);
  now += 1;
  assert.deepEqual(await resolve(lookup), [LOOPBACK]);
  now += 59_999;
  assert.deepEqual(await resolve(lookup), [LOOPBACK]);
  assert.equal(calls, 2);
  now += 1;
  assert.deepEqual(await resolve(lookup), [LOOPBACK]);
  assert.equal(calls, 3);
});

test('共享 DNS 的一个拨号取消不影响其他拨号，已取消请求不产生目标连接', { timeout: 5000 }, async (t) => {
  const { request, accepted } = await target(t, createDnsLookup(60_000));
  const queries = holdQueries(t);
  const controller = new AbortController();
  const canceled = assert.rejects(request({ signal: controller.signal }), { name: 'AbortError' });
  const survivor = request();
  controller.abort();
  await canceled;
  for (const query of queries) query.resolve(LOOPBACK);
  assert.equal(await survivor, 'ok');
  assert.equal(queries.length, 1);
  assert.equal(accepted(), 1);
});

test('全部取消后同名请求使用新解析，迟到地址不能覆盖新缓存', { timeout: 5000 }, async (t) => {
  const { request, accepted } = await target(t, createDnsLookup(60_000, 2));
  const queries = holdQueries(t);
  const controller = new AbortController();
  const canceled = assert.rejects(request({ signal: controller.signal }), { name: 'AbortError' });
  controller.abort();
  await canceled;
  const fresh = request();
  assert.equal(queries.length, 2);
  queries[1].resolve(LOOPBACK);
  assert.equal(await fresh, 'ok');
  queries[0].resolve({ address: '127.0.0.2', family: 4 });
  await setImmediate();
  assert.equal(await request(), 'ok');
  assert.equal(queries.length, 2);
  assert.equal(accepted(), 2);
});

test('解析拥塞时超时和取消的排队请求不会提交，释放名额后按序恢复', { timeout: 5000 }, async (t) => {
  const { request, accepted } = await target(t, createDnsLookup(60_000, 1));
  const queries = holdQueries(t);
  await assert.rejects(request({ timeoutMs: 30 }), { code: 'ETIMEDOUT' });
  await assert.rejects(request({ host: 'expired.test', timeoutMs: 30 }), { code: 'ETIMEDOUT' });
  const first = request();
  const controller = new AbortController();
  const canceled = assert.rejects(request({ host: 'canceled.test', signal: controller.signal }), { name: 'AbortError' });
  const second = request({ host: 'second.test' });
  controller.abort();
  await canceled;
  const submitted = [queries.length];
  queries[0].reject('ENOTFOUND');
  await setImmediate();
  submitted.push(queries.length);
  queries[1].resolve(LOOPBACK);
  await setImmediate();
  submitted.push(queries.length);
  for (const query of queries.slice(2)) query.resolve(LOOPBACK);
  assert.deepEqual(await Promise.all([first, second]), ['ok', 'ok']);
  assert.deepEqual(submitted, [1, 2, 3]);
  assert.deepEqual(queries.map(({ hostname }) => hostname), [HOST, HOST, 'second.test']);
  assert.equal(accepted(), 2);
});
