'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const net = require('node:net');
const os = require('node:os');
const path = require('node:path');
const readline = require('node:readline');
const { once } = require('node:events');
const { fork, spawn } = require('node:child_process');
const { setTimeout: delay } = require('node:timers/promises');
const { launch, command } = require('../src/control/supervisor.js');
const { preflight } = require('../src/control/preflight.js');
const { runCommand } = require('../src/control/uu.js');
const { CA_FILE, TOKEN_TEXT, childEnv, serverArgs } = require('./fixtures/tls.js');

const LIMIT_MS = 10_000;

function alive(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
}

async function until(check, message) {
  const deadline = performance.now() + LIMIT_MS;
  for (;;) {
    const result = await check();
    if (result) return result;
    if (performance.now() > deadline) assert.fail(message);
    await delay(20);
  }
}

/** 独立的状态目录、组件替身和线路配置。script 改写替身的行为。 */
function fixture(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'tunnel-uu-'));
  const stateDir = path.join(root, 'state');
  const uuDir = path.join(stateDir, 'uu');
  const helper = path.join(root, 'uu-client');
  const tokenFile = path.join(root, 'test.token');
  fs.mkdirSync(uuDir, { recursive: true });
  fs.writeFileSync(tokenFile, TOKEN_TEXT);
  fs.writeFileSync(helper, `#!/bin/sh\nexec '${process.execPath}' '${require.resolve('./fixtures/uu-helper.js')}' "$@"\n`, { mode: 0o755 });
  let script = {};
  const set = (changes) => {
    script = { ...script, ...changes };
    fs.writeFileSync(path.join(root, 'next.json'), JSON.stringify(script));
    fs.renameSync(path.join(root, 'next.json'), path.join(uuDir, 'script.json'));
  };
  /** 等运行中的替身采用新行为后再继续。 */
  const apply = async (changes) => {
    fs.rmSync(path.join(uuDir, 'applied'), { force: true });
    set(changes);
    await until(() => fs.existsSync(path.join(uuDir, 'applied')), '替身没有采用新行为');
  };
  const config = {
    listenHost: '127.0.0.1', listenPort: 0, serverName: 'localhost', caFile: CA_FILE, tokenFile,
    connectTimeoutMs: 5000, heartbeatTimeoutMs: 90000, stallTimeoutMs: 300000, maxConnections: 1024,
    uu: { helper, stateDir: uuDir, deviceID: 'linux-1', exitHost: '127.0.0.1', exitPort: 57723 },
  };
  const snapshot = () => command({ stateDir, action: 'snapshot' });
  const stop = (expected) => command({ stateDir, action: 'stop', expected });
  const start = async (options) => launch({
    stateDir, requestID: 'start', routeID: 'route', configRevision: 'v1', ...await preflight(config), ...options,
  });
  const helpers = () => fs.readFileSync(path.join(uuDir, 'runs'), 'utf8').trim().split('\n').map(Number);
  t.after(async () => {
    const current = await snapshot();
    if (current.state !== 'absent') await stop(current);
    fs.rmSync(root, { recursive: true });
  });
  return { root, stateDir, uuDir, helper, config, set, apply, snapshot, stop, start, helpers };
}

/** 真实出口与一个记录请求的网站。 */
async function exit(t) {
  const seen = [];
  const site = http.createServer((request, response) => {
    const { pathname } = new URL(request.url, 'http://site');
    seen.push(pathname);
    if (pathname === '/hold') response.write('held');
    else if (pathname === '/cut') response.write('part', () => response.destroy());
    else response.end('site');
  });
  site.listen(0, '127.0.0.1');
  await once(site, 'listening');
  const [entry, ...args] = serverArgs(0);
  const server = fork(entry, args, { env: childEnv({ SIMPLE_TUNNEL_SUPERVISED: '1' }), stdio: ['ignore', 'ignore', 'inherit', 'ipc'] });
  const [{ port }] = await once(server, 'message');
  t.after(async () => {
    site.closeAllConnections();
    site.close();
    server.disconnect();
    await once(server, 'exit');
  });
  return { seen, port, origin: `http://127.0.0.1:${site.address().port}` };
}

async function get(proxy, url) {
  const request = http.get({ host: '127.0.0.1', port: proxy, path: url, agent: false });
  const [response] = await once(request, 'response');
  let body = '';
  for await (const chunk of response) body += chunk;
  return { status: response.statusCode, body };
}

function probe(expected, stateDir, url) {
  const cases = [{ caseID: 'http', protocol: 'HTTP', url }, { caseID: 'connect', protocol: 'CONNECT', url: 'https://localhost:1/' },
    { caseID: 'socks', protocol: 'SOCKS5', url }];
  const progress = [];
  const result = command({
    stateDir, action: 'probe', expected, probe: { mode: 'full', probeID: 'check', deadlineMs: 5000, cases },
    onProgress: (item) => progress.push(item),
  });
  return result.then((data) => ({ results: data.results, progress }));
}

test('受管 UU 预检：先确认组件、设备和出口端点，错误指向能修复它的字段', async (t) => {
  const { config, helper, root, set, start } = fixture(t);
  assert.equal((await preflight(config)).uu.target, '127.0.0.1:57723');
  const reject = (uu, expected) => assert.rejects(preflight({ ...config, uu: { ...config.uu, ...uu } }), expected);
  await reject({ deviceID: ' ' }, { field: 'device' });
  await reject({ exitPort: 0 }, { field: 'exitHost' });
  await reject({ exitHost: 'a b' }, { field: 'exitHost' });
  await reject({ helper: path.join(root, 'absent') }, { code: 'ERR_UU_HELPER' });
  fs.writeFileSync(path.join(root, 'plain'), 'not a program', { mode: 0o755 });
  await reject({ helper: path.join(root, 'plain') }, { code: 'ERR_UU_HELPER' });
  fs.chmodSync(helper, 0o644);
  await reject({}, { code: 'ERR_UU_HELPER' });
  fs.chmodSync(helper, 0o755);
  set({ version: { control: 2 } });
  await assert.rejects(start(), { code: 'ERR_PROJECT', field: 'projectPath', capability: 'uu' });
  // 出口端点在另一台设备上，与本地监听同端口并不冲突。
  set({ version: {} });
  await preflight({ ...config, listenPort: 57723 });
});

test('受管 UU：客户端拨向组件分配的端点，状态随会话变化，停止后两个进程都已退出', async (t) => {
  const { set, start, stop, snapshot, helpers, config, stateDir } = fixture(t);
  const { port, origin, seen } = await exit(t);
  set({ forward: port });
  const live = await start();
  assert.equal(live.state, 'listening');
  assert.deepEqual(
    (({ session, identity, route, generation, problem }) => ({ session, identity, route, generation, problem }))(live.transport),
    { session: 'connected', identity: 'authorized', route: 'p2p', generation: 1, problem: undefined },
  );
  assert.deepEqual(await get(live.boundPort, `${origin}/one`), { status: 200, body: 'site' });

  // 会话中断：在途请求失败，实例和本地端点不变，恢复后只有新请求到达网站。
  const held = http.get({ host: '127.0.0.1', port: live.boundPort, path: `${origin}/hold`, agent: false });
  held.on('error', () => {});
  const [response] = await once(held, 'response');
  const broken = once(response, 'error');
  set({ session: 'reconnecting', error: { code: 'session_lost', message: '' } });
  await broken;
  const lost = await until(async () => {
    const current = await snapshot();
    return current.transport.session === 'reconnecting' && current;
  }, '未观察到会话中断');
  assert.equal(lost.runID, live.runID);
  assert.equal(lost.transport.problem, 'ERR_UU_SESSION_LOST');
  assert.ok(Date.parse(lost.transport.retryAt) > 0);
  assert.equal((await get(live.boundPort, `${origin}/lost`)).status, 502);
  set({ session: 'connected', error: null, route: 'relay' });
  const back = await until(async () => {
    const current = await snapshot();
    return current.transport.generation === 2 && current;
  }, '会话没有恢复');
  assert.equal((await get(live.boundPort, `${origin}/two`)).status, 200);
  assert.deepEqual(seen, ['/one', '/hold', '/two']);
  const events = back.events.filter((event) => event.source === 'uu');
  assert.deepEqual(events.map((event) => event.kind), ['uu.connected', 'uu.lost', 'uu.connected']);
  assert.equal(events[1].code, 'ERR_UU_SESSION_LOST');
  assert.match(events[2].message, /TURN/);
  const failed = back.events.filter((event) => event.source === 'client' && event.level !== 'INFO');
  assert.deepEqual(
    failed.map(({ kind, stage, code }) => [kind, stage, code]),
    [['tunnel.interrupted', 'UU', 'ERR_UU_SESSION_LOST'], ['tunnel.failed', 'UU', 'ERR_UU_SESSION_LOST']],
  );

  assert.equal((await stop(await snapshot())).state, 'absent');
  assert.equal(helpers().length, 1);
  assert.ok(![live.childPID, ...helpers()].some(alive));
  await until(() => !alive(live.pid), '监管者没有退出');
  assert.doesNotMatch(fs.readFileSync(path.join(stateDir, 'client.log'), 'utf8'), /ERR_UU_HELPER/);

  // 换成普通转发后不再有 UU 组件。
  delete config.uu;
  const plain = await launch({
    stateDir, requestID: 'plain', routeID: 'tcp', configRevision: 'v2',
    ...await preflight({ ...config, dialHost: '127.0.0.1', dialPort: port }),
  });
  assert.equal(plain.transport, undefined);
  assert.equal((await get(plain.boundPort, `${origin}/tcp`)).status, 200);
  assert.equal(helpers().length, 1);
});

test('受管 UU：控制快照只传映射诊断白名单，恢复后不沿用旧失败', async (t) => {
  const { set, apply, start, snapshot } = fixture(t);
  const privateText = 'synthetic-private-field';
  const channels = {
    stage: 'ready', control_ack: true, file_ack: true, control_received: true, tool_status: false,
    syn_written: 2, ack_received: 1, ignored: 0, invalid: 1, payload: privateText,
  };
  const mapping = {
    syn_queued: 2, ack_matched: 0, ack_rejected: 0, remote_timeouts: 0, ack_unmatched: 1, malformed: 1,
    waiting_timeouts: 0, ack_timeouts: 2, cancelled: 0, first_failure: 'malformed', last_failure: 'ack_timeout',
    last_target_failure: 'ack_timeout', key: privateText,
  };
  const streams = { mapping, opened: 0, failed: 2, bytes_sent: 0, bytes_received: 0, extra: privateText };
  set({ target_state: 'timeout', channels, streams });
  const first = await start();
  assert.equal(first.transport.problem, 'ERR_UU_TARGET_TIMEOUT');
  assert.equal(first.transport.targetState, 'timeout');
  assert.equal(first.transport.targetFailure, 'ack_timeout');
  assert.deepEqual(first.transport.channels, {
    stage: 'ready', controlAck: true, fileAck: true, controlReceived: true, toolStatus: false,
    synWritten: 2, ackReceived: 1, ignored: 0, invalid: 1,
  });
  assert.deepEqual(first.transport.mapping, {
    synQueued: 2, ackMatched: 0, ackRejected: 0, remoteTimeouts: 0, ackUnmatched: 1, malformed: 1,
    waitingTimeouts: 0, ackTimeouts: 2, cancelled: 0, firstFailure: 'malformed', lastFailure: 'ack_timeout',
    active: 0, opened: 0, failed: 2, bytesSent: 0, bytesReceived: 0,
  });
  assert.ok(!JSON.stringify(first).includes(privateText));
  await apply({ session: 'reconnecting', error: { code: 'session_lost' } });
  const down = await until(async () => {
    const current = await snapshot();
    return current.transport.session === 'reconnecting' && current;
  }, '未观察到会话重连');
  assert.equal(down.transport.targetState, undefined);
  assert.equal(down.transport.targetFailure, undefined);
  await apply({ session: 'connected', target_state: 'accepted', error: null,
    channels: { ...channels, stage: privateText, control_ack: privateText, invalid: -1 },
    streams: { ...streams, mapping: { ...mapping, first_failure: privateText, ack_matched: 1 } } });
  const restored = await until(async () => {
    const current = await snapshot();
    return current.transport.generation === 2 && current;
  }, '未观察到新会话');
  assert.equal(restored.transport.targetState, 'accepted');
  assert.equal(restored.transport.targetFailure, undefined);
  assert.equal(restored.transport.mapping.lastFailure, 'ack_timeout');
  assert.equal(restored.transport.mapping.ackMatched, 1);
  assert.equal(restored.transport.channels.invalid, undefined);
  assert.equal(restored.transport.problem, undefined);
  assert.ok(!JSON.stringify(restored).includes(privateText));
});

test('受管 UU：检查把外层原因归到 UU 阶段，内层 TLS 失败仍归内层', async (t) => {
  const { set, apply, start, stateDir } = fixture(t);
  const { port, origin, seen } = await exit(t);
  set({ forward: port, session: 'connecting', target_state: 'unknown' });
  const live = await start();
  const cases = [
    [{ route: 'unknown' }, 'UU', 'ERR_UU_CONNECTING', true],
    [{ error: { code: 'device_offline', message: '' } }, 'UU', 'ERR_UU_DEVICE_OFFLINE', true],
    [{ session: 'waiting_login', identity: 'expired', error: { code: 'login_required', message: '' } }, 'UU', 'ERR_UU_LOGIN_EXPIRED', false],
    [{ session: 'connected', identity: 'authorized', error: null, target_state: 'refused' }, 'UU', 'ERR_UU_TARGET_REFUSED', true],
    // 会话和目标连接都正常，但对端不是隧道服务。
    [{ target_state: 'accepted', forward: Number(new URL(origin).port) }, 'TCP/TLS', undefined, undefined],
  ];
  for (const [change, stage, code, retryable] of cases) {
    await apply(change);
    const { results, progress } = await probe(live, stateDir, `${origin}/probe`);
    for (const result of results) {
      assert.equal(result.stage, stage, JSON.stringify(result));
      if (code) assert.deepEqual([result.code, result.retryable], [code, retryable]);
      else assert.doesNotMatch(result.code, /UU/);
    }
    if (stage === 'UU') assert.ok(!progress.some((item) => item.stage === 'TCP/TLS'), code);
  }
  assert.deepEqual(seen, []);
  await apply({ forward: port });
  const { results } = await probe(live, stateDir, `${origin}/probe`);
  assert.deepEqual(results.map((result) => result.outcome), ['succeeded', 'failed', 'succeeded'], JSON.stringify(results));
  assert.equal(results[1].code, 'ERR_TARGET');
});

test('受管 UU：固定建链的进度、日志和结论同源，重连后仍使用原入口且不计业务', async (t) => {
  const { config, set, apply, start, snapshot, stateDir } = fixture(t);
  const { port, origin, seen } = await exit(t);
  config.fixedTarget = new URL(origin).host;
  set({ forward: port, session: 'reconnecting', error: { code: 'session_lost' } });
  const live = await start();
  async function check(probeID) {
    const progress = [];
    const { results } = await command({
      stateDir, action: 'probe', expected: live,
      probe: { mode: 'fixed', probeID, deadlineMs: 5000, cases: [{ caseID: 'fixed', protocol: 'TCP' }] },
      onProgress: (item) => progress.push(item),
    });
    const { events, metrics, runID, configRevision } = await snapshot();
    const steps = events.filter((event) => event.probeID === probeID && event.caseID === 'fixed');
    const stage = ({ stage, code }) => [stage, code];
    assert.deepEqual(steps.map(stage), progress.map(stage));
    assert.deepEqual(results, [progress.at(-1)]);
    assert.deepEqual([runID, configRevision], [live.runID, live.configRevision]);
    assert.deepEqual([metrics.activeCount, metrics.upBytes, metrics.downBytes], [0, 0, 0]);
    return results[0];
  }
  const failure = await check('lost');
  assert.deepEqual([failure.stage, failure.code], ['UU', 'ERR_UU_SESSION_LOST']);
  await apply({ session: 'connected', error: null, route: 'relay' });
  const recovered = await check('recovered');
  assert.deepEqual([recovered.stage, recovered.outcome], ['OPEN/RESULT', 'succeeded']);
  assert.deepEqual(seen, []);
});

test('受管 UU：只归因外层能造成的失败，已有结论不随会话变化改写', async (t) => {
  const { set, apply, start, snapshot, stateDir } = fixture(t);
  const { port, origin } = await exit(t);
  set({ forward: port });
  const live = await start();
  // 第一项由网站截断，会话在最后一项进行时才中断。
  const waiting = Promise.withResolvers();
  const checked = command({
    stateDir, action: 'probe', expected: live,
    probe: {
      mode: 'full', probeID: 'change', deadlineMs: 8000, cases: [
        { caseID: 'http', protocol: 'HTTP', url: `${origin}/cut` },
        { caseID: 'connect', protocol: 'CONNECT', url: 'https://localhost:1/' },
        { caseID: 'socks', protocol: 'SOCKS5', url: `${origin}/hold` },
      ],
    },
    onProgress: ({ caseID, stage }) => { if (caseID === 'socks' && stage === 'RESPONSE') waiting.resolve(); },
  });
  await waiting.promise;
  await apply({ session: 'reconnecting', error: { code: 'session_lost', message: '' } });
  const { results } = await checked;
  assert.deepEqual(results.map(({ stage, code }) => [stage, code]), [
    ['RESPONSE', 'ERR_INCOMPLETE_RESPONSE'], ['OPEN/RESULT', 'ERR_TARGET'], ['UU', 'ERR_UU_SESSION_LOST'],
  ]);

  // 应用自己放弃的请求还没有拨向组件。
  const client = net.connect(live.boundPort, '127.0.0.1');
  await once(client, 'connect');
  client.write('GET http://site/ HTTP/1.1\r\nHost:');
  await delay(100);
  client.resetAndDestroy();
  const rejected = await until(async () => {
    const { events } = await snapshot();
    return events.find((event) => event.kind === 'client.rejected');
  }, '没有记录被放弃的请求');
  assert.deepEqual([rejected.stage, rejected.code], ['LOCAL', 'ECONNRESET']);
});

test('受管 UU：客户端异常只重启客户端，组件异常则连同端点一起换新', { timeout: 30_000 }, async (t) => {
  const { set, start, snapshot, helpers, stop, helper, stateDir } = fixture(t);
  const { port, origin, seen } = await exit(t);
  set({ forward: port });
  const first = await start();
  process.kill(first.childPID, 'SIGKILL');
  const again = (previous) => until(async () => {
    const current = await snapshot();
    return current.state === 'listening' && current.runID !== previous.runID && current;
  }, '没有自动恢复');
  const second = await again(first);
  assert.equal(helpers().length, 1);
  assert.equal(second.transport.generation, 1);
  assert.equal((await get(second.boundPort, `${origin}/worker`)).status, 200);

  set({ crash: 1 });
  const down = await until(async () => {
    const current = await snapshot();
    return current.state === 'backoff' && current;
  }, '未观察到组件退出');
  assert.equal(down.transport, undefined);
  assert.ok(!alive(second.childPID));
  set({ crash: 0 });
  const third = await again(second);
  assert.equal(helpers().length, 2);
  assert.equal(third.supervisorID, first.supervisorID);
  assert.equal((await get(third.boundPort, `${origin}/helper`)).status, 200);
  assert.deepEqual(seen, ['/worker', '/helper']);
  assert.ok(third.events.some((event) => event.kind === 'uu.exited' && event.code === 'ERR_UU_HELPER'));

  // 应用包被移走后无法再拉起组件，日志写明系统给出的原因。退避等待期间也能停止。
  fs.renameSync(helper, `${helper}.moved`);
  set({ crash: 1 });
  await until(() => /UU 传输退出（spawn .* ENOENT）/.test(fs.readFileSync(path.join(stateDir, 'client.log'), 'utf8')),
    '日志没有写明组件为何无法启动');
  const waiting = await until(async () => {
    const current = await snapshot();
    return current.state === 'backoff' && current;
  }, '未观察到再次退出');
  assert.equal((await stop(waiting)).state, 'absent');
  await delay(200);
  assert.equal(helpers().length, 2);
});

test('受管 UU：启动失败带回组件给出的原因，取消和失败都不留下进程', async (t) => {
  const { set, start, snapshot, helpers, config } = fixture(t);
  set({ fail: 'already_running' });
  await assert.rejects(start(), { code: 'ERR_UU_ALREADY_RUNNING' });
  set({ fail: undefined, hang: true });
  const controller = new AbortController();
  const starting = start({ signal: controller.signal });
  await until(() => helpers().length === 2, '组件没有启动');
  controller.abort();
  await assert.rejects(starting, { code: 'ABORT_ERR' });
  const busy = net.createServer().listen(0, '127.0.0.1');
  await once(busy, 'listening');
  t.after(() => busy.close());
  set({ hang: false });
  // 本地端口被占用时，先启动的组件也要收回。
  config.listenPort = busy.address().port;
  await assert.rejects(start(), { code: 'EADDRINUSE' });
  assert.equal((await snapshot()).state, 'absent');
  assert.equal(helpers().length, 3);
  assert.ok(!helpers().some(alive));
});

test('受管 UU：监管者被强制结束时，客户端和组件随之退出', async (t) => {
  const { start, helpers, stateDir } = fixture(t);
  const live = await start();
  process.kill(live.pid, 'SIGKILL');
  await until(() => ![live.childPID, ...helpers()].some(alive), '有进程在监管者之后继续运行');
  fs.rmSync(path.join(stateDir, 'client.pid'));
});

test('受管 UU：组件拒不退出时，停止请求等到强制结束后才应答', { timeout: 15_000 }, async (t) => {
  const { set, start, stop, helpers } = fixture(t);
  set({ stubborn: true });
  const live = await start();
  const started = performance.now();
  assert.equal((await stop(live)).state, 'absent');
  assert.ok(performance.now() - started >= 4900);
  assert.ok(![live.childPID, ...helpers()].some(alive));
});

test('组件命令超过本地期限时按命令说明，不当作组件损坏', async (t) => {
  const { helper, uuDir } = fixture(t);
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const overdue = async (command) => {
    const running = runCommand({ helper, stateDir: uuDir, command });
    t.mock.timers.tick(305_000);
    return running.catch((err) => err.code);
  };
  assert.equal(await overdue('login'), 'ERR_UU_LOGIN_TIMEOUT');
  assert.equal(await overdue('devices'), 'ERR_UU_SERVICE_UNREACHABLE');
  assert.equal(await overdue('version'), 'ERR_UU_HELPER');
  t.mock.timers.reset();
});

test('桌面适配：登录、设备列表和退出登录经由控制桥，取消要等组件退出', async (t) => {
  const { stateDir, uuDir, helper, set } = fixture(t);
  const bridge = spawn(process.execPath, [path.resolve('desktop.js'), '--state-dir', stateDir], {
    env: childEnv(), stdio: ['pipe', 'pipe', 'inherit'],
  });
  t.after(async () => {
    bridge.stdin.end();
    await once(bridge, 'close');
  });
  const lines = readline.createInterface({ input: bridge.stdout })[Symbol.asyncIterator]();
  const send = (requestID, action, uu) => bridge.stdin.write(JSON.stringify({
    requestID, action, uu: { ...uu, helper, stateDir: uuDir },
  }) + '\n');
  const next = async () => JSON.parse((await lines.next()).value);

  send('runtime', 'runtime');
  assert.equal((await next()).data.version, process.versions.node);
  send('devices', 'uu', { command: 'devices' });
  assert.deepEqual((await next()).data.devices.map((device) => device.id), ['linux-1', 'linux-2']);

  send('login', 'uu', { command: 'login' });
  const { progress } = await next();
  assert.equal(progress.modules.length, progress.width ** 2);
  bridge.stdin.write(JSON.stringify({ requestID: 'login', action: 'cancel' }) + '\n');
  assert.equal((await next()).outcome, 'cancelled');

  set({ scan: 'confirmed' });
  send('again', 'uu', { command: 'login' });
  assert.equal((await next()).progress.event, 'qr');
  assert.equal((await next()).progress.state, 'scanned');
  assert.deepEqual(await next(), { requestID: 'again', outcome: 'succeeded', data: { state: 'authorized' } });
  set({ fail: 'login_required' });
  send('denied', 'uu', { command: 'devices' });
  assert.equal((await next()).error.code, 'ERR_UU_LOGIN_REQUIRED');
  set({ fail: undefined });
  send('logout', 'uu', { command: 'logout' });
  assert.equal((await next()).data.state, 'login_required');
  send('unknown', 'uu', { command: 'run' });
  assert.equal((await next()).outcome, 'failed');
  // 二维码只经过管道。
  assert.ok(!fs.readdirSync(stateDir, { recursive: true }).some((name) => /log|events/.test(name)));
});
