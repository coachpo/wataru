'use strict';

const assert = require('node:assert/strict');
const { spawn } = require('node:child_process');
const { EventEmitter, once } = require('node:events');
const fs = require('node:fs');
const net = require('node:net');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');
const { setTimeout: delay, setImmediate: afterIO } = require('node:timers/promises');
const { checkCloudflare, cloudflareLogin } = require('../src/control/cloudflare.js');
const { createTransportPool } = require('../src/control/transports.js');

const host = '127.0.0.1';

function alive(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    assert.equal(error.code, 'ESRCH');
    return false;
  }
}

async function until(check) {
  const deadline = performance.now() + 10_000;
  while (!check()) {
    if (performance.now() > deadline) assert.fail('未收到组件预期的事件');
    await delay(20);
  }
}

function fixture(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'twinferry transport-'));
  const stateDir = path.join(root, 'Cloudflare Access');
  const uuDir = path.join(root, 'UU');
  for (const dir of [stateDir, uuDir]) fs.mkdirSync(dir);
  function program(name) {
    const helper = path.join(root, name);
    const source = require.resolve('./fixtures/' + name + '-helper.js');
    fs.writeFileSync(helper, '#!/bin/sh\nexec "' + process.execPath + '" "' + source + '" "$@"\n', { mode: 0o755 });
    return helper;
  }
  const cf = { helper: program('cloudflare'), hostname: 'exit.example.test', stateDir };
  const uu = { helper: program('uu'), deviceID: 'device-private-id', target: '127.0.0.1:57723', stateDir: uuDir, listenPort: 0 };
  const read = (file) => fs.existsSync(file) ? fs.readFileSync(file, 'utf8').trim().split('\n') : [];
  const runs = () => read(path.join(stateDir, 'runs.jsonl')).map((line) => JSON.parse(line));
  const helpers = () => read(path.join(uuDir, 'runs')).map(Number);
  function set(data, dir = stateDir) {
    const temp = path.join(dir, 'next.json');
    fs.writeFileSync(temp, JSON.stringify(data));
    fs.renameSync(temp, path.join(dir, 'script.json'));
  }
  const route = { id: 'cf', endpointID: 'exit', kind: 'cloudflare', cloudflare: cf };
  const states = [];
  const events = new EventEmitter();
  const pools = [];
  function start(routes = [route], options) {
    const pool = createTransportPool({ routes, ...options, onChange(rows) {
      states.push(rows);
      events.emit('change', rows);
    } });
    pools.push(pool);
    pool.start();
    const wait = async (check) => {
      const signal = AbortSignal.timeout(10_000);
      while (!check(...pool.snapshot())) await once(events, 'change', { signal });
      return pool.snapshot();
    };
    return { pool, wait };
  }
  t.after(async () => {
    for (const pool of pools) await pool.stop();
    fs.rmSync(root, { recursive: true });
  });
  return { cf, uu, route, set, runs, helpers, start, states };
}

async function send({ dialHost, dialPort }, message) {
  const socket = net.connect(dialPort, dialHost);
  socket.setTimeout(5000, () => socket.destroy(new Error('未收到回环响应')));
  const result = [];
  socket.on('data', (data) => result.push(data));
  socket.end(message);
  await once(socket, 'end');
  return Buffer.concat(result).toString();
}

test('Cloudflare 主机名预检拒绝非 DNS 地址，不允许借用其他程序或外部状态', async (t) => {
  const { cf, runs } = fixture(t);
  assert.deepEqual(await checkCloudflare(cf), {});
  for (const hostname of ['localhost', '1.2.3.4', '::1', 'user:pass@site.tld', 'site.tld:123',
    'https://site.tld', 'site.tld/path', 'site..tld', 'a_b.tld', '-hello.tld', 'x.' + 'a'.repeat(64)]) {
    await assert.rejects(checkCloudflare({ ...cf, hostname }), { code: 'ERR_CONFIG', field: 'hostname' });
  }
  for (const bad of [{ helper: process.execPath }, { helper: cf.helper + '-missing' }, { stateDir: '' }]) {
    await assert.rejects(checkCloudflare({ ...cf, ...bad }), { code: 'ERR_CLOUDFLARE_HELPER' });
  }
  assert.deepEqual(runs(), []);
});

test('Access 独立登录：只传应用地址、静默 JWT、区分授权失败和用户取消并等待进程退出', async (t) => {
  const { cf, set, runs } = fixture(t);
  const vars = ['TUNNEL_TOKEN', 'TUNNEL_TOKEN_FILE', 'TUNNEL_SERVICE_TOKEN_SECRET', 'HTTPS_PROXY'];
  const before = vars.map((key) => process.env[key]);
  for (const key of vars) process.env[key] = 'synthetic-only';
  t.after(() => vars.forEach((key, index) => {
    if (before[index] === undefined) delete process.env[key];
    else process.env[key] = before[index];
  }));
  assert.deepEqual(await cloudflareLogin(cf), {});
  assert.deepEqual(runs()[0].args, ['access', 'login', '--quiet', 'https://exit.example.test']);
  for (const [login, code] of [['denied', 'ERR_CLOUDFLARE_DENIED'], ['browser', 'ERR_CLOUDFLARE_BROWSER'],
    ['fail', 'ERR_CLOUDFLARE_LOGIN_FAILED']]) {
    set({ login });
    await assert.rejects(cloudflareLogin(cf), { code });
  }
  set({ login: 'hang' });
  const cancel = new AbortController();
  const result = assert.rejects(cloudflareLogin({ ...cf, signal: cancel.signal }), { code: 'ABORT_ERR' });
  await until(() => runs().some(({ login }) => login === 'hang'));
  cancel.abort();
  await result;
  await assert.rejects(cloudflareLogin({ ...cf, signal: cancel.signal }), { code: 'ABORT_ERR' });
  assert.equal(runs().length, 5);
  for (const { pid, parent } of runs()) assert.ok(!alive(pid) && !alive(parent));
});

test('组件隔离：同出口 UU、Cloudflare、通用 TCP 独立转发，UU 会话更换无需重启，重复状态目录不争抢', async (t) => {
  const { cf, uu, route, set, runs, helpers, start, states } = fixture(t);
  const external = net.createServer((socket) => socket.pipe(socket));
  external.listen(0, host);
  await once(external, 'listening');
  t.after(() => external.close());
  const forward = external.address().port;
  set({ forward }, uu.stateDir);
  const first = { id: 'u1', kind: 'uu', endpointID: 'exit', uu };
  const tcp = { id: 'tcp', endpointID: 'exit', kind: 'tcp', dialHost: host, dialPort: forward };
  const { pool, wait } = start([{ ...route, tokenFile: 'secret-path', dialPort: forward }, first, tcp,
    { ...first, id: 'u2', uu: { ...uu, deviceID: 'different' } }]);
  const [cloud, live, direct, duplicate] = await wait((a, b) => a.state === 'ready' && b.session === 'connected');
  assert.deepEqual([cloud, live, direct, duplicate].map((item) => item.componentGeneration), [1, 1, 1, 0]);
  assert.deepEqual(runs()[0].args, ['access', 'tcp', '--hostname', cf.hostname, '--url', '127.0.0.1:0']);
  assert.equal(cloud.dialHost, host);
  assert.equal(cloud.dialPort, runs()[0].port);
  assert.deepEqual(cloud.outside, [cf.hostname]);
  assert.deepEqual(direct.outside, [host]);
  assert.deepEqual(live.outside, [], '不能把 UU 携带的 Linux 侧目标当成本地外层地址');
  const [outside, oldUU] = await pool.refreshOutside();
  assert.deepEqual(outside.outside, [cf.hostname]);
  assert.deepEqual(oldUU.outside, []);
  assert.notEqual(cloud.dialPort, forward);
  assert.ok(!fs.existsSync(path.join(cf.stateDir, 'connections')), '本地就绪检查不应触发 Access 登录');
  assert.equal(live.path, 'p2p');
  assert.equal(duplicate.state, 'failed');
  assert.equal(duplicate.code, 'ERR_UU_ALREADY_RUNNING');
  for (const item of [cloud, live, direct]) assert.equal(await send(item, item.id), item.id);
  set({ forward, session: 'reconnecting', route: 'unknown', error: { code: 'session_lost' } }, uu.stateDir);
  await wait((_, b) => b.code === 'ERR_UU_SESSION_LOST');
  const reset = { stage: 'TCP/TLS', code: 'ECONNRESET', retryable: false };
  assert.deepEqual(await pool.explain('u1', reset), { stage: 'UU', code: 'ERR_UU_SESSION_LOST', retryable: true });
  const interrupted = { stage: 'RESPONSE', code: 'ERR_INCOMPLETE_RESPONSE', httpStatus: 200 };
  assert.deepEqual(await pool.explain('u1', interrupted), { ...interrupted, stage: 'UU', code: 'ERR_UU_SESSION_LOST' });
  assert.equal(await pool.explain('tcp', reset), reset);
  assert.equal(await pool.explain('cf', reset), reset);
  for (const report of [
    { ...reset, action: 'direct' }, { ...reset, stage: 'LOCAL' }, { ...reset, routeID: 'tcp' },
    { ...reset, code: 'ERR_TLS_CERT_ALTNAME_INVALID' }, { ...reset, stage: 'AUTH', code: 'ERR_TUNNEL_AUTH' },
    { ...reset, stage: 'OPEN/RESULT', code: 'ERR_TARGET', resultByte: 5 },
    { ...reset, stage: 'RESPONSE', code: 'ERR_HTTP_STATUS', httpStatus: 500 },
  ]) assert.equal(await pool.explain('u1', report), report);
  assert.equal(await send(cloud, 'unaffected'), 'unaffected');
  set({ forward, route: 'relay' }, uu.stateDir);
  const [, resumed] = await wait((_, b) => b.path === 'relay');
  assert.equal(resumed.generation, 2);
  assert.equal(resumed.componentGeneration, 1, '只重建会话，组件进程仍是同一代');
  assert.equal(resumed.dialPort, live.dialPort);
  assert.equal(await send(resumed, 'reconnected'), 'reconnected');
  assert.equal(helpers().length, 1);
  assert.doesNotMatch(JSON.stringify(states), /secret-path|device-private-id|Cloudflare Access/);
  await pool.stop();
  assert.ok(pool.snapshot().every(({ outside }) => outside.length === 0));
  assert.ok(!alive(runs()[0].pid) && !alive(helpers()[0]));
  assert.equal(await send(direct, 'external'), 'external');
});

test('Cloudflare 只上报可确认的 Access 提示，认证失败和外层连接失败分别记录；旧端点成功不清除新提示', async (t) => {
  const { start, states, set } = fixture(t);
  const { pool, wait } = start();
  const [ready] = await wait((a) => a.state === 'ready');
  assert.equal(ready.access, 'unknown');
  for (const [error, code] of [['login', 'ERR_CLOUDFLARE_LOGIN_REQUIRED'], ['browser', 'ERR_CLOUDFLARE_BROWSER'],
    ['denied', 'ERR_CLOUDFLARE_DENIED'], ['fail', 'ERR_CLOUDFLARE_CONNECT']]) {
    set({ error });
    await send(ready, 'trigger');
    const reset = { stage: 'TCP/TLS', code: 'ECONNRESET', retryable: true };
    assert.deepEqual(await pool.explain(ready.id, reset), { ...reset, code, retryable: error === 'fail' });
    const [current] = await wait((item) => item.code === code);
    if (error === 'login') assert.equal(current.access, 'loginRequired');
    if (error === 'denied') assert.equal(current.access, 'denied');
    for (const report of [
      { ...reset, action: 'direct' }, { ...reset, stage: 'LOCAL' }, { ...reset, routeID: 'other' },
      { ...reset, code: 'ERR_TLS_CERT_ALTNAME_INVALID' }, { ...reset, stage: 'AUTH', code: 'ERR_TUNNEL_AUTH' },
      { ...reset, stage: 'OPEN/RESULT', code: 'ERR_TARGET', resultByte: 5 },
      { ...reset, stage: 'RESPONSE', code: 'ERR_HTTP_STATUS', httpStatus: 403 },
      { ...reset, stage: 'RESPONSE' }, { ...reset, componentGeneration: 0 },
    ]) assert.equal(await pool.explain(ready.id, report), report);
  }
  pool.connected(ready.id, ready.dialPort + 1);
  assert.equal(pool.snapshot()[0].code, 'ERR_CLOUDFLARE_CONNECT');
  set({});
  assert.equal(await send(ready, 'fresh'), 'fresh');
  pool.connected(ready.id, ready.dialPort);
  assert.deepEqual(pool.snapshot(), [ready]);
  assert.doesNotMatch(JSON.stringify(states), /private-onetime-link|synthetic-secret-jwt/);
});

test('单线路进程崩溃退避，只替换该线路；切网触发重试，停止在途或退避组件后不再重启', async (t) => {
  const { start, route, uu, set, runs, helpers, states } = fixture(t);
  const { pool, wait } = start([route, { kind: 'uu', id: 'uu', uu, endpointID: 'exit' }], {
    restartDelayMs: 200, maxDelayMs: 1000,
  });
  await wait((a, b) => a.state === 'ready' && b.state === 'ready');
  process.kill(runs()[0].pid, 'SIGKILL');
  const [lost] = await wait((a) => a.state === 'backoff');
  assert.ok(!lost.dialPort && Date.parse(lost.retryAt) > 0);
  assert.equal(lost.code, 'ERR_CLOUDFLARE_HELPER');
  pool.networkChanged();
  const [replacement] = await wait((a) => a.state === 'ready');
  assert.equal(replacement.componentGeneration, 2);
  assert.equal(runs().length, 2);
  assert.equal(helpers().length, 1);
  assert.equal(await send(replacement, 'restarted'), 'restarted');
  set({ crash: true }, uu.stateDir);
  await wait((_, b) => b.state === 'backoff');
  const [, relaunched] = await wait((_, b) => b.state === 'ready');
  assert.equal(relaunched.componentGeneration, 2);
  assert.equal(helpers().length, 2);
  assert.equal(runs().length, 2);
  process.kill(runs()[1].pid, 'SIGKILL');
  await wait((a) => a.state === 'backoff');
  const stop = pool.stop();
  assert.equal(pool.stop(), stop);
  await stop;
  pool.networkChanged();
  assert.ok(states.at(-1).every((item) => item.state === 'stopped' && !item.dialPort));
  assert.ok([...helpers(), ...runs().map(({ pid }) => pid)].every((pid) => !alive(pid)));
});

test('未完成监听的 cloudflared 即使忽略 SIGTERM，停止也等到回收后才返回', async (t) => {
  const { set, runs, start } = fixture(t);
  set({ hang: true, stubborn: true });
  const { pool } = start();
  await until(() => runs()[0]?.pending);
  assert.equal(pool.snapshot()[0].state, 'starting');
  await pool.stop();
  assert.ok(!alive(runs()[0].pid));
});

test('多条 Access 线路各自分配监听；启动中取消不得留下进程或发布迟到端点', async (t) => {
  const { cf, route, start, runs } = fixture(t);
  const routes = [route, { ...route, id: 'alternate', cloudflare: { ...cf, hostname: 'other.example.test' } }];
  const { pool, wait } = start(routes);
  const [first, second] = await wait((a, b) => a.state === 'ready' && b.state === 'ready');
  assert.notEqual(first.dialPort, second.dialPort);
  assert.equal(first.dialPort, runs().find((item) => item.args.includes(cf.hostname)).port);
  assert.equal(second.dialPort, runs().find((item) => item.args.includes('other.example.test')).port);
  await pool.stop();
  const pending = start(routes).pool;
  await pending.stop();
  assert.ok(pending.snapshot().every(({ state, dialPort }) => state === 'stopped' && !dialPort));
  assert.ok(runs().every(({ pid, parent }) => !alive(pid) && !alive(parent)));
});

test('外层排除地址：切网原子替换，失败保留旧值，迟到结果不能进入新网络', async (t) => {
  const { cf, route, start, states } = fixture(t);
  const queries = [];
  t.mock.method(require('../src/control/cloudflare.js'), 'startCloudflare', (_, { onChange, onExit }) => {
    queueMicrotask(() => onChange({ port: 57725 }));
    return {
      outside() {
        const request = Promise.withResolvers();
        queries.push(request);
        return request.promise;
      },
      stop() { onExit(); },
    };
  });
  const other = { ...route, id: 'alternate', cloudflare: { ...cf, hostname: 'other.example.test' } };
  const { pool, wait } = start([route, other]);
  await wait((a, b) => a.state === 'ready' && b.state === 'ready');
  const initial = pool.refreshOutside();
  queries.shift().resolve(['192.0.2.10']);
  queries.shift().resolve(['2001:db8::1']);
  const original = await initial;
  const pending = pool.refreshOutside();
  const change = pool.networkChanged();
  const before = states.length;
  queries.shift().resolve(['192.0.2.99']);
  queries.shift().resolve(['2001:db8::99']);
  queries.shift().resolve(['192.0.2.11']);
  await afterIO();
  assert.deepEqual(pool.snapshot(), original);
  assert.equal(states.length, before);
  queries.shift().resolve(null);
  await change;
  const updated = pool.snapshot();
  assert.deepEqual(updated.map(({ outside }) => outside), [
    [cf.hostname, '192.0.2.11'], [other.cloudflare.hostname, '2001:db8::1'],
  ]);
  assert.deepEqual(await pending, updated);
  assert.deepEqual(states.slice(before), [updated]);
  const cleared = pool.networkChanged();
  queries.shift().resolve([]);
  queries.shift().resolve([]);
  await cleared;
  assert.deepEqual(pool.snapshot().map(({ outside }) => outside), [[cf.hostname], [other.cloudflare.hostname]]);
});

test('监管进程意外消失仍由专属 IPC 守卫回收监听进程', async (t) => {
  const { runs, route } = fixture(t);
  const owner = spawn(process.execPath, ['-e', [
    'const {createTransportPool} = require(process.argv[1]);',
    'const pool = createTransportPool({routes:[JSON.parse(process.argv[2])],',
    'onChange:([row]) => { if(row.state==="ready") process.send(row); }});',
    'pool.start();',
  ].join('\n'), require.resolve('../src/control/transports.js'), JSON.stringify(route)], {
    stdio: ['ignore', 'ignore', 'inherit', 'ipc'],
  });
  t.after(() => owner.kill('SIGKILL'));
  const [ready] = await once(owner, 'message', { signal: AbortSignal.timeout(10_000) });
  assert.equal(ready.dialPort, runs()[0].port);
  const exited = once(owner, 'exit');
  owner.kill('SIGKILL');
  await exited;
  await until(() => !alive(runs()[0].pid));
});

test('SIGKILL 单条线路的守卫：先确认自有监听进程已回收，再退避重启，不影响另一条线路', async (t) => {
  const { cf, route, start, runs, set } = fixture(t);
  set({ stubborn: true });
  const other = { ...route, id: 'alternate', cloudflare: { ...cf, hostname: 'other.example.test' } };
  const { pool, wait } = start([route, other], { restartDelayMs: 200 });
  const [first, second] = await wait((a, b) => a.state === 'ready' && b.state === 'ready');
  await until(() => runs().length === 2);
  const owned = runs().find((item) => item.port === first.dialPort);
  assert.ok(owned && owned.parent > 1 && owned.parent !== process.pid);
  process.kill(owned.parent, 'SIGKILL');
  const [lost] = await wait((a) => a.state === 'backoff');
  assert.equal(lost.code, 'ERR_CLOUDFLARE_HELPER');
  assert.equal(alive(owned.pid), false, '守卫退出后仍有旧监听进程');
  assert.equal(alive(-owned.parent), false, '自有进程组还没有回收');
  await assert.rejects(send(first, 'old'), { code: 'ECONNREFUSED' });
  assert.equal(await send(second, 'unaffected'), 'unaffected');
  set({});
  pool.networkChanged();
  const [replacement, otherAfter] = await wait((a) => a.state === 'ready');
  assert.equal(replacement.componentGeneration, first.componentGeneration + 1);
  assert.deepEqual(otherAfter, second);
  assert.equal(await send(replacement, 'new'), 'new');
  await pool.stop();
  assert.ok(runs().every(({ pid, parent }) => !alive(pid) && !alive(parent)));
});
