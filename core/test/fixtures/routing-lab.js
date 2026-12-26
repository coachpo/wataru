'use strict';

const assert = require('node:assert/strict');
const { fork, spawn } = require('node:child_process');
const { once } = require('node:events');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const readline = require('node:readline');
const { setTimeout: delay } = require('node:timers/promises');
const { CA_FILE, TOKEN_TEXT, childEnv, serverArgs } = require('./tls.js');

const HOST = '127.0.0.1';
const FIRST = '127.0.0.2';
const SECOND = '127.0.0.3';
const resolver = require.resolve('./route-lookup.js');
const cleanups = new WeakMap();

async function eventual(condition) {
  const end = performance.now() + 10000;
  for (;;) {
    const result = await condition();
    if (result) return result;
    if (performance.now() > end) throw new Error('状态未收敛');
    await delay(20);
  }
}

function temporary(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'wataru-route-'));
  const callbacks = [() => fs.rmSync(root, { recursive: true })];
  cleanups.set(t, callbacks);
  t.after(async () => {
    const errors = [];
    for (const close of callbacks.reverse()) {
      try { await close(); } catch (error) { errors.push(error); }
    }
    if (errors.length) throw new AggregateError(errors);
  });
  return root;
}

function contents(file) {
  return fs.existsSync(file) ? fs.readFileSync(file, 'utf8').trim().split('\n') : [];
}

async function startExit(t, root, origin = FIRST, extra = [], env = {}) {
  const dns = path.join(root, 'queries-' + origin);
  const [entry, ...args] = serverArgs(0, extra);
  const child = fork(entry, args, {
    env: childEnv({ TEST_ORIGIN: origin, TEST_DNS_TRACE: dns, ...env }),
    execArgv: ['--require', resolver], stdio: ['ignore', 'pipe', 'inherit', 'ipc'],
  });
  let log = '';
  child.stdout.on('data', (chunk) => { log += chunk; });
  const exited = once(child, 'close');
  const stop = async () => {
    if (child.exitCode === null) child.kill('SIGTERM');
    assert.deepEqual(await exited, [0, null], log);
  };
  cleanups.get(t).push(stop);
  const [{ port }] = await once(child, 'message', { signal: AbortSignal.timeout(8000) });
  return { port, log: () => log, dns: () => contents(dns), stop };
}

async function startSites(t) {
  const requests = [];
  let port = 0;
  for (const address of [HOST, FIRST, SECOND]) {
    const server = http.createServer(async (req, res) => {
      const body = [];
      for await (const chunk of req) body.push(chunk);
      const event = { address, method: req.method, host: req.headers.host, body: Buffer.concat(body).toString() };
      requests.push(event);
      if (req.url.endsWith('/cancel')) return req.socket.destroy();
      if (req.url.endsWith('/error')) res.statusCode = 503;
      res.end(address);
    });
    server.listen(port, address);
    await once(server, 'listening');
    port = server.address().port;
    cleanups.get(t).push(() => {
      server.closeAllConnections();
      return new Promise((resolve) => server.close(resolve));
    });
  }
  return { port, requests };
}

function helper(root, kind, port) {
  const stateDir = path.join(root, kind);
  const file = path.join(root, kind + '-test');
  const script = require.resolve('./' + kind + '-helper.js');
  fs.mkdirSync(stateDir);
  fs.writeFileSync(file, `#!/bin/sh\nexec '${process.execPath}' '${script}' "$@"\n`, { mode: 0o755 });
  const set = (options = {}) => {
    fs.writeFileSync(path.join(stateDir, 'next.json'), JSON.stringify({ forward: port, ...options }));
    fs.renameSync(path.join(stateDir, 'next.json'), path.join(stateDir, 'script.json'));
  };
  set();
  const common = { helper: file, stateDir };
  const branch = kind === 'uu' ? { uu: { ...common, deviceID: 'linux', exitHost: HOST, exitPort: port } } :
    { cloudflare: { ...common, hostname: 'edge.example.test' } };
  return { route: { id: kind, kind, ...branch }, set };
}

function profile(root, port, options = {}) {
  const tokenFile = path.join(root, 'fixture.token');
  fs.writeFileSync(tokenFile, TOKEN_TEXT);
  const credentials = { tokenFile, caFile: CA_FILE, serverName: 'localhost', endpointID: 'test-exit' };
  const route = { id: 'plain', kind: 'tcp', dialHost: HOST, dialPort: port, ...credentials };
  const routes = options.routes?.map((value) => ({ ...credentials, ...value })) ?? [route];
  return { listenHost: HOST, listenPort: 0, connectTimeoutMs: 3000, heartbeatTimeoutMs: 10000,
    stallTimeoutMs: 8000, maxConnections: 64, networkID: 'wifi/one', capture: { mode: 'manual' },
    routePolicy: 'automatic', policy: { mode: 'smart' }, ...options, ...routes[0], selectedRouteID: routes[0].id, routes };
}

async function desktop(t, root, config) {
  const state = path.join(root, 'service');
  const dns = path.join(root, 'queries-local');
  const child = spawn(process.execPath, ['desktop.js', '--state-dir', state], {
    env: childEnv({ TEST_ORIGIN: HOST, TEST_DNS_TRACE: dns, NODE_OPTIONS: '--require ' + JSON.stringify(resolver) }),
    stdio: ['pipe', 'pipe', 'inherit'],
  });
  const responses = readline.createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  const closed = once(child, 'close');
  let id = 0;
  async function send(action, options = {}) {
    const requestID = String(++id);
    child.stdin.write(JSON.stringify({ requestID, action, ...options }) + '\n');
    const { value, done } = await responses.next();
    assert.equal(done, false, '控制端退出');
    assert.ok(!value.includes(TOKEN_TEXT));
    const reply = JSON.parse(value);
    assert.equal(reply.requestID, requestID);
    if (reply.outcome !== 'succeeded') throw Object.assign(new Error(reply.error.message), reply.error);
    return reply.data;
  }
  const snapshot = () => send('snapshot');
  cleanups.get(t).push(async () => {
    try {
      const expected = await snapshot();
      if (expected.state !== 'absent') await send('stop', { expected });
    } finally {
      child.stdin.end();
      assert.deepEqual(await closed, [0, null]);
    }
  });
  const start = () => send('start', { routeID: config.selectedRouteID, configRevision: '1', config });
  const expected = await start();
  return { start, send, snapshot, dns: () => contents(dns), expected, port: expected.boundPort };
}

function request(proxy, host, port, resource = '/', body) {
  return new Promise((resolve, reject) => {
    const request = http.request({
      host: HOST, port: proxy, path: `http://${host}:${port}${resource}`, method: body ? 'POST' : 'GET', agent: false,
    }, (response) => {
      let text = '';
      response.on('data', (chunk) => { text += chunk; });
      response.once('end', () => resolve([response.statusCode, text]));
      response.once('error', reject);
    });
    request.once('error', reject);
    request.end(body);
  });
}

module.exports = { HOST, FIRST, SECOND, temporary, startExit, startSites, helper, profile, desktop, request, eventual };
