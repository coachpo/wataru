'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const { once } = require('node:events');
const { spawn } = require('node:child_process');
const readline = require('node:readline');
const path = require('node:path');
const os = require('node:os');
const fs = require('node:fs');
const { TOKEN_TEXT, CA_FILE, childEnv, clientArgs } = require('./fixtures/tls.js');
const { command, launch } = require('../src/control/supervisor.js');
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

async function bridge(t, stateDir) {
  const child = spawn(process.execPath, [path.resolve('desktop.js'), '--state-dir', stateDir], {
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
