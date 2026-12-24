'use strict';

const assert = require('node:assert/strict');
const path = require('node:path');
const test = require('node:test');
const { command } = require('../src/control/supervisor.js');
const { HOST, temporary, startExit, startSites, helper, profile, desktop, eventual } =
  require('./fixtures/routing-lab.js');

async function setup(t, kind) {
  const root = temporary(t);
  const exit = await startExit(t, root);
  const site = await startSites(t);
  const transport = helper(root, kind, exit.port);
  const control = await desktop(t, root, profile(root, exit.port, {
    routes: [transport.route], routePolicy: 'locked', fixedTarget: HOST + ':' + site.port,
    connectTimeoutMs: 1200,
  }));
  await eventual(async () => (await control.snapshot()).metrics?.routes[0].healthy);
  async function check(probeID) {
    const progress = [];
    const { results } = await command({
      stateDir: path.join(root, 'service'), action: 'probe', expected: control.expected,
      probe: { mode: 'fixed', probeID, deadlineMs: 5000, cases: [{ caseID: 'tcp', protocol: 'TCP' }] },
      onProgress: (item) => progress.push(item),
    });
    const snapshot = await control.snapshot();
    const events = snapshot.events.filter((event) => event.probeID === probeID && event.caseID === 'tcp');
    const stage = ({ stage, code }) => [stage, code];
    assert.deepEqual(results, [progress.at(-1)], '进度与最终报告不同');
    assert.deepEqual(events.map(stage), progress.map(stage), '日志与检查结果不同');
    assert.ok(events.every((event) => event.routeID === kind));
    assert.equal(snapshot.metrics.routes[0].generation, 1);
    assert.deepEqual(site.requests, [], '固定 TCP 检查不发送业务请求');
    return { progress, result: results[0] };
  }
  const fault = async (data, expected) => {
    transport.set(data);
    if (expected) await eventual(async () => (await control.snapshot()).transport?.problem === expected);
  };
  return { check, fault };
}

test('多线路监管：Access 拒绝不误报出口 TLS 错误，重新获得通路后再次检查成功', async (t) => {
  const { check, fault } = await setup(t, 'cloudflare');
  await fault({ error: 'denied' });
  const { result } = await check('denied');
  assert.deepEqual([result.outcome, result.stage, result.code, result.retryable],
    ['failed', 'TCP/TLS', 'ERR_CLOUDFLARE_DENIED', false]);
  await fault({});
  assert.equal((await check('again')).result.outcome, 'succeeded');
});

test('多线路监管：UU 拒绝访问设备侧出口时按实际线路说明原因', async (t) => {
  const { check, fault } = await setup(t, 'uu');
  await fault({ target_state: 'refused' }, 'ERR_UU_TARGET_REFUSED');
  const { result } = await check('refused');
  assert.deepEqual([result.outcome, result.stage, result.code, result.retryable],
    ['failed', 'UU', 'ERR_UU_TARGET_REFUSED', true]);
});

test('多线路监管：等待离线设备重连时显示 UU 进度，建链到期保留离线原因', async (t) => {
  const { check, fault } = await setup(t, 'uu');
  await fault({ session: 'reconnecting', error: { code: 'device_offline' }, device_online: false },
    'ERR_UU_DEVICE_OFFLINE');
  const { progress, result } = await check('offline');
  assert.deepEqual([result.outcome, result.stage, result.code, result.retryable],
    ['failed', 'UU', 'ERR_UU_DEVICE_OFFLINE', true]);
  assert.ok(progress.some((item) => item.stage === 'UU' && !item.outcome), '会话恢复前应报告正在等待 UU');
  assert.ok(!progress.some((item) => item.stage === 'TCP/TLS'));
});
