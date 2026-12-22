'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const net = require('node:net');
const { spawn } = require('node:child_process');
const { once } = require('node:events');
const { setTimeout: delay } = require('node:timers/promises');
const { SocketReader } = require('../src/shared/socket-reader.js');
const f = require('./fixtures/tls.js');

const ROOT = path.join(__dirname, '..');
const SCRIPT = path.join(ROOT, 'bin', 'tunnel');

async function run(command, args, env, expected = 0) {
  const child = spawn(command, args, { cwd: ROOT, env, timeout: 25000 });
  let output = '';
  child.stdout.on('data', (chunk) => { output += chunk; });
  child.stderr.on('data', (chunk) => { output += chunk; });
  const [code, signal] = await once(child, 'close');
  assert.equal(signal, null, output);
  assert.equal(code, expected, output);
  assert.ok(!output.includes(f.TOKEN_TEXT));
  return output;
}

async function until(check, description) {
  const deadline = performance.now() + 20000;
  while (!check()) {
    if (performance.now() > deadline) assert.fail(description);
    await delay(20);
  }
}

function fixture(t) {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'simple-tunnel-'));
  // 含空格的长目录用于检查 Unix socket 路径限制和子进程相对证书路径。
  const state = path.join(directory, 'isolated state '.repeat(8).trim());
  const env = f.childEnv({
    TUNNEL_STATE_DIR: state,
    TUNNEL_ENV: path.join(directory, 'unused.env'),
    TUNNEL_TLS_CERT_FILE: 'test/fixtures/tls-server.pem',
    TUNNEL_TLS_KEY_FILE: 'test/fixtures/tls-server-key.pem',
    TUNNEL_TLS_CA_FILE: f.CA_FILE,
    TUNNEL_TLS_SERVER_NAME: 'localhost',
    TUNNEL_MAX_CONNECTIONS: '1',
    TUNNEL_LOCAL_PORT: '0',
  });
  const script = (args, expected, extra) => run(SCRIPT, args, { ...env, ...extra }, expected);
  const file = (name) => path.join(state, name);
  t.after(async () => {
    for (const role of ['client', 'server']) {
      if (fs.existsSync(file(`${role}.pid`))) await script(['stop', role]);
    }
    fs.rmSync(directory, { recursive: true });
  });
  return { env, script, state, file };
}

async function listen(t, onConnection) {
  const server = net.createServer(onConnection);
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(() => { if (server.listening) server.close(); });
  return server;
}

function status(output) {
  const match = /运行中 监听 127\.0\.0\.1:(\d+) pid=(\d+) child=(\d+)/.exec(output);
  assert.ok(match, output);
  return { port: Number(match[1]), daemon: Number(match[2]), worker: Number(match[3]) };
}

async function proxyEcho(proxyPort, targetPort, message) {
  const socket = net.connect(proxyPort, '127.0.0.1');
  const reader = new SocketReader(socket);
  socket.setTimeout(8000, () => socket.destroy(new Error('SOCKS5 响应超时')));
  try {
    socket.write(Buffer.from([5, 1, 0, 5, 1, 0, 1, 127, 0, 0, 1, targetPort >> 8, targetPort & 0xff]));
    assert.deepEqual(await reader.read(2), Buffer.from([5, 0]));
    assert.deepEqual(await reader.read(10), Buffer.from([5, 0, 0, 1, 0, 0, 0, 0, 0, 0]));
    socket.end(message);
    assert.deepEqual(await reader.read(Buffer.byteLength(message)), Buffer.from(message));
  } finally {
    reader.release();
    socket.destroy();
  }
}

test('bin/tunnel：启动失败不报成功，状态查询不占用业务名额，两端退出后自动恢复代理', { timeout: 90000 }, async (t) => {
  const { env, script, file, state } = fixture(t);
  const target = await listen(t, (socket) => socket.pipe(socket));
  const missing = await script(['start', 'client'], 1, { TUNNEL_TOKEN: undefined });
  assert.doesNotMatch(missing, /本机代理用法/);
  const invalid = await script(['start', 'client'], 1, { TUNNEL_TLS_CA_FILE: file('missing.pem') });
  assert.match(invalid, /ENOENT/);
  assert.deepEqual(fs.readdirSync(state), ['client.log']);

  const reservation = await listen(t, (socket) => socket.destroy());
  env.TUNNEL_SERVER_PORT = String(reservation.address().port);
  await new Promise((resolve) => reservation.close(resolve));
  const server = status(await script(['start', 'server']));
  env.TUNNEL_SERVER = `127.0.0.1:${server.port}`;
  const client = status(await script(['start', 'client']));
  assert.deepEqual(status(await script(['start', 'client'])), client);
  await script(['status']);
  await proxyEcho(client.port, target.address().port, 'first request');

  // 仅终止隔离实例报告的角色进程，保留各自的 daemon 以验证自动恢复。
  for (const role of ['server', 'client']) {
    const initial = role === 'server' ? server : client;
    assert.equal(Number(fs.readFileSync(file(`${role}.pid`))), initial.daemon);
    process.kill(initial.worker, 'SIGKILL');
  }
  for (const role of ['server', 'client']) {
    await until(() => fs.readFileSync(file(`${role}.log`), 'utf8').split('已监听').length >= 3, `${role} 未重新监听`);
  }
  const recoveredServer = status(await script(['status', 'server']));
  const recoveredClient = status(await script(['status', 'client']));
  assert.equal(recoveredServer.daemon, server.daemon);
  assert.equal(recoveredClient.daemon, client.daemon);
  assert.notEqual(recoveredServer.worker, server.worker);
  assert.notEqual(recoveredClient.worker, client.worker);
  assert.equal(recoveredServer.port, server.port);
  await proxyEcho(recoveredClient.port, target.address().port, 'automatic recovery');
  const restarted = status(await script(['restart', 'client']));
  assert.notEqual(restarted.daemon, client.daemon);
  await script(['stop', 'server']);
  await script(['status'], 1);
  await script(['down']);
  assert.deepEqual(fs.readdirSync(state).sort(), ['client.log', 'server.log']);
});

test('daemon：端口暂时不可用时如实报告退避，恢复监听后监管中断不会遗留角色', { timeout: 60000 }, async (t) => {
  const { env, script, state, file } = fixture(t);
  let probes = 0;
  const blocker = await listen(t, (socket) => { probes++; socket.destroy(); });
  const port = blocker.address().port;
  env.TUNNEL_SERVER_PORT = String(port);
  fs.mkdirSync(state);
  const daemon = spawn(process.execPath, [
    'daemon.js', '--pid-file', file('server.pid'), '--restart-delay', '50', '--max-delay', '200',
    '--', '--port', String(port),
  ], { cwd: ROOT, env });
  const exited = once(daemon, 'close');
  let output = '';
  daemon.stdout.on('data', (chunk) => { output += chunk; });
  daemon.stderr.on('data', (chunk) => { output += chunk; });
  await until(() => output.includes('后拉起'), '端口被占用后未重试');
  assert.match(await script(['status', 'server'], 1), /尚未监听/);
  assert.match(await script(['start', 'server'], 1), /尚未监听/);
  assert.equal(probes, 0);
  await new Promise((resolve) => blocker.close(resolve));
  await until(() => output.includes('已监听'), '端口释放后未恢复');
  const active = status(await script(['status', 'server']));
  assert.equal(active.daemon, daemon.pid);
  assert.equal(active.port, port);

  daemon.kill('SIGKILL');
  // 角色继承的输出管道在角色退出后才完整关闭。
  assert.deepEqual(await exited, [null, 'SIGKILL']);
  const fresh = status(await script(['start', 'server']));
  assert.equal(fresh.port, port);
  await script(['stop', 'server']);
  assert.deepEqual(fs.readdirSync(state), ['server.log']);
});

test('daemon：后台启动核实 PID 文件和入口，普通脚本无需实现角色 IPC', { timeout: 30000 }, async (t) => {
  const { env, state, file, script } = fixture(t);
  fs.mkdirSync(state);
  const entry = file('custom.js');
  const marker = file('started');
  fs.writeFileSync(entry, `require('node:fs').writeFileSync(${JSON.stringify(marker)}, process.argv[2]); setInterval(() => {}, 60000);\n`);
  const launch = (pidFile, code) => run(process.execPath, [
    'daemon.js', '--entry', entry, '--pid-file', pidFile, '--log', file('custom.log'), '--detach', '--', '--detach',
  ], env, code);
  await launch(file('missing/daemon.pid'), 1);
  assert.equal(fs.existsSync(marker), false);
  await launch(file('client.pid'), 0);
  try {
    await until(() => fs.existsSync(marker), '普通脚本未启动');
    assert.equal(fs.readFileSync(marker, 'utf8'), '--detach');
    assert.match(await script(['stop', 'client'], 1), /不符/);
    await run(process.execPath, ['daemon.js', '--entry', entry, '--pid-file', file('client.pid'), '--status'], env);
  } finally {
    await run(process.execPath, ['daemon.js', '--entry', entry, '--pid-file', file('client.pid'), '--stop'], env);
  }
});

test('日志输出管道停读时有界，恢复后报告跳过的日志并能继续记录', { timeout: 20000 }, async (t) => {
  const script = `
    const { log } = require('./src/shared/log.js');
    const line = 'a'.repeat(4096);
    for (let i = 0; i < 4096; i++) log(line);
    process.send({ queued: process.stdout.writableLength, limit: process.stdout.writableHighWaterMark });
    process.once('message', () => {
      const finish = () => { log('sink-ready'); process.disconnect(); };
      if (process.stdout.writableNeedDrain) process.stdout.once('drain', finish);
      else finish();
    });
  `;
  const child = spawn(process.execPath, ['-e', script], {
    cwd: ROOT, env: f.childEnv(), stdio: ['ignore', 'pipe', 'pipe', 'ipc'],
  });
  const done = once(child, 'close');
  t.after(() => { if (child.exitCode === null && child.signalCode === null) child.kill(); });
  const [sample] = await once(child, 'message');
  assert.ok(sample.queued > 0 && sample.queued <= sample.limit + 8192, JSON.stringify(sample));
  const chunks = [];
  child.stdout.on('data', (data) => chunks.push(data));
  child.send('resume');
  assert.deepEqual(await done, [0, null]);
  const output = Buffer.concat(chunks).toString();
  const skipped = Number(/背压期间跳过 (\d+) 条/.exec(output)?.[1]);
  assert.ok(skipped > 0);
  assert.equal((output.match(/a{4096}\n/g) ?? []).length + skipped, 4096);
  assert.match(output, /sink-ready\n$/);
});

test('监管状态目录里的 PID 被其他进程复用，启动与停止不能误判或误停', { timeout: 30000 }, async (t) => {
  const { state, file, script } = fixture(t);
  fs.mkdirSync(state);
  const placeholder = spawn(process.execPath, ['-e', 'setInterval(() => {}, 60000)'], { stdio: 'ignore' });
  const done = once(placeholder, 'exit');
  t.after(async () => { placeholder.kill(); await done; });
  fs.writeFileSync(file('client.pid'), String(placeholder.pid));
  await script(['status', 'client'], 3);
  assert.equal(Number(fs.readFileSync(file('client.pid'))), placeholder.pid);
  const fresh = status(await script(['start', 'client']));
  assert.notEqual(fresh.daemon, placeholder.pid);
  await script(['stop', 'client']);
  assert.equal(placeholder.exitCode, null);
  assert.equal(placeholder.signalCode, null);
  assert.equal(fs.existsSync(file('client.pid')), false);
});
