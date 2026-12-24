'use strict';

// 只从已移到独立目录的应用中启动组件，不加载仓库的模块或依赖开发机 PATH。
const assert = require('node:assert/strict');
const { spawn, fork, execFileSync } = require('node:child_process');
const { once } = require('node:events');
const { randomBytes, randomUUID, X509Certificate } = require('node:crypto');
const { existsSync, writeFileSync } = require('node:fs');
const http = require('node:http');
const tls = require('node:tls');
const path = require('node:path');
const { createInterface } = require('node:readline');
const test = require('node:test');

const core = process.argv[2];
const state = process.env.TUNNEL_STATE_DIR;
const host = '127.0.0.1';
const policy = { mode: 'smart', defaultAction: 'proxy', unknownAction: 'auto', rules: [] };

// 每个指令通过全新的控制管道发送，模拟仅退出界面后重新认领后台。
async function call(action, extra = {}) {
  const child = spawn(process.execPath, [path.join(core, 'desktop.js'), '--state-dir', state],
    { stdio: ['pipe', 'pipe', 'inherit'], timeout: 20_000 });
  const closed = once(child, 'close');
  const reader = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  const requestID = randomUUID();
  try {
    child.stdin.write(JSON.stringify({ action, requestID, ...extra }) + '\n');
    const reply = JSON.parse((await reader.next()).value);
    assert.equal(reply.requestID, requestID);
    assert.equal(reply.outcome, 'succeeded', JSON.stringify(reply.error));
    return reply.data;
  } finally {
    child.stdin.end();
    assert.deepEqual(await closed, [0, null]);
  }
}

async function fetch(port, requestPath) {
  const request = http.get({ host, port, path: requestPath, agent: false, signal: AbortSignal.timeout(8000) });
  const [response] = await once(request, 'response');
  let data = '';
  for await (const chunk of response) data += chunk;
  assert.equal(response.statusCode, 200);
  assert.equal(data, 'TwinFerry-package');
}

// 只连接内核已启动的回环桥，不激活系统扩展。拒绝过期凭据后同一实例必须仍可用。
async function probeBridge({ bridgePort, token, certificate }) {
  const der = Buffer.from(certificate, 'base64');
  const secret = Buffer.from(token, 'base64');
  assert.equal(secret.length, 32);
  const stale = Buffer.from(secret);
  stale[0] ^= 1;
  for (const credential of [stale, secret]) {
    const socket = tls.connect({
      host, port: bridgePort, signal: AbortSignal.timeout(5000),
      minVersion: 'TLSv1.3', maxVersion: 'TLSv1.3',
      ciphers: 'TLS_CHACHA20_POLY1305_SHA256', ALPNProtocols: ['twinferry/local-2'],
      ca: new X509Certificate(der).toString(), rejectUnauthorized: true,
    });
    socket.on('error', () => {});
    try {
      await once(socket, 'secureConnect');
      assert(socket.authorized);
      assert.equal(socket.alpnProtocol, 'twinferry/local-2');
      assert.equal(socket.getProtocol(), 'TLSv1.3');
      assert.equal(socket.getCipher().standardName, 'TLS_CHACHA20_POLY1305_SHA256');
      assert(socket.getPeerCertificate().raw.equals(der));
      socket.write(credential);
      const responses = socket[Symbol.asyncIterator]();
      const ack = await responses.next();
      assert.deepEqual(ack.value, Buffer.from([credential === stale ? 1 : 0]));
      if (credential === stale) {
        assert((await responses.next()).done);
        continue;
      }
      socket.write('{"kind":"probe"}\n');
      let response = '';
      for await (const chunk of responses) response += chunk;
      assert.deepEqual(JSON.parse(response), { ok: true });
    } finally {
      socket.destroy();
    }
  }
}

async function exercise(exitPort, targetPort, tokenFile, scenario) {
  const fixed = scenario === 'fixed' || scenario === 'denied';
  const identity = { endpointID: 'test-exit', serverName: 'localhost', caFile: path.resolve('tls-ca.pem'), tokenFile };
  const route = { id: 'tcp', kind: 'tcp', ...identity, dialHost: host, dialPort: exitPort };
  const config = {
    ...identity, listenHost: host, listenPort: 0, dialHost: host, dialPort: exitPort,
    selectedRouteID: route.id, routes: [route], routePolicy: 'locked', routePolicies: {}, policy,
    capture: { mode: scenario === 'bridge' ? 'transparent' : 'manual', dnsProxy: false, mtu: 1280, serviceIDs: [] },
    networkID: 'other/' + randomUUID(), dnsServers: [], bypass: [],
    connectTimeoutMs: 5000, heartbeatTimeoutMs: 10000, stallTimeoutMs: 10000, maxConnections: 16,
  };
  if (fixed) config.fixedTarget = host + ':' + targetPort;
  assert.equal((await call('preflight', { config })).selectedRouteID, route.id);
  const start = await call('start', { routeID: route.id, configRevision: randomUUID(), config });
  try {
    const current = await call('snapshot');
    assert.equal(current.state, 'listening');
    assert.equal(current.supervisorID, start.supervisorID);
    assert.equal(current.runID, start.runID);
    if (scenario === 'bridge') {
      await probeBridge(current.bridge);
      // 真实的独立 Swift 进程必须能通过与扩展相同的 Network.framework 认证。
      const { NODE_OPTIONS, ...nativeEnv } = process.env;
      const result = execFileSync('./peer', ['--probe'], {
        input: JSON.stringify(current.bridge) + '\n', env: nativeEnv, encoding: 'utf8', timeout: 15_000,
      });
      assert.equal(result, 'OK\n');
      return;
    }
    assert.equal(current.bridge, undefined);
    const request = fetch(current.boundPort, fixed ? '/fixed' : 'http://' + host + ':' + targetPort + '/proxy');
    if (scenario === 'denied') await assert.rejects(request, { code: 'ECONNRESET' });
    else await request;
  } finally {
    const stopped = await call('stop', { expected: await call('snapshot') });
    assert.equal(stopped.state, 'absent');
    assert(!existsSync(path.join(state, 'client.pid')));
  }
}

test('实际 Node 守卫能启动，外层 Access 替身不继承内核运行参数', async () => {
  const helper = path.resolve('synthetic-access');
  const stateDir = path.resolve('access-state');
  writeFileSync(helper, [
    '#!/bin/sh', 'set -eu', '[ "$1" = access ] && [ "$2" = login ] || exit 2',
    '[ -z "${NODE_OPTIONS+x}" ] || exit 3', ': > "$HOME/clean"', '',
  ].join('\n'), { mode: 0o700, flag: 'wx' });
  await call('cloudflareLogin', { cloudflare: { hostname: 'offline.example.test', helper, stateDir } });
  assert(existsSync(path.join(stateDir, 'clean')));
});

test('独立应用中的桌面控制、后台重接、扩展桥认证、HTTP、固定 TCP 及停机回收', { timeout: 90000 }, async () => {
  assert.equal((await call('runtime')).version, process.versions.node);
  const preview = await call('policyPreview', { policy, host });
  assert.equal(preview.decision.action, 'direct');
  assert(preview.version);
  const tokenFile = path.resolve('client.token');
  writeFileSync(tokenFile, randomBytes(32).toString('base64url'), { flag: 'wx' });
  const visits = [];
  const target = http.createServer((request, response) => {
    visits.push(request.url);
    response.end('TwinFerry-package');
  });
  target.listen(0, host);
  await once(target, 'listening');
  const exit = fork(path.join(core, 'server.js'), [
    '--host', host, '--port', '0', '--token-file', tokenFile,
    '--cert-file', path.resolve('tls-server.pem'), '--key-file', path.resolve('tls-server-key.pem'),
  ], {
    env: { ...process.env, SIMPLE_TUNNEL_SUPERVISED: '1' },
    stdio: ['ignore', 'ignore', 'inherit', 'ipc'],
  });
  const closed = once(exit, 'exit');
  try {
    const [{ port }] = await once(exit, 'message', { signal: AbortSignal.timeout(10_000) });
    for (const scenario of ['manual', 'fixed', 'bridge']) {
      await exercise(port, target.address().port, tokenFile, scenario);
    }
    // 回环固定目标属于出口。替换成错误凭据时不能绕过认证而连到入口的同名服务。
    writeFileSync(tokenFile, randomBytes(32).toString('base64url'));
    await exercise(port, target.address().port, tokenFile, 'denied');
    assert.deepEqual(visits, [`http://${host}:${target.address().port}/proxy`, '/fixed']);
  } finally {
    target.closeAllConnections();
    target.close();
    if (exit.connected) exit.disconnect();
    assert.deepEqual(await closed, [0, null]);
  }
});
