'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const { EventEmitter, once } = require('node:events');
const { mkdtempSync, writeFileSync, readdirSync, readFileSync, renameSync, rmSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const { createDecider } = require('../../networking/local-tun/policy.js');
const { createNames } = require('../../networking/local-tun/names.js');
const { inspectResponse, parseQuery } = require('../../networking/dns/wire.js');
const { query } = require('../dns/messages.js');

const config = {
  entries: [{ id: 'a', port: 18080 }], defaultEntry: 'a',
  fakeIP: true, domains: ['app.test'], networks: ['192.0.2.1'],
  physical4: 2, physical6: 3, physicalDNS: ['203.0.113.53'],
};
const direct = { id: 'public', action: 'direct', type: 'suffix', value: 'public.app.test' };
const socket = (id, ip) => ({ id, type: 'tcp', ip, port: 443 });
const ip = (bytes) => bytes.subarray(-4).join('.');
async function ask(engine, host) {
  const request = query(host);
  const out = await engine.dispatch({ id: 1, type: 'dns', packet: request.toString('hex') });
  assert.equal(out.action, 'dns');
  return inspectResponse(Buffer.from(out.packet, 'hex'), parseQuery(request), 'udp').packet;
}
function use(t, config, options) {
  const engine = createDecider(config, options);
  t.after(() => engine.close());
  return engine;
}

test('地址分类须明确同意：只在规则需要时查询，代理仍发域名，禁止解析时不越过强制规则', async (t) => {
  const resolve = t.mock.fn(async () => ['198.51.100.10']);
  const profile = { rules: [
    { id: 'manual', action: 'proxy', endpointID: 'a', type: 'domain', value: 'manual.app.test' },
    { id: 'block', action: 'reject', type: 'ip', value: '198.51.100.9' },
    { id: 'net', action: 'proxy', type: 'cidr', value: '198.51.100.0/24', endpointID: 'a' },
  ] };
  const host = 'www.app.test';
  const fallback = use(t, { ...config, defaultEntry: 'reject', profile }, { resolve });
  assert.equal((await fallback.dispatch(socket(2, ip(await ask(fallback, host))))).action, 'reject');
  const engine = use(t, { ...config, defaultEntry: 'reject', profile, dns: { matchAddresses: true } }, { resolve });
  assert.equal((await engine.dispatch(socket(3, ip(await ask(engine, 'manual.app.test'))))).action, 'proxy');
  assert.equal(resolve.mock.callCount(), 0);
  const selection = await engine.dispatch(socket(4, ip(await ask(engine, host))));
  assert.equal(selection.action, 'proxy');
  assert.equal(selection.target, host);
  assert.equal(resolve.mock.callCount(), 1);
  const denied = use(t, { ...config, defaultEntry: 'direct', profile,
    dns: { matchAddresses: true, mode: 'proxy' } }, { resolve });
  assert.equal((await denied.dispatch(socket(5, ip(await ask(denied, host))))).action, 'reject');
  assert.equal(resolve.mock.callCount(), 1);
});

test('排除只接受本机明确直连子域，拒绝更高优先级条件、保留地址和共享地址猜测', async (t) => {
  const dns = { exclude: ['public.app.test', 'lan'], mode: 'custom', upstreams: ['203.0.113.54'] };
  const host = 'www.public.app.test';
  const resolve = t.mock.fn(async () => ['198.51.100.1']);
  for (const prior of [
    [], [{ id: 'protected', type: 'domain', value: host, action: 'proxy' }],
    [{ id: 'unknown', type: 'process', value: 'Private', action: 'proxy' }, direct],
    [{ id: 'early', type: 'port', value: '80', action: 'reject' }, direct],
  ]) {
    const engine = use(t, { ...config, dns, profile: { rules: prior } }, { resolve });
    assert.equal((await ask(engine, host)).readUInt16BE(2) & 15, 5);
  }
  assert.equal(resolve.mock.callCount(), 0);
  const opts = { ...config, dns, profile: { rules: [direct] } };
  const engine = use(t, opts, { resolve });
  const reply = await ask(engine, host);
  assert.equal(reply.readUInt32BE(reply.length - 10), 0);
  assert.equal(ip(reply), '198.51.100.1');
  assert.deepEqual(resolve.mock.calls[0].arguments, [host, 4, ['203.0.113.54']]);
  assert.equal((await engine.dispatch(socket(2, ip(reply)))).action, 'reject');
  for (const address of ['127.0.0.1', '192.0.2.1', '198.18.11.44']) {
    const failed = use(t, opts, { resolve: async () => [address] });
    assert.equal((await ask(failed, host)).readUInt16BE(2) & 15, 2);
  }
});

test('上游按首个后缀选择，代理保留名称；受保护名称不交本机或自定义 DNS', async (t) => {
  const resolve = t.mock.fn(async () => ['198.51.100.1']);
  const dns = { mode: 'local', upstreams: ['203.0.113.54'], rules: [
    { mode: 'proxy', suffix: 'secure.public.app.test' },
    { mode: 'custom', suffix: 'public.app.test' },
  ] };
  const engine = use(t, { ...config, dns, profile: { rules: [direct,
    { ...direct, id: 'other', value: 'local.app.test' }] } }, { resolve });
  const open = async (id, host) => engine.dispatch(socket(id, ip(await ask(engine, host))));
  assert.equal((await open(2, 'secure.public.app.test')).action, 'reject');
  assert.deepEqual(await open(3, 'app.test'), {
    id: 3, action: 'proxy', target: 'app.test', port: 18080, alternatives: [],
  });
  assert.equal(resolve.mock.callCount(), 0);
  assert.equal((await open(4, 'public.app.test')).action, 'direct');
  assert.equal((await open(5, 'local.app.test')).action, 'direct');
  assert.deepEqual(resolve.mock.calls.map((c) => c.arguments[2]), [['203.0.113.54'], ['203.0.113.53']]);
});

test('不允许排除整个接管范围、捕获上游 DNS、使用回环或保留池解析器', () => {
  for (const dns of [
    { exclude: ['app.test'] }, { exclude: ['test'] }, { ttl: 0 }, { poolSize: 65536 },
    { mode: 'custom' }, { rules: [{ suffix: 'a.app.test', mode: 'custom' }] },
    ...['127.0.0.1', '192.0.2.1', '198.18.1.1', '::1', 'fd7a:7761:7461:7275::99', 'resolver.test']
      .map((host) => ({ mode: 'custom', upstreams: [host] })),
  ]) assert.throws(() => createNames({ ...config, dns }));
  for (const name of ['lan', 'example.lan', 'site.local', 'localhost', 'home.arpa', 'example.internal', 'x.invalid']) {
    assert.throws(() => createNames({ ...config, domains: [name] }));
  }
});

test('共享并发查询，清理使在途结果失效，下一代不沿用旧结果', async (t) => {
  const lookup = Promise.withResolvers();
  const resolve = t.mock.fn(() => lookup.promise);
  const names = createNames(config, { resolve });
  const requests = [names.physical('app.test', 4), names.physical('app.test', 4)];
  assert.equal(resolve.mock.callCount(), 1);
  names.clear();
  lookup.resolve(['198.51.100.1']);
  for (const r of requests) await assert.rejects(r, { reason: 'dns_failed' });
  assert.deepEqual(await names.physical('app.test', 4), ['198.51.100.1']);
  assert.equal(resolve.mock.callCount(), 2);
});

test('排除后的直连许可在应答前失效，不能向新规则交付旧的真实地址', async (t) => {
  const folder = mkdtempSync(join(tmpdir(), 'tun-dns-rule-'));
  t.after(() => rmSync(folder, { recursive: true }));
  const profilePath = join(folder, 'rules.json');
  const started = Promise.withResolvers();
  const pending = Promise.withResolvers();
  const engine = use(t, { ...config, profilePath, dns: { exclude: ['public.app.test'] },
    profile: { rules: [direct] } }, { resolve: () => { started.resolve(); return pending.promise; } });
  const reply = ask(engine, 'public.app.test');
  await started.promise;
  writeFileSync(profilePath, JSON.stringify({ mode: 'proxy', rules: [{ ...direct, action: 'proxy' }] }));
  pending.resolve(['198.51.100.1']);
  const answer = await reply;
  assert.equal(answer.readUInt16BE(2) & 15, 2);
  assert.equal(answer.readUInt16BE(6), 0);
});

test('双栈按族限额和到期，老地址不转给另一域名，清理只影响后续建流', async (t) => {
  let now = 0;
  t.mock.method(performance, 'now', () => now);
  const names = createNames({ ...config, dns: { poolSize: 256, ttl: 5 } });
  const batch = await Promise.all(Array.from({ length: 256 }, (_, i) => names.query(query(i + '.app.test'))));
  assert.equal(new Set(batch.map(ip)).size, 256);
  const target = names.identify(ip(batch[0]));
  assert.equal(target.host, '0.app.test');
  await assert.rejects(names.query(query('new.app.test')), { reason: 'stale_fake' });
  await names.query(query('new.app.test', 28));
  assert.equal(names.page(0).entries.length, 32);
  assert.equal(names.page(256).entries.length, 1);
  now = 4100;
  assert.equal(names.page(0).entries[0].ttl, 1);
  now = 5000;
  assert.equal(names.page(0).total, 0);
  assert.throws(() => names.identify(ip(batch[0])), { reason: 'stale_fake' });
  const renewed = ip(await names.query(query('new.app.test')));
  assert(!batch.map(ip).includes(renewed));
  names.clear();
  assert.throws(() => names.identify(renewed), { reason: 'stale_fake' });
  assert.equal(target.host, '0.app.test');
  assert.notEqual(ip(await names.query(query('new.app.test'))), renewed);
});

test('私有管理文件只接收分页与清理动作，不回写名称或地址', { timeout: 5000 }, async (t) => {
  const folder = mkdtempSync(join(tmpdir(), 'tun-dns-'));
  t.after(() => rmSync(folder, { recursive: true }));
  const dnsControlPath = join(folder, 'request.json');
  const sent = new EventEmitter();
  const engine = use(t, { ...config, activity: true, dnsControlPath },
    { event: (e) => sent.emit(e.event, e) });
  const mapped = ip(await ask(engine, 'hidden.app.test'));
  async function command(serial, action) {
    const ready = once(sent, 'dnsCache');
    const staging = join(folder, 'next');
    writeFileSync(staging, JSON.stringify({ action, serial }), { mode: 0o600 });
    renameSync(staging, dnsControlPath);
    return (await ready)[0];
  }
  const page = await command(1, 'list');
  assert.equal(page.total, 1);
  assert.equal(page.entries[0].host, 'hidden.app.test');
  assert.equal(page.entries[0].ip, mapped);
  assert.deepEqual(await command(2, 'clear'), {
    event: 'dnsCache', id: 0, serial: 2, total: 0, offset: 0, entries: [], cleared: true,
  });
  assert.equal((await engine.dispatch(socket(3, mapped))).action, 'reject');
  assert.deepEqual(readdirSync(folder), ['request.json']);
  assert.deepEqual(JSON.parse(readFileSync(dnsControlPath)), { serial: 2, action: 'clear' });
});
