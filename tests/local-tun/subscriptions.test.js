'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const { randomUUID } = require('node:crypto');
const { spawnSync } = require('node:child_process');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const { mkdtempSync, writeFileSync, renameSync, unlinkSync, symlinkSync, rmSync } = require('node:fs');
const { subscriptions } = require('../../networking/local-tun/subscriptions.js');

const targets = ['primary', 'b', 'group:pool'];
const defaultMapping = { A: 'primary', B: 'b', Pool: 'group:pool', DIRECT: 'direct', REJECT: 'reject' };
function condition(type, value, noResolve = false, line = 1) {
  return { type, value, line, noResolve };
}
function source(rules, providers = [], allowResolve = false) {
  const mapping = {};
  return {
    id: randomUUID(), providers, allowResolve, mapping,
    rules: rules.map(([type, value, policy, noResolve], index) => {
      mapping[policy] = defaultMapping[policy];
      return { ...condition(type, value, noResolve, index + 10), policy };
    }),
  };
}
function snapshot(...sources) {
  return { version: 1, revision: randomUUID(), sources };
}
function storage(t, data) {
  const root = mkdtempSync(join(tmpdir(), 'tun-sources-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const file = join(root, 'rules.json');
  function publish(input) {
    const next = join(root, 'next.json');
    writeFileSync(next, typeof input === 'string' ? input : JSON.stringify(input));
    renameSync(next, file);
  }
  if (data !== undefined) publish(data);
  function open() {
    return subscriptions({ subscriptionsPath: file }, {
      validateTarget: (target) => [...targets, 'direct', 'reject'].includes(target),
    });
  }
  return { file, publish, open };
}
function request(host, extra) {
  return { host, port: 443, family: 4, ...extra };
}

test('sources retain first-match priority, preserve unmapped misses and emit only local identifiers', async (t) => {
  const first = source([
    ['DOMAIN', 'API.测试', 'Pool'],
    ['DOMAIN-WILDCARD', 'api.*.e?ample', 'B'],
    ['DOMAIN-KEYWORD', 'cdn', 'DIRECT'],
    ['DOMAIN-SUFFIX', 'example', 'REJECT'],
  ]);
  const second = source([['DOMAIN', 'app.example', 'A'], ['DST-PORT', '3000/8000-8100', 'A']]);
  const { open, publish } = storage(t, snapshot(first, second));
  const engine = open();
  assert.deepEqual(await engine.match(request('api.xn--0zwm56d.')), {
    sourceID: first.id, ruleID: '10', target: 'group:pool',
  });
  assert.equal((await engine.match(request('api.a.b.example'))).target, 'b');
  assert.equal((await engine.match(request('cdn.example'))).target, 'direct');
  assert.equal((await engine.match(request('app.example'))).target, 'reject');
  assert.equal(await engine.match(request('notexample')), undefined);
  assert.equal((await engine.match(request('192.0.2.1', { port: 8100 }))).target, 'primary');
  publish(snapshot(second, first));
  assert.equal((await engine.match(request('app.example'))).sourceID, second.id);
  publish(snapshot());
  assert.equal(await engine.match(request('app.example')), undefined);
});

test('domain providers use label wildcards, not the glob semantics of DOMAIN-WILDCARD', async (t) => {
  const values = ['one.test', '+.any.test', '.sub.test', '*.single.test', 'a.*.label.test', '+.*.many.test'];
  const first = source([['RULE-SET', 'set', 'Pool']], [{
    name: 'set', behavior: 'domain', rules: values.map((value) => condition('DOMAIN-SET', value)),
  }]);
  const engine = storage(t, snapshot(first)).open();
  for (const host of ['one.test', 'any.test', 'x.y.any.test', 'a.b.sub.test', 'x.single.test',
    'a.b.label.test', 'x.many.test', 'y.x.many.test']) {
    assert.equal((await engine.match(request(host)))?.target, 'group:pool', host);
  }
  for (const host of ['x.one.test', 'sub.test', 'single.test', 'a.x.single.test', 'a.b.c.label.test',
    'many.test', 'notany.test', '192.0.2.1']) assert.equal(await engine.match(request(host)), undefined, host);
});

test('ordered indexes prefer first occurrence over most specific suffix, mask or source line', async (t) => {
  const src = source([
    ['DOMAIN-SUFFIX', 'one.test', 'A'], ['DOMAIN', 'x.one.test', 'B'], ['DOMAIN-SUFFIX', 'x.one.test', 'B'],
    ['DOMAIN', 'other.test', 'Pool'], ['DOMAIN', 'other.test', 'A'], ['DOMAIN-SUFFIX', 'other.test', 'B'],
    ['IP-CIDR', '192.0.2.0/24', 'A', true], ['IP-CIDR6', '192.0.2.1/32', 'B', true],
    ['IP-CIDR6', '2001:db8:1::/48', 'Pool', true], ['IP-CIDR', '::/0', 'B', true],
    ['IP-CIDR', '0.0.0.0/0', 'REJECT', true],
  ]);
  src.rules[0].line = 99;
  const engine = storage(t, snapshot(src)).open();
  assert.equal((await engine.match(request('x.one.test'))).ruleID, '99');
  for (const [host, target] of [
    ['y.x.one.test', 'primary'], ['other.test', 'group:pool'], ['x.other.test', 'b'],
    ['192.0.2.1', 'primary'], ['::ffff:192.0.2.1', 'primary'], ['2001:db8:1::1', 'group:pool'],
    ['2001:db8::1', 'b'], ['203.0.113.1', 'reject'],
  ]) assert.equal((await engine.match(request(host))).target, target, host);
});

test('a later IP condition cannot retroactively match an earlier no-resolve rule', async (t) => {
  const src = source([
    ['IP-CIDR', '192.0.2.0/24', 'REJECT', true],
    ['IP-CIDR', '192.0.2.0/24', 'B'],
  ], [], true);
  const engine = storage(t, snapshot(src)).open();
  const resolve = t.mock.fn(async () => '192.0.2.1');
  assert.equal((await engine.match(request('y.test', { resolve }))).target, 'b');
  assert.equal((await engine.match(request('192.0.2.2', { resolve }))).target, 'reject');
  assert.equal(resolve.mock.callCount(), 1);
});

test('IP providers coalesce both families, normalize mapped v4, and no-resolve never triggers DNS', async (t) => {
  const src = source([['RULE-SET', 'set', 'A', true]], [{
    name: 'set', behavior: 'ipcidr', rules: [
      condition('IP-CIDR', '192.0.2.128/25'), condition('IP-CIDR6', '192.0.2.0/25'),
      condition('IP-CIDR', '2001:db8:0:1::/64'),
    ],
  }]);
  const engine = storage(t, snapshot(src)).open();
  const resolve = t.mock.fn();
  for (const host of ['192.0.2.0', '192.0.2.255', '::ffff:192.0.2.128', '2001:db8:0:1::1']) {
    assert.equal((await engine.match(request(host, { resolve }))).target, 'primary');
  }
  for (const host of ['fake.example', '192.0.3.0', '2001:db8:0:2::1']) {
    assert.equal(await engine.match(request(host, { resolve })), undefined);
  }
  assert.equal(resolve.mock.callCount(), 0);
});

test('classical set suppresses resolution at the outer rule, later explicit opt-in reuses known IP', async (t) => {
  const src = source([
    ['RULE-SET', 'mix', 'REJECT', true],
    ['IP-CIDR', '192.0.2.0/24', 'A'],
    ['RULE-SET', 'mix', 'B', true],
  ], [{
    name: 'mix', behavior: 'classical', rules: [
      condition('DOMAIN', 'blocked.test'), condition('IP-CIDR6', '2001:db8::/32'),
    ],
  }], true);
  const engine = storage(t, snapshot(src)).open();
  const resolve = t.mock.fn(async () => '2001:db8::1');
  assert.equal((await engine.match(request('blocked.test', { resolve }))).target, 'reject');
  assert.equal(resolve.mock.callCount(), 0);
  assert.equal((await engine.match(request('ok.test', { resolve, family: 6 }))).target, 'b');
  assert.deepEqual(resolve.mock.calls.map((c) => c.arguments), [['ok.test', 6]]);
  await assert.rejects(engine.match(request('ok.test', { preview: true, resolve })), { reason: 'resolution_required' });
  assert.equal(resolve.mock.callCount(), 1);
});

test('GeoSite and GeoIP consult the local database without inferring domains from addresses', async (t) => {
  const src = source([
    ['GEOSITE', 'CN', 'A'], ['GEOIP', 'CN', 'B', true],
    ['GEOSITE', 'foreign', 'Pool'], ['MATCH', '', 'REJECT'],
  ]);
  const engine = storage(t, snapshot(src)).open();
  assert.equal((await engine.match(request('music.qq.com'))).target, 'primary');
  assert.equal((await engine.match(request('114.114.114.114'))).target, 'b');
  assert.equal((await engine.match(request('2400:3200::1'))).target, 'b');
  assert.equal((await engine.match(request('github.com'))).target, 'group:pool');
  assert.equal((await engine.match(request('192.0.2.2'))).target, 'reject');
});

test('process and port rules only consult required identity and never admit unverified origins', async (t) => {
  const src = source([
    ['NETWORK', 'udp', 'A'], ['DST-PORT', '53', 'REJECT'], ['PROCESS-NAME', 'Demo', 'B'],
    ['PROCESS-NAME-WILDCARD', 'demo*Hel?er', 'Pool'], ['SRC-PORT', '5000-5010/6000', 'A'],
    ['NETWORK', 'tcp', 'DIRECT'],
  ]);
  const engine = storage(t, snapshot(src)).open();
  const getOwner = t.mock.fn(async () => ({ process: 'demo' }));
  assert.equal((await engine.match(request('a.test', { port: 53, getOwner }))).target, 'reject');
  assert.equal(getOwner.mock.callCount(), 0);
  assert.equal((await engine.match(request('a.test', { getOwner }))).target, 'b');
  assert.equal(getOwner.mock.callCount(), 1);
  assert.equal((await engine.match(request('a.test', { owner: { process: 'Demo UI Helper' } }))).target, 'group:pool');
  const owner = { process: 'other' };
  assert.equal((await engine.match(request('a.test', { owner, srcPort: 6000 }))).target, 'primary');
  assert.equal((await engine.match(request('a.test', { owner, srcPort: 6001 }))).target, 'direct');
  await assert.rejects(engine.match(request('a.test', { owner })), { reason: 'source_unknown' });
  await assert.rejects(engine.match(request('a.test', { srcPort: 5001 })), { reason: 'owner_unknown' });
});

test('invalid, deleted and indirect replacements keep the prior version; in-flight decisions retain their revision', async (t) => {
  const queries = Promise.withResolvers();
  const started = Promise.withResolvers();
  const resolve = () => { started.resolve(); return queries.promise; };
  const old = source([['IP-CIDR', '192.0.2.0/24', 'A'], ['MATCH', '', 'REJECT']], [], true);
  const { file, publish, open } = storage(t);
  const engine = open();
  assert.equal(await engine.match(request('x.test')), undefined);
  publish(snapshot(old));
  const before = engine.match(request('x.test', { resolve }));
  await started.promise;
  const newer = source([['MATCH', '', 'B']]);
  publish(snapshot(newer));
  const current = await engine.match(request('x.test'));
  assert.equal(current.target, 'b');
  queries.resolve('192.0.2.2');
  assert.equal((await before).sourceID, old.id);

  for (const candidate of ['{"truncated":', snapshot(old, source([['DOMAIN-REGEX', '.*', 'B']])),
    { version: 2, revision: randomUUID(), sources: [] }]) {
    publish(candidate);
    assert.deepEqual(await engine.match(request('x.test')), current);
    assert.equal(engine.lastError.reason, 'subscription_invalid');
  }
  unlinkSync(file);
  assert.deepEqual(await engine.match(request('x.test')), current);
  symlinkSync('missing', file);
  assert.deepEqual(await engine.match(request('x.test')), current);
  assert.throws(open, { reason: 'subscription_invalid' });
  publish(snapshot(old));
  assert.equal((await engine.match(request('192.0.2.7'))).target, 'primary');
  assert.equal(engine.lastError, undefined);
});

test('required subscriptions cannot silently start without a published, enabled source', async (t) => {
  const { file, publish } = storage(t);
  const open = () => subscriptions({ subscriptionsPath: file, requireSubscriptions: true },
    { validateTarget: () => true });
  assert.throws(open, { reason: 'subscription_invalid' });
  publish(snapshot());
  assert.throws(open, { reason: 'subscription_invalid' });
  publish(snapshot(source([['MATCH', '', 'DIRECT']])));
  const engine = open();
  assert.equal((await engine.match(request('a.test'))).target, 'direct');
  publish(snapshot());
  assert.equal(await engine.match(request('a.test')), undefined);
});

test('the total expansion budget limits oversized provider expressions without replacing good data', async (t) => {
  const { publish, open } = storage(t, snapshot(source([['MATCH', '', 'REJECT']])));
  const engine = open();
  publish(snapshot(source(Array.from({ length: 270 }, () => ['DOMAIN-WILDCARD', '*'.repeat(510), 'DIRECT']))));
  assert.equal((await engine.match(request('public.test'))).target, 'reject');
  assert.equal(engine.lastError.reason, 'subscription_invalid');
  assert.throws(open, /总量超限/);
});

test('snapshot rejects unsupported rules, malformed providers, missing abilities and policy substitutions', (t) => {
  const valid = source([['MATCH', '', 'A']]);
  const { publish, open } = storage(t);
  for (const src of [
    source([['DOMAIN-REGEX', '.*', 'A']]), source([['IP-CIDR', '192.0.2.0/24', 'A']]),
    source([['GEOIP', 'unavailable-geo', 'B', true]]), source([['RULE-SET', 'missing', 'A']]),
    source([['IP-CIDR6', '2001:db8::/129', 'B', true]]), source([['DST-PORT', '1-88888', 'B']]),
    source([['RULE-SET', 'set', 'A']], [{ name: 'set', behavior: 'classical', rules: [condition('GEOIP', 'cn')] }]),
    source([['RULE-SET', 'set', 'A']], [{ name: 'set', behavior: 'domain', rules: [condition('DOMAIN-SET', 'x*.test')] }]),
    source([['RULE-SET', 'set', 'A']], [{ name: 'set', behavior: 'domain', rules: [condition('IP-CIDR', '192.0.2.1')] }]),
    source([['RULE-SET', 'set', 'A']], [{ name: 'set', behavior: 'classical', rules: [condition('RULE-SET', 'set')] }]),
    { ...valid, mapping: { A: 'unknown' } }, { ...valid, mapping: {} }, { ...valid, path: '../request' },
    { ...valid, mapping: { A: 'b', extra: 'direct' } },
    { ...source([['MATCH', '', 'DIRECT']]), mapping: { DIRECT: 'b' } },
    { ...source([['MATCH', '', 'REJECT']]), mapping: { REJECT: 'direct' } },
  ]) {
    publish(snapshot(src));
    assert.throws(open, { reason: 'subscription_invalid' });
  }
  publish(snapshot(valid, valid));
  assert.throws(open, { reason: 'subscription_invalid' });
});

test('the offline publishing validator reports location but does not echo invalid content', () => {
  function check(candidate) {
    const run = spawnSync(process.execPath, [require.resolve('../../networking/local-tun/subscriptions.js'), '--validate'], {
      input: JSON.stringify({ snapshot: snapshot(candidate), targets }), encoding: 'utf8',
    });
    assert.equal(run.stderr, '');
    assert.doesNotMatch(run.stdout, /private\.test|invalid-name/);
    const result = JSON.parse(run.stdout);
    assert.equal(run.status, result.valid ? 0 : 1);
    return result;
  }
  const input = source([['DOMAIN', 'private.test', 'Pool'], ['GEOIP', 'invalid-name', 'A', true]]);
  assert.deepEqual(check(source([['MATCH', '', 'Pool']])), { valid: true });
  const result = check(input);
  assert.equal(result.valid, false);
  assert.equal(result.line, 11);
  assert.equal(result.sourceID, input.id);
});

test('large domain and address sets preserve boundary matches and exclusions', async (t) => {
  const size = 10000;
  const websites = Array.from({ length: size }, (_, i) => condition('DOMAIN-SET', '+.site' + i + '.test'));
  const addresses = Array.from({ length: size }, (_, i) => condition('IP-CIDR',
    '198.' + (100 + (i >> 8)) + '.' + (i % 256) + '.0/26'));
  const src = source([['RULE-SET', 'sites', 'A'], ['RULE-SET', 'ips', 'B', true]], [
    { name: 'sites', behavior: 'domain', rules: websites }, { name: 'ips', behavior: 'ipcidr', rules: addresses },
  ]);
  const engine = storage(t, snapshot(src)).open();
  assert.equal((await engine.match(request('x.site9999.test'))).target, 'primary');
  assert.equal((await engine.match(request('198.139.15.63'))).target, 'b');
  assert.equal(await engine.match(request('198.139.15.64')), undefined);
  assert.equal(await engine.match(request('site10000.test')), undefined);
});
