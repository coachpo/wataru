'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const net = require('node:net');
const os = require('node:os');
const path = require('node:path');
const { once, EventEmitter } = require('node:events');
const { fork, execFileSync } = require('node:child_process');
const { setTimeout: delay } = require('node:timers/promises');
const { launch, command } = require('../src/control/supervisor.js');
const { clearStale, connectControl, controlAddress } = require('../src/control/channel.js');
const { Journal } = require('../src/control/journal.js');
const { DesktopSession } = require('../src/control/session.js');
const { TOKEN_TEXT, clientArgs } = require('./fixtures/tls.js');

function fixture(t, directory = 'state directory '.repeat(8).trim()) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'tunnel-desktop-'));
  const stateDir = path.join(root, directory);
  const credentials = path.join(root, 'test.token');
  fs.writeFileSync(credentials, TOKEN_TEXT);
  const snapshot = (cursor) => command({ stateDir, action: 'snapshot', cursor });
  const stop = (expected) => command({ stateDir, action: 'stop', expected });
  const options = (port = 0, remote = 1) => ({
    stateDir, requestID: 'start-1', routeID: 'route-1', configRevision: 'v1',
    args: clientArgs(remote, port, ['--token-file', credentials]).slice(1),
  });
  t.after(async () => {
    try {
      const current = await snapshot();
      if (current.state !== 'absent') await stop(current);
    } finally {
      fs.rmSync(root, { recursive: true });
    }
  });
  return { stateDir, snapshot, stop, options };
}

async function until(snapshot, ready) {
  const deadline = performance.now() + 10_000;
  for (;;) {
    const current = await snapshot();
    if (ready(current)) return current;
    if (performance.now() > deadline) assert.fail('未观察到预期监管状态：' + current.state);
    await delay(20);
  }
}

function gatedSupervisor(pidFile, args = [], cwd) {
  const worker = fork(pidFile ? require.resolve('../daemon.js') : require.resolve('../src/control/supervisor.js'),
    pidFile ? ['--entry', require.resolve('../client.js'), '--pid-file', pidFile, ...args] : [], {
      cwd,
      execArgv: ['--require', require.resolve('./fixtures/desktop-pid-gate.js')],
      env: { ...process.env, TMPDIR: cwd ?? process.env.TMPDIR, TUNNEL_TEST_PID_FILE: pidFile },
      stdio: ['pipe', 'ignore', 'ignore', 'ipc', 'pipe'],
    });
  return { worker, paused: once(worker.stdio[4], 'data'), exit: once(worker, 'exit') };
}

test('桌面监管：超过 512 字节的状态路径可以清理失效 PID 并接管', { timeout: 10000 }, async (t) => {
  const nested = path.join(...Array(5).fill('state directory '.repeat(7).trim()));
  const { stateDir, options, snapshot, stop } = fixture(t, nested);
  fs.mkdirSync(stateDir, { recursive: true });
  const pidFile = path.join(stateDir, 'client.pid');
  fs.writeFileSync(pidFile, String(process.pid));
  execFileSync(process.execPath, ['daemon.js', '--entry', 'client.js', '--pid-file', pidFile, '--stop']);
  assert.deepEqual(fs.readdirSync(stateDir), []);

  fs.writeFileSync(pidFile, String(process.pid));
  const live = await launch(options());
  assert.equal((await snapshot()).supervisorID, live.supervisorID);
  assert.equal((await stop(live)).state, 'absent');
});

test('桌面监管：并发清理失效 PID 不覆盖新实例，清理者退出或崩溃后可重新启动', { timeout: 15000 }, async (t) => {
  for (const crash of [false, true]) {
    const { stateDir, options, stop, snapshot } = fixture(t);
    fs.mkdirSync(stateDir);
    const pidFile = path.join(stateDir, 'client.pid');
    fs.writeFileSync(pidFile, String(process.pid));
    // 命令行和桌面监管者可以从不同的工作目录和临时目录管理同一个 PID 文件。
    const { worker, paused, exit } = gatedSupervisor(pidFile, ['--stop'], stateDir);
    let unexpected;
    try {
      await paused;
      await assert.rejects(async () => { unexpected = await launch(options()); }, { unknown: true });
    } finally {
      if (unexpected) await stop(unexpected);
      if (crash) worker.kill('SIGKILL');
      else worker.stdin.end();
      await exit;
    }
    assert.ok(!fs.readdirSync(stateDir).some((file) => file.endsWith('.lock')));
    const live = await launch(options());
    assert.equal((await snapshot()).supervisorID, live.supervisorID);
    assert.equal((await stop(live)).state, 'absent');
  }
});

test('桌面监管：正常停机删 PID 前控制通道不能被当成失效', { timeout: 10000 }, async (t) => {
  const { stateDir, options } = fixture(t);
  fs.mkdirSync(stateDir);
  const pidFile = path.join(stateDir, 'client.pid');
  const { worker, paused, exit } = gatedSupervisor(pidFile, ['--detach', '--', ...options().args]);
  try {
    const [{ status }] = await once(worker, 'message');
    assert.match(status, /运行中/);
    worker.kill('SIGTERM');
    await paused;
    const socket = connectControl(pidFile, worker.pid);
    try {
      await once(socket, 'connect');
    } finally {
      socket.destroy();
    }
  } finally {
    worker.stdin.end();
    if (worker.connected) worker.disconnect();
    await exit;
  }
  assert.ok(!fs.existsSync(pidFile));
});

async function claim(owner, options) {
  owner.send(options);
  const [{ offer }] = await once(owner, 'message');
  owner.send({ accept: offer });
  const [{ data }] = await once(owner, 'message');
  assert.equal(data.state, 'listening');
  return data;
}

test('桌面监管：失效查询返回前 PID 被另一监管者复用，不能删除新控制通道', { timeout: 10000 }, async (t) => {
  const { stateDir, options, snapshot } = fixture(t);
  fs.mkdirSync(stateDir);
  const owner = fork(require.resolve('../src/control/supervisor.js'), [], { stdio: 'ignore' });
  const stopped = once(owner, 'exit');
  fs.writeFileSync(path.join(stateDir, 'client.pid'), String(owner.pid));
  const { worker, paused, exit } = gatedSupervisor();
  try {
    worker.send(options());
    await paused;
    const data = await claim(owner, { ...options(), requestID: 'owner' });
    worker.send({ release: true });
    const [{ error }] = await once(worker, 'message');
    assert.equal(error?.unknown, true);
    assert.equal((await snapshot()).supervisorID, data.supervisorID);
  } finally {
    if (worker.connected) worker.disconnect();
    await exit;
    owner.kill('SIGTERM');
    await stopped;
  }
});

function leaveStaleSocket(stateDir, pid) {
  const address = controlAddress(pid);
  // 退出时不执行 server.close()，模拟监管者中断后遗留的 Unix socket。
  execFileSync(process.execPath, ['-e', `
    require('node:net').createServer().listen(process.argv[1], () => process.exit(0));
  `, address], { cwd: stateDir });
  const file = path.join(stateDir, address);
  assert.ok(fs.lstatSync(file).isSocket());
  return file;
}

for (const existed of process.platform === 'win32' ? [false] : [false, true]) {
  test(`跨角色监管：失效通道${existed ? '被替换' : '原本不存在'}时保留复用 PID 的新客户端`, { timeout: 10000 }, async (t) => {
    const { stateDir, options, snapshot, stop } = fixture(t);
    fs.mkdirSync(stateDir);
    const owner = fork(require.resolve('../src/control/supervisor.js'), [], { stdio: 'ignore' });
    const stopped = once(owner, 'exit');
    try {
      const file = path.join(stateDir, 'server.pid');
      fs.writeFileSync(file, String(owner.pid));
      const socket = existed && leaveStaleSocket(stateDir, owner.pid);
      let live;
      await clearStale(file, owner.pid, async () => {
        await assert.rejects(once(connectControl(file, owner.pid), 'connect'), {
          code: existed ? 'ECONNREFUSED' : 'ENOENT',
        });
        // 旧查询完成后、清理前，另一角色已在同目录的 client.pid 中完成认领。
        if (existed) fs.renameSync(socket, socket + '.old');
        live = await claim(owner, options());
        return null;
      });
      assert.ok(!fs.existsSync(file));
      assert.equal((await snapshot()).supervisorID, live.supervisorID);
      assert.equal((await stop(live)).state, 'absent');
    } finally {
      if (owner.exitCode === null && owner.signalCode === null) owner.kill('SIGTERM');
      await stopped;
    }
  });
}

if (process.platform !== 'win32') {
  test('跨角色监管：两个失效记录不能同时清理同一个 Unix socket', async (t) => {
    const { stateDir } = fixture(t);
    fs.mkdirSync(stateDir);
    const client = path.join(stateDir, 'client.pid');
    const server = path.join(stateDir, 'server.pid');
    for (const file of [client, server]) fs.writeFileSync(file, String(process.pid));
    const socket = leaveStaleSocket(stateDir, process.pid);
    await clearStale(server, process.pid, async () => {
      await assert.rejects(clearStale(client, process.pid, () => null), /正在清理/);
      assert.ok(fs.lstatSync(socket).isSocket());
      return null;
    });
    assert.deepEqual(fs.readdirSync(stateDir), ['client.pid']);
    await clearStale(client, process.pid, () => null);
    assert.deepEqual(fs.readdirSync(stateDir), []);
  });
}

test('桌面监管：最后一次通道复核期间替换文件或更新 PID，保留新记录', async (t) => {
  const { stateDir } = fixture(t);
  fs.mkdirSync(stateDir);
  const file = path.join(stateDir, 'client.pid');
  for (const next of [process.pid, process.pid + 1]) {
    fs.writeFileSync(file, String(process.pid));
    await assert.rejects(clearStale(file, process.pid, () => {
      if (next === process.pid) fs.unlinkSync(file);
      fs.writeFileSync(file, String(next));
      return null;
    }), /监管状态已变化/);
    assert.equal(fs.readFileSync(file, 'utf8'), String(next));
    assert.deepEqual(fs.readdirSync(stateDir), ['client.pid']);
  }
});

test('桌面监管：失效查询期间父 IPC 断开不能转为独立的 CLI 监听', { timeout: 10000 }, async (t) => {
  const { stateDir, options, snapshot } = fixture(t);
  fs.mkdirSync(stateDir);
  const pidFile = path.join(stateDir, 'client.pid');
  fs.writeFileSync(pidFile, String(process.pid));
  const { worker, paused, exit } = gatedSupervisor();
  worker.send(options());
  await paused;
  worker.disconnect();
  const [code] = await exit;
  try {
    assert.notEqual(code, 0);
    assert.equal((await snapshot()).state, 'absent');
  } finally {
    execFileSync(process.execPath, ['daemon.js', '--entry', 'client.js', '--pid-file', pidFile, '--stop']);
  }
});

test('桌面监管：并发查询长路径不串实例，停止核对版本，事件支持增量和停机后查看', async (t) => {
  const cwd = process.cwd();
  const a = fixture(t);
  const b = fixture(t);
  assert.equal((await a.snapshot()).state, 'absent');
  const [first, second] = await Promise.all([launch(a.options()), launch(b.options())]);
  assert.notEqual(first.supervisorID, second.supervisorID);
  assert.equal(first.state, 'listening');
  assert.equal(first.boundAddress, '127.0.0.1');
  assert.equal(first.boundFamily, 'IPv4');
  assert.equal(first.metrics.activeCount, 0);
  assert.ok(first.boundPort > 0);
  assert.notEqual(first.boundPort, second.boundPort);
  assert.ok(first.events.some((e) => e.kind === 'service.listening'));
  assert.ok(!JSON.stringify(first).includes(TOKEN_TEXT));
  const results = Promise.all([a.snapshot(first.cursor), b.snapshot(second.cursor)]);
  assert.equal(process.cwd(), cwd);
  const [current, other] = await results;
  assert.equal(process.cwd(), cwd);
  assert.equal(current.runID, first.runID);
  assert.deepEqual(current.events, []);
  assert.equal(current.metrics.activeCount, 0);
  assert.equal(other.runID, second.runID);
  await assert.rejects(a.stop(second), { code: 'ERR_CONFLICT' });
  await assert.rejects(a.stop({ ...first, configRevision: 'another' }), { code: 'ERR_CONFLICT' });
  await assert.rejects(launch(a.options()));
  assert.equal((await a.snapshot()).runID, first.runID);
  const stopped = await a.stop(first);
  assert.equal(stopped.state, 'absent');
  const read = await a.snapshot(current.cursor);
  assert.equal(read.gap, false);
  assert.equal(read.events.at(-1).kind, 'service.stopped');
  assert.deepEqual((await a.snapshot(read.cursor)).events, []);
  assert.equal((await b.snapshot()).runID, second.runID);
});

test('桌面监管：已就绪后退避，迟到的停止请求不能关闭新一轮客户端', { timeout: 20000 }, async (t) => {
  const { snapshot, stop, options } = fixture(t);
  const first = await launch(options());
  // 仅本测试刚在隔离环境内创建并核对过的角色。
  process.kill(first.childPID, 'SIGKILL');
  const waiting = await until(snapshot, (state) => state.state === 'backoff');
  assert.equal(waiting.routeID, first.routeID);
  assert.equal(waiting.configRevision, first.configRevision);
  assert.equal(waiting.restartCount, 1);
  assert.equal(waiting.lastExit.signal, 'SIGKILL');
  assert.ok(Number.isFinite(Date.parse(waiting.retryAt)));
  assert.equal(waiting.boundPort, undefined);
  const next = await until(snapshot, (state) => state.state === 'listening');
  assert.notEqual(next.runID, first.runID);
  assert.equal(next.supervisorID, first.supervisorID);
  await assert.rejects(stop(first), { code: 'ERR_CONFLICT' });
  await assert.rejects(stop(waiting), { code: 'ERR_CONFLICT' });
  assert.equal((await snapshot()).runID, next.runID);
  process.kill(next.childPID, 'SIGKILL');
  const again = await until(snapshot, (state) => state.state === 'backoff');
  await assert.rejects(stop(waiting), { code: 'ERR_CONFLICT' });
  assert.equal((await stop(again)).state, 'absent');
});

test('桌面监管：只有已认领的监管者在自动重拉时接受同代停止', (t) => {
  const { stateDir, options } = fixture(t);
  fs.mkdirSync(stateDir);
  const entry = path.resolve('client.js');
  const pidFile = path.join(stateDir, 'client.pid');
  const session = new DesktopSession({ pidFile, entry }, options());
  const request = (expected) => {
    let response;
    session.receive({ end(text) { response = JSON.parse(text); } },
      JSON.stringify({ action: 'stop', expected, entry, pidFile }), () => { response = 'accepted'; });
    return response;
  };
  session.started(new EventEmitter());
  assert.equal(request(session.snapshot()).error.code, 'ERR_CONFLICT');
  session.listening({ boundAddress: '127.0.0.1', boundFamily: 'IPv4', port: 57724 });
  session.exited(1, null);
  session.retry(1000, 1);
  const waiting = session.snapshot();
  session.started(new EventEmitter());
  assert.equal(request(waiting).error.code, 'ERR_CONFLICT');
  assert.equal(request(session.snapshot()), 'accepted');
  session.stopped();
});

test('桌面监管：首次监听失败保留错误码且不自动重启', async (t) => {
  const busy = net.createServer();
  busy.listen(0, '127.0.0.1');
  await once(busy, 'listening');
  t.after(() => busy.close());
  const { snapshot, options } = fixture(t);
  await assert.rejects(launch(options(busy.address().port)), { code: 'EADDRINUSE' });
  const current = await snapshot();
  assert.equal(current.state, 'absent');
  assert.ok(current.events.some((e) => e.code === 'EADDRINUSE'));
  assert.ok(!current.events.some((e) => e.kind === 'service.restarting'));
});

test('桌面监管：取消启动或认领前断开时不遗留实例', { timeout: 10000 }, async (t) => {
  const { stateDir, options, snapshot } = fixture(t);
  const controller = new AbortController();
  const result = launch({ ...options(), signal: controller.signal });
  controller.abort();
  await assert.rejects(result, { code: 'ABORT_ERR' });
  assert.equal((await snapshot()).state, 'absent');

  const starter = fork(require.resolve('../src/control/supervisor.js'), [], { stdio: 'ignore' });
  const exit = once(starter, 'exit');
  const ready = once(starter, 'message');
  starter.send(options());
  const [{ offer }] = await ready;
  const pending = await snapshot();
  assert.equal(pending.runID, offer.runID);
  assert.equal(pending.state, 'starting');
  assert.equal(pending.boundPort, undefined);
  assert.ok(!pending.events.some((event) => event.kind === 'service.listening'));
  starter.disconnect();
  await exit;
  assert.equal((await snapshot()).state, 'absent');
  assert.ok(!fs.existsSync(path.join(stateDir, 'client.pid')));
});

test('桌面监管：初次监听后、认领前角色退出或认领代次错误，不能发布成功或自动拉起', { timeout: 10000 }, async (t) => {
  for (const exitFirst of [true, false]) {
    const { stateDir, options, snapshot } = fixture(t);
    fs.mkdirSync(stateDir);
    const starter = fork(require.resolve('../src/control/supervisor.js'), [], { stdio: 'ignore' });
    const exit = once(starter, 'exit');
    const ready = once(starter, 'message');
    starter.send(options());
    const [{ offer }] = await ready;
    const pending = await snapshot();
    assert.equal(pending.supervisorID, offer.supervisorID);
    assert.equal(pending.runID, offer.runID);
    assert.equal(pending.state, 'starting');
    const reply = once(starter, 'message');
    if (exitFirst) process.kill(pending.childPID, 'SIGKILL');
    else offer.runID = 'wrong-generation';
    starter.send({ accept: offer }, () => {});
    const [{ data, error }] = await reply;
    assert.equal(data, undefined);
    assert.equal(error.unknown, true);
    await exit;
    const current = await snapshot();
    assert.equal(current.state, 'absent');
    assert.ok(!current.events.some((event) => ['service.listening', 'service.restarting'].includes(event.kind)));
  }
});

test('桌面监管：认领已送达但首次采样前角色退出，启动调用方收到未知而非成功', { timeout: 10000 }, async (t) => {
  const { stateDir, options, snapshot } = fixture(t);
  // 只在本测试派生的角色内，在收到监管者的第一条消息、尚未发回应答时终止。
  const gate = path.join(path.dirname(stateDir), 'exit-on-claim.js');
  fs.writeFileSync(gate, `
    if (process.env.SIMPLE_TUNNEL_DESKTOP === '1') {
      process.once('message', () => process.exit(44));
    }
  `);
  const previous = process.env.NODE_OPTIONS;
  try {
    process.env.NODE_OPTIONS = '--require=' + gate;
    await assert.rejects(launch(options()), { code: 'ERR_STARTUP', unknown: true });
  } finally {
    if (previous === undefined) delete process.env.NODE_OPTIONS;
    else process.env.NODE_OPTIONS = previous;
  }
  const view = await snapshot();
  assert.equal(view.state, 'absent');
  assert.ok(view.events.some((event) => event.kind === 'service.exited'));
  assert.ok(!view.events.some((event) => event.kind === 'service.listening'));
});

test('桌面监管：控制通道中断取消本次检查，退回独立事件，仍可继续查询和停止', { timeout: 15000 }, async (t) => {
  const stalled = net.createServer((socket) => socket.resume());
  stalled.listen(0, '127.0.0.1');
  await once(stalled, 'listening');
  t.after(() => stalled.close());
  const { stateDir, options, snapshot } = fixture(t);
  const ready = await launch(options(0, stalled.address().port));
  const probe = {
    mode: 'quick', probeID: 'probe-1',
    cases: [{ caseID: 'connect-1', protocol: 'CONNECT', url: 'https://example.test/' }],
  };
  const connected = once(stalled, 'connection');
  const controller = new AbortController();
  const progress = [];
  const running = command({
    stateDir, action: 'probe', expected: ready, probe, signal: controller.signal,
    onProgress: (item) => progress.push(item),
  });
  const [remote] = await connected;
  const finished = once(remote, 'close');
  assert.equal((await snapshot()).metrics.activeCount, 0);
  controller.abort();
  await assert.rejects(running, { code: 'ABORT_ERR' });
  await finished;
  const current = await until(snapshot, (state) => state.events.some((item) => item.kind === 'probe.cancelled'));
  assert.equal(current.runID, ready.runID);
  const event = current.events.find((item) => item.kind === 'probe.cancelled');
  assert.equal(event.probeID, probe.probeID);
  assert.equal(event.caseID, 'connect-1');
  assert.ok(progress.some((item) => item.stage === 'TCP/TLS'));
  const result = await command({ stateDir, action: 'probe', expected: ready, probe: { ...probe, probeID: 'next', deadlineMs: 200 } });
  assert.equal(result.results[0].code, 'ETIMEDOUT');
  assert.equal(result.results[0].caseID, 'connect-1');
});

test('桌面监管：普通 CLI 监管不接受桌面指令', async (t) => {
  const { stateDir, options, snapshot } = fixture(t);
  fs.mkdirSync(stateDir);
  const args = ['daemon.js', '--entry', 'client.js', '--pid-file', path.join(stateDir, 'client.pid')];
  execFileSync(process.execPath, [...args, '--log', path.join(stateDir, 'client.log'), '--detach', '--', ...options().args]);
  try {
    await assert.rejects(snapshot(), { unknown: true });
    assert.match(execFileSync(process.execPath, [...args, '--status'], { encoding: 'utf8' }), /运行中/);
  } finally {
    execFileSync(process.execPath, [...args, '--stop']);
  }
});

test('桌面监管：无法辨识的监管应答不是未启动，不清 PID', async (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'tunnel-control-'));
  const pidFile = path.join(dir, 'client.pid');
  fs.writeFileSync(pidFile, String(process.pid));
  const { controlAddress } = require('../src/control/channel.js');
  const address = controlAddress(process.pid);
  const server = net.createServer((socket) => socket.once('data', () => socket.end('null\n')));
  t.after(() => {
    server.close();
    fs.rmSync(dir, { recursive: true });
  });
  server.listen(process.platform === 'win32' ? address : path.join(dir, address));
  await once(server, 'listening');
  await assert.rejects(command({ stateDir: dir, action: 'snapshot' }), { unknown: true });
  assert.equal(fs.readFileSync(pidFile, 'utf8'), String(process.pid));
});

test('桌面日志：慢读时有界且游标揭示缺失，不重复送达跨监管事件', (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'tunnel-journal-'));
  t.after(() => fs.rmSync(dir, { recursive: true }));
  const log = new Journal(dir);
  for (let seq = 1; seq <= 1200; seq++) log.append({ supervisorID: 'first', seq });
  log.flush();
  const items = log.read({ supervisorID: 'first', seq: 100 });
  assert.equal(items.events.length, 1024);
  assert.equal(items.gap, true);
  assert.equal(items.gapCount, 76);
  log.append({ supervisorID: 'next', seq: 1 });
  log.flush();
  const next = new Journal(dir).read(items.cursor);
  assert.equal(next.gap, false);
  assert.deepEqual(next.events, [{ supervisorID: 'next', seq: 1 }]);
});

test('桌面日志：意外中断写入的尾行不覆盖有效记录，不吞掉新实例的事件', (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'tunnel-journal-'));
  t.after(() => fs.rmSync(dir, { recursive: true }));
  const old = { supervisorID: 'old', seq: 1 };
  const fresh = { supervisorID: 'new', seq: 1 };
  fs.writeFileSync(path.join(dir, 'client.events.ndjson'), JSON.stringify(old) + '\n{"supervisorID":"old');
  const log = new Journal(dir);
  log.append(fresh);
  log.flush();
  const recovered = new Journal(dir).read();
  assert.ok(recovered.journalError);
  assert.deepEqual(recovered.events, [old, fresh]);
});

test('桌面日志：整窗实时记录尚未刷盘时，停机查询不回退游标，下一监管者仍从首条接收', async (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'tunnel-journal-'));
  t.after(() => fs.rmSync(dir, { recursive: true }));
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const disk = new Journal(dir);
  for (let seq = 1; seq <= 1024; seq++) disk.append({ supervisorID: 'A', seq });
  disk.flush();
  const live = new Journal(dir);
  for (let seq = 1; seq <= 1024; seq++) live.append({ supervisorID: 'B', seq });
  const { cursor, events } = live.read();
  assert.equal(events.length, 1024);
  assert.ok(events.every((row) => row.supervisorID === 'B'));

  // B 在下一次批量写入前退出，所有已落盘事件都来自更早的 A。
  const stopped = await command({ stateDir: dir, action: 'snapshot', cursor });
  assert.equal(stopped.events.length, 0);
  assert.deepEqual(stopped.cursor, cursor);
  assert.deepEqual(cursor, { supervisorID: 'B', seq: 1024, previousSupervisorID: 'A' });
  assert.equal(stopped.gap, true);
  const next = new Journal(dir);
  const fresh = { supervisorID: 'C', seq: 1 };
  next.append(fresh);
  const recovered = next.read(stopped.cursor);
  assert.deepEqual(recovered.events, [fresh]);
  assert.deepEqual(recovered.cursor, { supervisorID: 'C', seq: 1, previousSupervisorID: 'A' });
  assert.deepEqual(next.read(recovered.cursor).events, []);
});

test('桌面日志：同一监管者仅丢最后一批时，保留实时游标和后续新监管者的记录', async (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'tunnel-journal-'));
  t.after(() => fs.rmSync(dir, { recursive: true }));
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const live = new Journal(dir);
  live.append({ supervisorID: 'same', seq: 1 });
  live.flush();
  live.append({ supervisorID: 'same', seq: 2 });
  const { cursor } = live.read();
  const stopped = await command({ stateDir: dir, action: 'snapshot', cursor });
  assert.deepEqual(stopped.events, []);
  assert.deepEqual(stopped.cursor, cursor);
  const next = new Journal(dir);
  const fresh = { supervisorID: 'next', seq: 1 };
  next.append(fresh);
  assert.deepEqual(next.read(cursor).events, [fresh]);
});
