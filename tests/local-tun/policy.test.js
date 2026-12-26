'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const { spawnSync } = require('node:child_process');
const { randomUUID } = require('node:crypto');
const { mkdtempSync, readFileSync, writeFileSync, renameSync, rmSync } = require('node:fs');
const { setImmediate } = require('node:timers/promises');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const { ipv6ToString } = require('../../core/src/shared/address.js');
const { query } = require('../dns/messages.js');
const { parseQuery, inspectResponse } = require('../../networking/dns/wire.js');
const { createDecider } = require('../../networking/local-tun/policy.js');
const { startOwner } = require('../../networking/local-tun/owner.js');

const config = {
  entries: [{ id: 'a', port: 12001 }, { id: 'b', port: 12002 }],
  defaultEntry: 'a',
  fakeIP: true, domains: ['app.test'], networks: ['192.0.2.0/24', '2001:db8::/32'],
  exclude: ['203.0.113.1'], physical4: 2, physical6: 3, physicalDNS: ['203.0.113.53'],
};
const tcp = (id, ip = '192.0.2.2', port = 443) => ({ id, ip, port, type: 'tcp', srcIP: '192.0.2.1', srcPort: 52000 });
const rule = (type, value, endpointID = 'b') => ({
  id: type, type, value, ...(endpointID === 'direct' ? { action: 'direct' } : { action: 'proxy', endpointID }),
});
function fixture(t, rules = [], overrides = {}, options = {}) {
  const events = [];
  const decider = createDecider({ ...config, ...overrides, profile: { mode: 'proxy', rules } },
    { event: (event) => events.push(event), ...options });
  t.after(() => decider.close());
  return { ...decider, events };
}

async function dns(dispatch, host, type = 1, id = 1) {
  const question = query(host, type, id);
  const out = await dispatch({ id, type: 'dns', packet: question.toString('hex') });
  if (out.action === 'reject') return null;
  assert.equal(out.action, 'dns');
  const bytes = Buffer.from(out.packet, 'hex');
  assert.deepEqual(inspectResponse(bytes, parseQuery(question), 'udp').packet, bytes);
  if (!bytes.readUInt16BE(6)) return 'NODATA';
  return type === 1 ? bytes.subarray(-4).join('.') : ipv6ToString(bytes.subarray(-16));
}

test('split DNS only assigns selected suffixes and recovers original names for both IP families', async (t) => {
  const { dispatch, events } = fixture(t, [rule('keyword', 'Admin'), rule('suffix', 'app.test', 'a')]);
  const a = await dns(dispatch, 'Admin.App.test');
  const aaaa = await dns(dispatch, 'admin.app.test', 28);
  assert.match(a, /^198\.1[89]\./);
  assert.match(aaaa, /^fd7a:7761:7461:7275:/);
  assert.equal(await dns(dispatch, 'admin.app.test', 1, 200), a);
  assert.equal(await dns(dispatch, 'otherapp.test'), null);
  assert.equal(await dns(dispatch, 'app.test', 65), 'NODATA');
  for (const [id, ip] of [a, aaaa].entries()) {
    assert.deepEqual(await dispatch(tcp(id, ip)), {
      id, action: 'proxy', port: 12002, alternatives: [], target: 'admin.app.test',
    });
  }
  assert.equal((await dispatch(tcp(3, await dns(dispatch, 'app.test')))).port, 12001);
  assert.deepEqual(events.map((e) => e.ruleID), ['keyword', 'keyword', 'suffix']);
  assert.doesNotMatch(JSON.stringify(events), /app\.test|12002|192\.0/);
});

test('expired, unallocated, malformed and unselected requests are never ordinary proxy targets', async (t) => {
  let ms = 0;
  t.mock.method(performance, 'now', () => ms);
  const { dispatch } = fixture(t);
  const ip = await dns(dispatch, 'app.test');
  assert.equal((await dispatch(tcp(1, ip))).action, 'proxy');
  ms = 31000;
  for (const host of [ip, '198.18.0.1', 'fd7a:7761:7461:7275::2', '127.1.2.3', '::ffff:127.0.0.1',
    'fe80::1%1', '224.0.0.251', '203.0.113.1', '192.0.3.2', 'app.test']) {
    assert.equal((await dispatch(tcp(2, host))).action, 'reject');
  }
  assert.notEqual(await dns(dispatch, 'other.app.test'), ip);
  assert.equal(await dns(dispatch, 'app.test'), ip);
  for (const packet of ['01', '00gg', query('app.test').toString('hex') + '00']) {
    assert.deepEqual(await dispatch({ id: 8, type: 'dns', packet }), { id: 8, action: 'reject' });
  }
  const next = fixture(t, [], { fakeIP: false });
  assert.equal(await dns(next.dispatch, 'app.test'), null);
  assert.equal((await next.dispatch(tcp(1, ip))).action, 'reject');
});

test('unscoped direct is forbidden; only explicit direct resolves via eligible physical DNS', async (t) => {
  let answers = ['127.0.0.1', '192.0.2.17', '198.18.12.2', '203.0.113.1'];
  const resolve = t.mock.fn(async () => answers);
  const { dispatch } = fixture(t, [rule('domain', 'direct.app.test', 'direct')], {
    physicalDNS: ['127.0.0.1', '198.18.0.1', '192.0.2.1', '203.0.113.53'],
  }, { resolve });
  const a = await dns(dispatch, 'direct.app.test');
  assert.equal((await dispatch(tcp(1, await dns(dispatch, 'app.test')))).action, 'proxy');
  assert.equal(resolve.mock.callCount(), 0);
  assert.equal((await dispatch(tcp(2, a))).action, 'reject');
  assert.deepEqual(resolve.mock.calls[0].arguments, ['direct.app.test', 4, ['203.0.113.53']]);
  answers = ['203.0.113.9'];
  assert.deepEqual(await dispatch(tcp(3, a)), { id: 3, action: 'direct', target: answers[0] });
  const v6 = await dns(dispatch, 'direct.app.test', 28);
  assert.equal((await dispatch(tcp(4, v6))).action, 'reject');
  answers = ['2001:db9::1'];
  assert.deepEqual(await dispatch(tcp(5, v6)), { id: 5, action: 'direct', target: answers[0] });
  const empty = fixture(t, [], { defaultEntry: 'direct', physicalDNS: [], physical4: undefined }, { resolve });
  assert.equal((await empty.dispatch(tcp(6))).action, 'reject');
  assert.equal((await empty.dispatch(tcp(7, await dns(empty.dispatch, 'app.test', 28)))).action, 'reject');
  assert.equal(resolve.mock.callCount(), 4);
});

test('first enabled rule wins; missing process ownership cannot bypass a prior forced rule', async (t) => {
  const profile = [
    { ...rule('ip', '192.0.2.2'), enabled: false },
    rule('port', '80-81'), rule('bundle', 'com.example.One'), rule('process', 'Demo', 'a'),
    rule('cidr', '2001:db8::/48', 'direct'),
  ];
  let source = {};
  const identify = t.mock.fn(() => source);
  const { dispatch, events } = fixture(t, profile, { defaultEntry: 'direct' }, { identify });
  assert.equal((await dispatch(tcp(1, undefined, 81))).port, 12002);
  assert.equal(identify.mock.callCount(), 0);
  assert.equal((await dispatch(tcp(2))).action, 'reject');
  assert.equal(events.at(-1).reason, 'owner_unknown');
  source = { process: 'Demo' };
  assert.equal((await dispatch(tcp(3))).action, 'reject');
  source.bundle = 'com.example.One';
  assert.equal((await dispatch(tcp(4))).port, 12002);
  source.bundle = 'different';
  assert.equal((await dispatch(tcp(5, '2001:db8::12'))).port, 12001);
  source.process = 'different';
  assert.equal((await dispatch(tcp(6, '2001:db8::12'))).action, 'direct');
  assert.equal(events.at(-1).ruleID, 'cidr');
  assert.equal(identify.mock.callCount(), 5);
  assert.doesNotMatch(JSON.stringify(events), /Demo|example|192\.0/);
});

test('preview and actual dispatch share exact IP and offline GeoSite/GeoIP precedence', async (t) => {
  const opts = { domains: ['github.com'], networks: ['1.1.1.1/32', '8.8.8.8/32'] };
  const rules = [rule('ip', '8.8.8.8', 'a'), rule('geosite', 'foreign'), rule('geoip', 'foreign')];
  const live = fixture(t, rules, opts);
  const preview = fixture(t, rules, opts, { preview: true });
  for (const [id, host, expected] of [[1, '8.8.8.8', 'ip'], [2, '1.1.1.1', 'geoip'], [3, 'github.com', 'geosite']]) {
    const input = id === 3 ? await dns(live.dispatch, host) : host;
    const plan = await preview.dispatch({ host, port: 443 });
    const output = await live.dispatch(tcp(id, input));
    assert.equal(output.action, 'proxy');
    assert.equal(plan.ruleID, expected);
    assert.equal(plan.entryID, live.events.at(-1).entryID);
    assert.equal(plan.ruleID, live.events.at(-1).ruleID);
  }
});

test('only SOCKS listener failure permits the next candidate and affects health', async (t) => {
  const { dispatch, events } = fixture(t, [], {
    defaultEntry: 'group:both', groups: [{ id: 'both', mode: 'fallback', members: ['a', 'b'] }],
  }, { now: () => 10 });
  const result = (id, port, success, unavailable) =>
    dispatch({ type: 'result', id, port, success, latencyMs: 42, unavailable });
  assert.deepEqual((await dispatch(tcp(1))).alternatives, [12002]);
  await result(1, 12001, false, false);
  await result(1, 12002, true, false);
  assert.equal(events.filter((e) => e.event === 'result').length, 1);
  assert.equal((await dispatch(tcp(2))).port, 12001);
  await result(2, 12001, false, true);
  await result(2, 12002, true, false);
  assert.equal((await dispatch(tcp(3))).port, 12002);
  await result(3, 12002, false, true);
  assert.equal((await dispatch(tcp(4))).action, 'reject');
  assert.equal(events.at(-1).reason, 'no_entry');
});

test('invalid selectors, foreign endpoints and conflicting network plans are rejected before readiness', () => {
  for (const value of [
    { defaultEntry: 'missing' }, { entries: [{ id: 'a', host: '192.0.2.3', port: 80 }] },
    { networks: ['127.0.0.1'] }, { networks: ['192.0.2.0/24'], exclude: ['192.0.2.12'] },
    { networks: ['198.18.0.0/15'] }, { networks: ['fd7a:7761:7461:7275::/64'] },
    { domains: ['localhost'] }, { domains: ['example.localhost'] }, { exclude: ['relay.app.test'] },
    ...[rule('port', '90-80'), rule('bundle', ''), rule('ip', '192.0.2.1', 'missing'),
      { ...rule('ip', '192.0.2.2'), routeID: 'other' }].map((r) => ({ profile: { rules: [r] } })),
  ]) assert.throws(() => createDecider({ ...config, ...value }));
});

test('revoking a listener only affects new decisions; an untrusted replacement cannot receive traffic', async (t) => {
  const folder = mkdtempSync(join(tmpdir(), 'tun-entries-'));
  t.after(() => rmSync(folder, { recursive: true }));
  const activePath = join(folder, 'active');
  const settings = { defaultEntry: 'group:both', groups: [{ id: 'both', mode: 'balance', members: ['a', 'b'] }],
    exclude: ['bootstrap.test'], activePath };
  const { dispatch, events } = fixture(t, [rule('port', '80', 'a')], settings);
  assert.equal((await dispatch(tcp(1))).action, 'reject');
  writeFileSync(activePath, JSON.stringify(config.entries));
  assert.equal((await dispatch(tcp(2))).port, 12001);
  writeFileSync(activePath, JSON.stringify([{ id: 'a', port: 11000 }, config.entries[1]]));
  assert.equal((await dispatch(tcp(3, undefined, 80))).action, 'reject');
  for (const id of [4, 5]) {
    assert.deepEqual(await dispatch(tcp(id)), {
      id, action: 'proxy', target: '192.0.2.2', port: 12002, alternatives: [],
    });
  }
  await dispatch({ type: 'result', id: 2, port: 12001, success: true, latencyMs: 8 });
  assert.deepEqual(events.at(-1), { event: 'result', id: 2, entryID: 'a', success: true, latencyMs: 8 });
  writeFileSync(activePath, '{invalid');
  assert.equal((await dispatch(tcp(6))).action, 'reject');
  writeFileSync(activePath, JSON.stringify(config.entries));
  assert.equal((await dispatch(tcp(7, undefined, 80))).port, 12001);
});

test('JSONL adapter binds synthetic owner results to the right flows and emits only classified events', (t) => {
  const folder = mkdtempSync(join(tmpdir(), 'tun-owner-'));
  t.after(() => rmSync(folder, { recursive: true }));
  const ownerHelper = join(folder, 'owner');
  writeFileSync(ownerHelper, '#!' + process.execPath + '\n' +
    'require("node:readline").createInterface({input:process.stdin}).on("line", (s) => ' +
    'console.log(JSON.stringify({process: !JSON.parse(s).openedAtMs?"Unknown":JSON.parse(s).srcPort===52000?"First":"Second"})));', { mode: 0o700 });
  const cfg = { ...config, ownerHelper, profile: { rules: [rule('process', 'First')] } };
  const cmd = require.resolve('../../networking/local-tun/policy.js');
  const path = join(folder, 'config.json');
  writeFileSync(path, JSON.stringify(cfg), { mode: 0o600 });
  const run = (args, lines) => {
    const p = spawnSync(process.execPath, [cmd, ...args], { encoding: 'utf8', timeout: 5000,
      env: { WATARU_LOCAL_TUN_CONFIG_PATH: path },
      input: lines.map((line) => JSON.stringify(line) + '\n').join('') });
    assert.equal(p.status, 0, p.stderr);
    assert.equal(p.stderr, '');
    return p.stdout.trim().split('\n').map((line) => JSON.parse(line));
  };
  const output = run([], [tcp(1), { ...tcp(2), srcPort: 52001 }]);
  assert.deepEqual(output.shift(), { ready: true });
  assert.deepEqual(output.filter((r) => r.action && !r.event).map((r) => [r.id, r.port]), [[1, 12002], [2, 12001]]);
  const events = output.filter((r) => r.event);
  assert.doesNotMatch(JSON.stringify(events), /First|Second|192\.0/);
  const [preview] = run(['--preview'], [{ config: cfg, host: '192.0.2.2', process: 'First', port: 443 }]);
  assert.deepEqual(preview, { action: 'proxy', reason: 'rule', ruleID: 'process', entryID: 'b' });
});

test('lost attribution pipe cannot turn a forced application rule into default direct', async (t) => {
  const folder = mkdtempSync(join(tmpdir(), 'tun-owner-eof-'));
  t.after(() => rmSync(folder, { recursive: true }));
  const ownerHelper = join(folder, 'owner');
  writeFileSync(ownerHelper, '#!' + process.execPath + '\nprocess.stdin.once("data", () => process.exit());',
    { mode: 0o700 });
  const { dispatch, events } = fixture(t, [rule('process', 'Demo')], { defaultEntry: 'direct', ownerHelper });
  const replies = await Promise.all([dispatch(tcp(1)), dispatch(tcp(2))]);
  replies.push(await dispatch(tcp(3)));
  assert.deepEqual(replies.map((reply) => reply.action), ['reject', 'reject', 'reject']);
  assert(events.every((e) => e.reason === 'owner_unknown'));
});

function fakeOwner(t, body) {
  const dir = mkdtempSync(join(tmpdir(), 'tun-worker-owner-'));
  t.after(() => rmSync(dir, { recursive: true }));
  const helper = join(dir, 'helper');
  writeFileSync(helper, '#!' + process.execPath + '\n' +
    'const lines = require("node:readline").createInterface({ input: process.stdin });\n' +
    'const fs = require("node:fs");\n' +
    'lines.on("line", (line) => {const q = JSON.parse(line);\n' + body + '\n});', { mode: 0o700 });
  return helper;
}

const workerProof = config.entries.map(({ id }, index) => ({ id, pid: 800 + index, openedAtMs: 1111 }));

test('生产保护先识别来源；外层转发和未知身份都不能经默认动作或显式规则回送', async (t) => {
  const identify = t.mock.fn((q) => {
    if (q.id === 1) return { originStatus: 'forwarder' };
    if (q.id === 2) return {};
    if (q.id === 3) return { originStatus: 'socket', pid: 200, process: 'Browser' };
    if (q.id === 5) return { originStatus: 'socket', pid: 801, process: 'node' };
    return { originStatus: 'socket' };
  });
  const resolve = t.mock.fn(async () => ['198.51.100.1']);
  const opts = { workerProof, protectForwarders: true };
  const engine = fixture(t, [rule('port', '443', 'direct')], opts, { identify, resolve });
  const address = await dns(engine.dispatch, 'app.test');
  for (const id of [1, 2, 4, 5]) assert.equal((await engine.dispatch(tcp(id, address))).action, 'reject');
  assert.equal(resolve.mock.callCount(), 0);
  assert.deepEqual(engine.events.map((e) => e.reason), ['loop', 'owner_unknown', 'owner_unknown', 'loop']);
  assert.equal((await engine.dispatch(tcp(3))).action, 'direct');
  assert.equal(identify.mock.callCount(), 5);
  const withEvents = fixture(t, [], { ...opts, activity: true }, { identify });
  await withEvents.dispatch(tcp(5));
  await withEvents.drain();
  const origin = withEvents.events.find((e) => e.event === 'origin');
  assert.equal(origin.originStatus, 'forwarder');
  assert.equal(origin.process, undefined);
  assert.equal(origin.pid, undefined);
  for (const invalid of [undefined, [], [workerProof[0], workerProof[0]], [{ ...workerProof[0], pid: -1 }, workerProof[1]]]) {
    assert.throws(() => createDecider({ ...config, ...opts, workerProof: invalid }));
  }
});

test('SOCKS 问候后只验证指定入口的服务端四元组，旧 PID、端口撤销或不明应答均拒绝', async (t) => {
  const ownerHelper = fakeOwner(t, [
    'if (!q.verifyPID) console.log(JSON.stringify({ originStatus:"socket", pid:200, process:"Browser" }));',
    'else if (q.port === 52002) console.log("{}");',
    'else console.log(JSON.stringify({ verified: q.verifyPID===800 && q.openedAtMs===1111 &&',
    '  q.srcIP==="127.0.0.1" && q.ip==="127.0.0.1" && q.srcPort===12001 && q.port===52000 }));',
  ].join('\n'));
  const activePath = ownerHelper + '.entries';
  writeFileSync(activePath, JSON.stringify(config.entries));
  const { dispatch } = fixture(t, [], { workerProof, protectForwarders: true, ownerHelper, activePath });
  const check = (id, port, peerPort = 52000) => dispatch({ type: 'verify', id, port, peerPort });
  const [selected, answer] = await Promise.all([dispatch(tcp(1)), check(2, 12001)]);
  assert.equal(selected.port, 12001);
  assert.deepEqual(answer, { id: 2, action: 'verified' });
  assert.equal((await check(3, 12002)).action, 'reject');
  assert.equal((await check(4, 12003)).action, 'reject');
  assert.equal((await check(5, 12001, 52001)).action, 'reject');
  writeFileSync(activePath, '[]');
  assert.equal((await check(6, 12001)).action, 'reject');
  writeFileSync(activePath, JSON.stringify(config.entries));
  assert.equal((await check(7, 12001, 52002)).action, 'reject');
});

test('归属超时废弃当前管道及在途请求，退避后只处理新请求，不重发旧查询', async (t) => {
  let now = 0;
  const helper = fakeOwner(t, [
    'fs.appendFileSync(__filename+".ports", String(q.port)+"\\n");',
    'if (q.port === 52002) console.log(JSON.stringify({ verified: true }));',
  ].join('\n'));
  const owner = startOwner(helper, { now: () => now, timeoutMs: 1000 });
  t.after(owner.close);
  const verify = (port) => owner.verify({
    verifyPID: 800, openedAtMs: 1111, srcIP: '127.0.0.1', ip: '127.0.0.1', srcPort: 12001, port,
  });
  const [a, b] = await Promise.all([verify(52000), verify(52001)]);
  assert.equal(a, false);
  assert.equal(b, false);
  assert.equal(await verify(52002), false);
  now += 100;
  assert.equal(await verify(52002), true);
  assert.equal(readFileSync(helper + '.ports', 'utf8'), '52000\n52001\n52002\n');
});

test('activity is opt-in; delayed attribution cannot block or relabel an unrelated connection', async (t) => {
  const pending = Promise.withResolvers();
  const identify = t.mock.fn((request) => request.id === 1 ? pending.promise : {
    process: '/private/hidden', bundle: 'invalid command', command: 'secret',
  });
  const settings = { activity: true, defaultEntry: 'group:both',
    groups: [{ id: 'both', mode: 'balance', members: ['a', 'b'] }] };
  const live = fixture(t, [], settings, { identify });
  const ip = await dns(live.dispatch, 'device.app.test');
  const first = live.dispatch(tcp(1, ip));
  assert.equal((await Promise.race([first, setImmediate()]))?.action, 'proxy');
  await live.dispatch(tcp(2));
  await setImmediate();
  const origins = () => live.events.filter((e) => e.event === 'origin');
  const tuple = { sourcePort: 52000, sourceIP: '192.0.2.1', port: 443, groupID: 'group:both' };
  assert.deepEqual(origins(), [{ ...tuple, event: 'origin', id: 2, host: '192.0.2.2', ip: '192.0.2.2', dnsMethod: 'ip' }]);
  const source = { process: 'First App', bundle: 'org.example.First', pid: 987, processPath: '/private/bin/First App',
    parentBundle: 'org.example.Parent', appName: 'First App', signingID: 'org.example.First', originStatus: 'socket' };
  pending.resolve({ ...source, unrelated: 'secret' });
  await live.drain();
  assert.deepEqual(origins().at(-1), {
    ...tuple, ...source, event: 'origin', id: 1, host: 'device.app.test', ip, dnsMethod: 'proxy',
  });
  assert.doesNotMatch(JSON.stringify(live.events), /secret|hidden|invalid command/);
  const off = fixture(t, [], {}, { identify });
  await off.dispatch(tcp(3));
  assert.equal(identify.mock.callCount(), 2);
  assert(!off.events.some((e) => e.event === 'origin'));
});

test('hot override only affects new flows, keeps the old table on validation failure and supports reject', async (t) => {
  const folder = mkdtempSync(join(tmpdir(), 'tun-override-'));
  t.after(() => rmSync(folder, { recursive: true }));
  const profilePath = join(folder, 'profile.json');
  const replace = (rules, extra = {}) => {
    const staged = join(folder, 'next.json');
    writeFileSync(staged, JSON.stringify({ mode: 'proxy', rules, ...extra }));
    renameSync(staged, profilePath);
  };
  const pending = Promise.withResolvers();
  const identify = t.mock.fn(() => pending.promise);
  const { dispatch, events, drain } = fixture(t, [rule('process', 'Demo')], { profilePath, activity: true }, { identify });
  const first = dispatch(tcp(1));
  replace([{ id: 'deny', type: 'port', value: '443', action: 'reject' }]);
  assert.equal((await dispatch(tcp(2))).action, 'reject');
  pending.resolve({ process: 'Demo' });
  assert.equal((await first).port, 12002);
  assert.equal(identify.mock.callCount(), 2);
  await drain();
  assert.equal(events.filter((e) => e.event === 'origin' && e.process === 'Demo').length, 2);
  replace([rule('port', '443', 'unknown')]);
  assert.equal((await dispatch(tcp(3))).action, 'reject');
  assert.equal((await dispatch(tcp(4))).action, 'reject');
  replace([], { defaultEntry: 'direct' });
  assert.equal((await dispatch(tcp(5))).action, 'reject');
  replace([rule('port', '443')]);
  assert.equal((await dispatch(tcp(6))).port, 12002);
  assert.deepEqual(events.filter((e) => e.event === 'profile').map((e) => [e.id, e.ok]),
    [[2, true], [3, false], [5, false], [6, true]]);
  assert.equal((await fixture(t, [], { defaultEntry: 'reject' }).dispatch(tcp(7))).action, 'reject');
});

function subscription(t, rules, mapping, allowResolve = false) {
  const folder = mkdtempSync(join(tmpdir(), 'tun-subs-'));
  t.after(() => rmSync(folder, { recursive: true }));
  const id = randomUUID();
  const subscriptionsPath = join(folder, 'sources.json');
  writeFileSync(subscriptionsPath, JSON.stringify({
    version: 1, revision: randomUUID(), sources: [{ id, allowResolve, mapping, providers: [],
      rules: rules.map(([type, value, policy, noResolve = false], i) => ({ type, value, policy, line: i + 1, noResolve })),
    }],
  }));
  return { id, subscriptionsPath };
}

test('local rules precede subscriptions, which may only select configured destinations', async (t) => {
  const { id, subscriptionsPath } = subscription(t, [
    ['PROCESS-NAME', 'Demo', 'Service'], ['SRC-PORT', '52000', 'REJECT'],
  ], { Service: 'b', REJECT: 'reject' });
  const identify = t.mock.fn(() => ({ process: 'Demo' }));
  const settings = { subscriptionsPath };
  const { events, dispatch } = fixture(t, [rule('port', '80', 'a')], settings, { identify });
  assert.equal((await dispatch(tcp(1, undefined, 80))).port, 12001);
  assert.equal(identify.mock.callCount(), 0);
  assert.equal((await dispatch(tcp(2))).port, 12002);
  assert.equal(identify.mock.callCount(), 1);
  assert.equal(events.at(-1).sourceID, id);
  assert.equal(events.at(-1).ruleID, '1');
  const preview = fixture(t, [], settings, { preview: true });
  assert.equal((await preview.dispatch({ host: '192.0.2.2', port: 443, process: 'Other', srcPort: 52000 })).action, 'reject');
  assert.equal((await preview.dispatch({ host: '192.0.2.2', port: 443, process: 'Other', srcPort: 51000 })).entryID, 'a');
  const invalid = subscription(t, [['MATCH', '', 'Missing']], { Missing: 'unknown' });
  assert.throws(() => createDecider({ ...config, subscriptionsPath: invalid.subscriptionsPath }));
});

test('subscription DNS classification is opt-in and direct uses the same answer; preview never resolves', async (t) => {
  const rules = [['IP-CIDR', '203.0.113.0/24', 'DIRECT']];
  const mapping = { DIRECT: 'direct' };
  const { subscriptionsPath } = subscription(t, rules, mapping, true);
  const resolve = t.mock.fn(async () => ['203.0.113.9']);
  const preview = fixture(t, [], { subscriptionsPath }, { preview: true, resolve });
  assert.equal((await preview.dispatch({ host: 'app.test', port: 443 })).reason, 'resolution_required');
  const invalid = subscription(t, rules, mapping);
  assert.throws(() => createDecider({ ...config, subscriptionsPath: invalid.subscriptionsPath }),
    { reason: 'subscription_invalid' });
  const noResolve = subscription(t, [[...rules[0], true]], mapping);
  const off = fixture(t, [], { subscriptionsPath: noResolve.subscriptionsPath }, { resolve });
  const untouched = await off.dispatch(tcp(1, await dns(off.dispatch, 'app.test')));
  assert.equal(untouched.action, 'proxy');
  assert.equal(untouched.target, 'app.test');
  assert.equal(resolve.mock.callCount(), 0);
  const on = fixture(t, [], { subscriptionsPath }, { resolve });
  const direct = await on.dispatch(tcp(2, await dns(on.dispatch, 'app.test')));
  assert.deepEqual(direct, { id: 2, action: 'direct', target: '203.0.113.9' });
  assert.equal(resolve.mock.callCount(), 1);
});

test('native rule, subscription, then recommended data select the same path in preview and dispatch', async (t) => {
  const { id, subscriptionsPath } = subscription(t, [['DST-PORT', '8000', 'Service']], { Service: 'a' });
  const settings = { subscriptionsPath, domains: ['openai.com'],
    recommended: { enabled: true, path: join(subscriptionsPath, '..', 'recommended.json'),
      proxy: 'a', stable: 'b', blockAds: false } };
  const policy = [rule('port', '9000', 'a')];
  const live = fixture(t, policy, settings);
  const preview = fixture(t, policy, settings, { preview: true });
  const host = 'api.openai.com';
  const addr = await dns(live.dispatch, host);
  for (const [port, entryID, sourceID] of [[9000, 'a', undefined], [8000, 'a', id], [443, 'b', 'recommended']]) {
    const plan = await preview.dispatch({ host, port });
    const reply = await live.dispatch(tcp(port, addr, port));
    assert.equal(reply.action, 'proxy');
    assert.equal(reply.target, host);
    assert.equal(plan.entryID, entryID);
    assert.equal(plan.sourceID, sourceID);
    assert.deepEqual(live.events.at(-1), { ...plan, event: 'decision', id: port });
  }
});
