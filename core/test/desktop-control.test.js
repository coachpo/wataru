'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const { once } = require('node:events');
const { spawn } = require('node:child_process');
const readline = require('node:readline');
const net = require('node:net');
const path = require('node:path');
const os = require('node:os');
const fs = require('node:fs');
const { TOKEN_TEXT, CA_FILE, childEnv, clientArgs } = require('./fixtures/tls.js');
const { command, launch } = require('../src/control/supervisor.js');
const { Journal } = require('../src/control/journal.js');
const { conflicts } = require('../src/shared/listener.js');

function fixture(t) {
  const stateDir = fs.mkdtempSync(path.join(os.tmpdir(), 'tunnel control-'));
  const config = {
    listenHost: '127.0.0.1', listenPort: 0, dialHost: '127.0.0.1', dialPort: 1,
    serverName: 'localhost', caFile: CA_FILE, tokenFile: path.join(stateDir, '测试凭据.token'),
    connectTimeoutMs: 15000, heartbeatTimeoutMs: 90000, stallTimeoutMs: 300000, maxConnections: 1024,
  };
  fs.writeFileSync(config.tokenFile, TOKEN_TEXT);
  t.after(async () => {
    const current = await command({ stateDir, action: 'snapshot' });
    if (current.state !== 'absent') await command({ stateDir, action: 'stop', expected: current });
    fs.rmSync(stateDir, { recursive: true });
  });
  return { config, stateDir };
}

async function bridge(t, stateDir, project = process.cwd(), executable = process.execPath) {
  const child = spawn(executable, [path.resolve(project, 'desktop.js'), '--state-dir', stateDir], {
    cwd: stateDir,
    env: childEnv({ TUNNEL_PORT: 'invalid', TUNNEL_TOKEN_FILE: 'unknown', TUNNEL_TLS_CA_FILE: 'unknown', TUNNEL_TARGET: 'bad' }),
    stdio: ['pipe', 'pipe', 'inherit'],
  });
  const reader = readline.createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  const exit = once(child, 'close');
  let serial = 0;
  let closed = false;
  const close = async () => {
    if (closed) return;
    closed = true;
    child.stdin.end();
    assert.deepEqual(await exit, [0, null]);
  };
  t.after(close);
  return {
    close,
    async send(action, extra) {
      const requestID = 'request-' + ++serial;
      const line = JSON.stringify({ requestID, action, ...extra }) + '\n';
      child.stdin.write(line.slice(0, 10));
      child.stdin.write(line.slice(10));
      const { value, done } = await reader.next();
      assert.equal(done, false);
      assert.ok(!value.includes(TOKEN_TEXT));
      const response = JSON.parse(value);
      assert.equal(response.requestID, requestID);
      return response;
    },
  };
}

function line(requestID, action, extra) {
  return JSON.stringify({ requestID, action, ...extra }) + '\n';
}

function stalledBridge(stateDir) {
  const journal = new Journal(stateDir);
  for (let seq = 1; seq <= 1024; seq++) {
    journal.append({
      supervisorID: 'previous', seq, at: new Date().toISOString(), level: 'INFO', source: 'client',
      kind: 'tunnel.opened', message: '隧道已建立', protocol: 'TCP', target: 'test.'.repeat(48) + 'test:8080',
    });
  }
  journal.flush();
  // 暂不消费真实的 stdout。独立 fd 只观测写入背压、首次认领/停止回执与 EOF 的次序。
  const gate = path.join(stateDir, 'observe.cjs');
  fs.writeFileSync(gate, `
    const mark = (value) => require('node:fs').writeSync(3, value + '\\n');
    process.stdin.once('end', () => mark('eof'));
    const write = process.stdout.write.bind(process.stdout);
    process.stdout.write = (frame, ...args) => {
      const blocked = process.stdout.writableNeedDrain;
      const ready = write(frame, ...args);
      const { requestID } = JSON.parse(frame);
      if (requestID === 'large') mark(ready ? 'ready' : 'blocked');
      if (requestID === 'start' || requestID === 'stop') mark(requestID);
      if (requestID === 'last') mark(blocked ? 'queued' : 'drained');
      return ready;
    };
  `);
  const child = spawn(process.execPath, ['--require', gate, path.resolve('desktop.js'), '--state-dir', stateDir], {
    cwd: stateDir, stdio: ['pipe', 'pipe', 'inherit', 'pipe'],
  });
  const exit = once(child, 'close');
  const markers = readline.createInterface({ input: child.stdio[3] })[Symbol.asyncIterator]();
  return {
    child,
    async next() { return (await markers.next()).value; },
    async close() {
      if (!child.stdin.writableEnded) child.stdin.end();
      child.stdout.resume();
      assert.deepEqual(await exit, [0, null]);
    },
  };
}

test('桌面适配：快照背压不能推迟输入 EOF，未认领的启动不能遗留监听', { timeout: 10000 }, async (t) => {
  const { config, stateDir } = fixture(t);
  const { child, next, close } = stalledBridge(stateDir);
  try {
    child.stdin.end(line('start', 'start', { config, routeID: 'route', configRevision: 'version' }) +
      line('large', 'snapshot'));
    assert.equal(await next(), 'blocked');
    assert.equal(await next(), 'eof');
  } finally {
    await close();
  }
  assert.equal((await command({ stateDir, action: 'snapshot' })).state, 'absent');
  assert.ok(!fs.existsSync(path.join(stateDir, 'client.pid')));
});

test('桌面适配：快照背压时仍能取消完整检查和停机，后续采样等到排空', { timeout: 10000 }, async (t) => {
  const { config, stateDir } = fixture(t);
  let connections = 0;
  const relay = net.createServer((socket) => {
    connections++;
    socket.on('error', () => {});
    socket.resume();
  });
  relay.listen(0, '127.0.0.1');
  await once(relay, 'listening');
  t.after(() => relay.close());
  const { child, next, close } = stalledBridge(stateDir);
  try {
    const { supervisorID, runID, state, routeID, configRevision } = await launch({
      stateDir, requestID: 'owner', routeID: 'route', configRevision: 'version',
      args: clientArgs(relay.address().port, 0, ['--token-file', config.tokenFile]).slice(1),
    });
    const expected = { supervisorID, runID, state, routeID, configRevision };
    const probe = { probeID: 'checking', mode: 'full', cases: [
      { caseID: 's', protocol: 'SOCKS5', url: 'https://example.test/' },
      { caseID: 'h', protocol: 'HTTP', url: 'http://example.test/' },
      { caseID: 'c', protocol: 'CONNECT', url: 'https://example.test/' },
    ] };
    const connected = once(relay, 'connection');
    child.stdin.write(line('probe', 'probe', { expected, probe }) + line('large', 'snapshot'));
    const [remote] = await connected;
    assert.equal(await next(), 'blocked');
    const cancelled = once(remote, 'close', { signal: AbortSignal.timeout(2500) });
    child.stdin.write(line('probe', 'cancel'));
    await cancelled;
    assert.equal(connections, 1);
    child.stdin.write(line('deferred', 'snapshot') + line('last', 'snapshot') + line('discarded', 'snapshot') +
      line('discarded', 'cancel') + line('stop', 'stop', { expected }));
    assert.equal(await next(), 'stop');

    const replies = new Map();
    for await (const frame of readline.createInterface({ input: child.stdout })) {
      const reply = JSON.parse(frame);
      if (reply.outcome) replies.set(reply.requestID, reply);
      if (replies.size === 6) break;
    }
    assert.equal(replies.get('large').data.state, 'listening');
    assert.equal(replies.get('probe').outcome, 'cancelled');
    assert.equal(replies.get('stop').data.state, 'absent');
    assert.equal(replies.get('discarded').outcome, 'cancelled');
    assert.equal(replies.get('discarded').error.code, 'ABORT_ERR');
    assert.equal(replies.get('deferred').data.state, 'absent');
    assert.equal(replies.get('last').data.state, 'absent');
    assert.equal(await next(), 'drained');
  } finally {
    await close();
  }
});

test('桌面适配：预检只核对受控参数和文件，返回字段错误但不回显凭据', { timeout: 10000 }, async (t) => {
  const { config, stateDir } = fixture(t);
  const { send } = await bridge(t, stateDir);
  assert.equal((await send('runtime')).data.version, process.versions.node);
  assert.equal((await send('identity', { identity: { ...config, caFile: '' } })).outcome, 'succeeded');
  assert.equal((await send('preflight', { config })).outcome, 'succeeded');
  for (const [field, value] of [
    ['serverName', 'bad/name'], ['tokenFile', CA_FILE], ['caFile', config.tokenFile],
  ]) {
    const reply = await send('identity', { identity: { ...config, [field]: value } });
    assert.equal(reply.outcome, 'failed');
    assert.equal(reply.error.field, field);
  }
  assert.equal((await send('preflight', { config: { ...config, listenPort: 1 } })).error.field, 'dialPort');
  assert.equal((await send('snapshot')).data.state, 'absent');
  assert.deepEqual(fs.readdirSync(stateDir), ['测试凭据.token']);
});

test('桌面适配：运行中的适配器在切换前重新检查项目入口', { timeout: 10000 }, async (t) => {
  const { config, stateDir } = fixture(t);
  const project = path.join(stateDir, 'project');
  fs.mkdirSync(project);
  for (const file of ['desktop.js', 'daemon.js', 'client.js', 'src']) fs.cpSync(file, path.join(project, file), { recursive: true });
  const { send } = await bridge(t, stateDir, project);
  assert.equal((await send('preflight', { config })).outcome, 'succeeded');
  for (const entry of ['client.js', 'daemon.js', 'desktop.js', 'src/client/main.js', 'src/control/client.js',
    'src/control/client-probes.js', 'src/control/uu.js', 'src/client/fixed-forward.js', 'src/client/open-tunnel.js']) {
    const file = path.join(project, entry);
    fs.renameSync(file, file + '.moved');
    for (const action of ['runtime', 'preflight', 'start']) {
      const { outcome, error } = await send(action, { config, routeID: 'route', configRevision: 'revision' });
      assert.equal(outcome, 'failed', `${entry}: ${action}`);
      assert.equal(error.field, 'projectPath');
      assert.equal(error.code, 'ERR_PROJECT');
    }
    fs.renameSync(file + '.moved', file);
    assert.equal((await send('preflight', { config })).outcome, 'succeeded');
  }
  assert.equal((await send('snapshot')).data.state, 'absent');
});

test('受管扩展：切换前用当前内核复核所有线路与策略依赖和实际规则库', { timeout: 15000 }, async (t) => {
  const { config, stateDir } = fixture(t);
  const project = path.join(stateDir, 'core');
  fs.mkdirSync(project);
  for (const file of ['desktop.js', 'daemon.js', 'client.js', 'src', '../networking', '../rules']) {
    fs.cpSync(file, path.join(project, file), { recursive: true });
  }
  const { send } = await bridge(t, stateDir, project);
  const options = { ...config, selectedRouteID: 'r', endpointID: 'e', routePolicy: 'automatic',
    policy: { mode: 'smart' }, capture: { mode: 'transparent' },
    routes: [{ id: 'r', endpointID: 'e', kind: 'tcp', ...config }] };
  const check = () => send('preflight', { config: options });
  assert.equal((await check()).outcome, 'succeeded');
  for (const entry of ['../networking/routing/selection.js', '../networking/dns/index.js',
    'src/control/transports.js', 'src/client/bridge.js', 'src/packet/client.js']) {
    const file = path.join(project, entry);
    fs.renameSync(file, file + '.moved');
    const { error } = await check();
    assert.equal(error?.code, 'ERR_PROJECT', entry);
    fs.renameSync(file + '.moved', file);
    assert.equal((await check()).outcome, 'succeeded');
  }
  fs.writeFileSync(path.join(stateDir, 'rules.json'), '{}');
  assert.equal((await check()).error.code, 'ERR_POLICY_DATABASE');
  assert.equal((await send('snapshot')).data.state, 'absent');
});

test('运行时：内核和桌面预检仅接受从 26.15.1 起的 Node 26 正式版', () => {
  const { assertSupportedRuntime } = require('../src/shared/config.js');
  assert.equal(require('../package.json').engines.node, '^26.15.1');
  for (const version of ['24.24.0', '26.14.9', '26.15.0', '26.16.0-rc.1', '27.0.0']) {
    assert.throws(() => assertSupportedRuntime(version), /Node\.js 26 LTS/, version);
  }
  for (const version of ['26.15.1', '26.15.2', '26.16.0']) {
    assert.doesNotThrow(() => assertSupportedRuntime(version), version);
  }
});

test('桌面适配：Node 升级移走旧的可执行文件后，不能用缓存的适配器通过预检', { timeout: 10000 }, async (t) => {
  const { config, stateDir } = fixture(t);
  const old = path.join(stateDir, 'old-node');
  const selected = path.join(stateDir, 'selected-node');
  fs.copyFileSync(process.execPath, old, fs.constants.COPYFILE_FICLONE);
  fs.symlinkSync(old, selected);
  const { send } = await bridge(t, stateDir, process.cwd(), selected);
  const started = await send('start', { config, routeID: 'route', configRevision: 'version' });
  assert.equal(started.outcome, 'succeeded');
  fs.unlinkSync(selected);
  fs.symlinkSync(process.execPath, selected);
  fs.unlinkSync(old);
  const failed = await send('preflight', { config });
  assert.equal(failed.outcome, 'failed');
  assert.equal(failed.error.field, 'nodePath');
  assert.equal((await send('snapshot')).data.runID, started.data.runID);
  assert.equal((await send('stop', { expected: started.data })).data.state, 'absent');
  const replacement = await bridge(t, stateDir, process.cwd(), selected);
  assert.equal((await replacement.send('preflight', { config })).outcome, 'succeeded');
});

test('桌面适配：Node 原位更换后预检核对实际子进程版本，旧实例仍可查询和停止', { timeout: 10000 }, async (t) => {
  const { config, stateDir } = fixture(t);
  const selected = path.join(stateDir, 'node');
  fs.copyFileSync(process.execPath, selected, fs.constants.COPYFILE_FICLONE);
  const { send } = await bridge(t, stateDir, process.cwd(), selected);
  const options = { config, routeID: 'route', configRevision: 'version' };
  const started = await send('start', options);
  assert.equal(started.outcome, 'succeeded');
  assert.equal((await send('preflight', options)).outcome, 'succeeded');

  // 仅为替换后的子进程模拟不同版本，不改变已经运行的适配器和监管者。
  fs.symlinkSync(process.execPath, selected + '.real');
  fs.writeFileSync(selected + '.new', '#!/bin/sh\nexec "$0.real" --require "$0.cjs" "$@"\n', { mode: 0o700 });
  fs.renameSync(selected + '.new', selected);
  const setVersion = (version) => fs.writeFileSync(selected + '.cjs',
    `Object.defineProperty(process.versions, 'node', { value: '${version}' });\n`);
  setVersion('26.15.0');
  for (const action of ['preflight', 'runtime', 'start']) {
    const reply = await send(action, options);
    assert.equal(reply.outcome, 'failed', action);
    assert.equal(reply.error.code, 'ERR_NODE');
    assert.equal(reply.error.field, 'nodePath');
  }
  assert.equal((await send('snapshot')).data.runID, started.data.runID);
  assert.equal((await send('stop', { expected: started.data })).data.state, 'absent');

  const supported = process.versions.node === '26.15.1' ? '26.15.2' : '26.15.1';
  setVersion(supported);
  assert.equal((await send('runtime')).data.version, supported);
  assert.equal((await send('preflight', options)).outcome, 'succeeded');
});

test('桌面适配：非本机的监听地址指向监听地址字段，第一轮不进入退避', { timeout: 10000 }, async (t) => {
  const { config, stateDir } = fixture(t);
  const { send } = await bridge(t, stateDir);
  config.listenHost = '192.0.2.1';
  const failure = await send('start', { config, routeID: 'route', configRevision: 'revision' });
  assert.equal(failure.outcome, 'failed');
  assert.equal(failure.error.code, 'EADDRNOTAVAIL');
  assert.equal(failure.error.field, 'listenHost');
  assert.equal((await send('snapshot')).data.state, 'absent');
  config.listenHost = 'tunnel-unassigned.invalid';
  const unresolved = await send('start', { config, routeID: 'route', configRevision: 'revision' });
  assert.equal(unresolved.outcome, 'failed');
  assert.match(unresolved.error.code, /^(?:ENOTFOUND|EAI_AGAIN|EAI_FAIL)$/);
  assert.equal(unresolved.error.field, 'listenHost');
  assert.equal((await send('snapshot')).data.state, 'absent');
});

test('桌面适配：退出控制台后监听不受影响，新会话按原实例接回并停止', { timeout: 10000 }, async (t) => {
  const { config, stateDir } = fixture(t);
  const first = await bridge(t, stateDir);
  const live = await first.send('start', { routeID: 'route', configRevision: 'version', config });
  assert.equal(live.outcome, 'succeeded');
  assert.ok(live.data.boundPort > 0);
  await first.close();
  const second = await bridge(t, stateDir);
  const { data } = await second.send('snapshot');
  assert.equal(data.runID, live.data.runID);
  assert.equal(data.metrics.activeCount, 0);
  assert.equal((await second.send('stop', { expected: { ...data, runID: 'stale' } })).error.code, 'ERR_CONFLICT');
  assert.equal((await second.send('stop', { expected: data })).data.state, 'absent');
});

test('桌面固定 TCP：预检明确回执目标，启动沿用同一配置，不接受代理检查', { timeout: 10000 }, async (t) => {
  const { config, stateDir } = fixture(t);
  const { send } = await bridge(t, stateDir);
  assert.deepEqual((await send('preflight', { config })).data, {});
  for (const fixedTarget of ['', 'bad', 'localhost:0', '1:2:3', '[::1]:65536', 1234]) {
    const reply = await send('preflight', { config: { ...config, fixedTarget } });
    assert.equal(reply.outcome, 'failed');
    assert.equal(reply.error.field, 'fixedTarget');
  }
  config.fixedTarget = '[::1]:8080';
  const valid = await send('preflight', { config });
  assert.deepEqual(valid.data, { fixedTarget: config.fixedTarget });
  const { data: expected } = await send('start', { routeID: 'route', configRevision: 'version', config });
  assert.equal(expected.state, 'listening');
  const probe = {
    mode: 'quick', probeID: 'old', cases: [{ caseID: 'connect', protocol: 'CONNECT', url: 'https://example.test/' }],
  };
  const result = await send('probe', { expected, probe });
  assert.equal(result.error.code, 'ERR_PROBE_CONFIG');
  assert.equal((await send('stop', { expected })).data.state, 'absent');
});

test('桌面监听：只拒绝已确认的同一端点，实际监听复核先于就绪发布', async (t) => {
  const same = (address, host) => conflicts({ address, port: 57724 }, { host, port: 57724 });
  assert.equal(same('127.0.0.1', 'LOCALHOST.'), true);
  assert.equal(same('0:0:0:0:0:0:0:1', '::1'), true);
  assert.equal(same('0.0.0.0', '127.0.0.2'), true);
  assert.equal(same('127.0.0.1', '192.0.2.1'), false);
  assert.equal(same('127.0.0.1', '::1'), false);
  const { stateDir, config } = fixture(t);
  // 直接走 DesktopSession（不经过前端预检），模拟监管者独立拉起。
  const server = require('node:net').createServer();
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const port = server.address().port;
  await new Promise((resolve) => server.close(resolve));
  await assert.rejects(launch({
    stateDir, requestID: 'start-1', routeID: 'route', configRevision: 'v1',
    args: clientArgs(port, port, ['--token-file', config.tokenFile]).slice(1),
  }), { code: 'ERR_SELF' });
  const status = await command({ stateDir, action: 'snapshot' });
  assert.equal(status.state, 'absent');
  assert.equal(status.events.some((event) => event.kind === 'service.listening'), false);
});

test('桌面信任预检：按 TLS 实际读取的 PEM 原始字节检查证书束', { timeout: 10000 }, async (t) => {
  const { CA, WRONG_CA, serverOptions } = require('./fixtures/tls.js');
  const { createTlsServer, dialTls } = require('../src/tunnel/tls-transport.js');
  const { config, stateDir } = fixture(t);
  const { send } = await bridge(t, stateDir);
  config.caFile = path.join(stateDir, 'bundle.pem');
  const server = createTlsServer(serverOptions(), (socket) => socket.destroy());
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(() => new Promise((resolve) => server.close(resolve)));
  const pem = CA.toString().trim();
  const other = WRONG_CA.toString().trim() + '\n';
  const broken = '-----BEGIN OTHER-----\n!!!!\n-----END OTHER-----\n';
  const corrupt = Buffer.from(CA);
  corrupt[corrupt.indexOf(10) + 1] |= 0x80;
  for (const [name, data, valid] of [
    ['首行 BOM、CRLF、末行无换行', '\uFEFF' + pem.replaceAll('\n', '\r\n'), true],
    ['独立注释行和证书束', other + '# 信任证书\n' + pem, true],
    ['尾部注释内的标记', other + pem + '\n# -----BEGIN CERTIFICATE-----\n', true],
    ['带 BOM 的第二张证书', other + '\uFEFF' + pem, true],
    ['正文缩进', pem.replace(/^[^-].+$/gm, '  $&'), true],
    ['X509 标签', pem.replaceAll('CERTIFICATE', 'X509 CERTIFICATE'), true],
    ['TRUSTED 标签', pem.replaceAll('CERTIFICATE', 'TRUSTED CERTIFICATE'), true],
    ['BEGIN 前有缩进', ' ' + pem, false],
    ['END 后同一行有其他文本', pem + 'extra', false],
    ['正文含高位字节', corrupt, false],
    ['前置不可解 PEM', broken + pem, false],
    ['证书束中途停止解析', other + broken + pem, false],
    ['中间证书截断后还有完整证书', other + pem.slice(0, 200) + '\n' + pem, false],
    ['第二张证书首行缩进', other + ' ' + pem, false],
    ['第二张证书整段缩进', other + pem.replace(/^/gm, '  '), false],
    ['两张证书之间没有换行', other.trimEnd() + pem, false],
    ['尾证书结束行截断', other + pem.slice(0, -1), false],
    ['带 BOM 的尾证书正文截断', other + '\uFEFF' + pem.slice(0, 200), false],
    ['X509 尾证书缺少结束行', other + pem.slice(0, 200).replace('CERTIFICATE', 'X509 CERTIFICATE'), false],
    ['TRUSTED 尾证书缺少结束行', other + pem.slice(0, 200).replace('CERTIFICATE', 'TRUSTED CERTIFICATE'), false],
  ]) {
    fs.writeFileSync(config.caFile, data);
    const connection = dialTls({
      host: '127.0.0.1', port: server.address().port, servername: config.serverName, ca: fs.readFileSync(config.caFile),
    });
    if (valid) (await connection).destroy();
    else await assert.rejects(connection, (err) => /VERIFY|CERT|SELF_SIGNED/.test(err.code), name);
    for (const reply of [await send('identity', { identity: config }), await send('preflight', { config })]) {
      assert.equal(reply.outcome, valid ? 'succeeded' : 'failed', name);
      if (!valid) assert.equal(reply.error.field, 'caFile', name);
    }
  }
  // 前一张证书足以建立连接也不能掩盖后续证书损坏，直接启动同样先检查整个文件。
  fs.writeFileSync(config.caFile, pem + '\n' + other.slice(0, 200));
  const start = await send('start', { config, routeID: 'route', configRevision: 'version' });
  assert.equal(start.outcome, 'failed');
  assert.equal(start.error.field, 'caFile');
  assert.equal((await send('snapshot')).data.state, 'absent');
});
