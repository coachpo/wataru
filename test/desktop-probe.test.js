'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const { once } = require('node:events');
const http = require('node:http');
const https = require('node:https');
const tls = require('node:tls');
const { runProbe } = require('../src/control/probe.js');
const { createProbeRegistry } = require('../src/control/client-probes.js');
const { HOST, EXIT_NAME, createPath, listen } = require('./fixtures/path.js');
const { CERT, KEY, CA, CA_FILE } = require('./fixtures/tls.js');
const { startDesktopClient } = require('./fixtures/desktop-client.js');

function options(port, url, overrides = {}) {
  const connect = { caseID: 'connect', protocol: 'CONNECT', url, ...overrides };
  return {
    host: HOST, port, onProgress() {},
    probe: { probeID: 'probe-1', mode: 'quick', cases: [connect], deadlineMs: 3000 },
    // createPath 在独立进程中运行入口。此处仅提供关联钩子，真实代理链路不使用模拟响应。
    register: (_, { onStage }) => onStage({ stage: 'RESPONSE' }),
  };
}

async function serve(t, server) {
  server.listen(0, HOST);
  await once(server, 'listening');
  t.after(() => {
    server.closeAllConnections();
    return new Promise((resolve) => server.close(resolve));
  });
  return server.address().port;
}

function trustOrigin(t) {
  const defaults = tls.getCACertificates();
  tls.setDefaultCACertificates([...defaults, CA.toString()]);
  t.after(() => tls.setDefaultCACertificates(defaults));
}

test('桌面完整检查：逐项新建代理连接，域名交出口，响应和结果按标识对应', { timeout: 15000 }, async (t) => {
  trustOrigin(t);
  const route = await createPath('B');
  t.after(() => route.close());
  const hits = [];
  function get(request, response) {
    hits.push([request.method, request.headers.host, request.url]);
    response.write('verified-');
    response.end('response');
  }
  const plain = await serve(t, http.createServer(get));
  const secure = await serve(t, https.createServer({ cert: CERT, key: KEY }, get));
  const opts = options(route.proxy, `https://${HOST}:${secure}/connect`);
  opts.probe.mode = 'full';
  opts.probe.cases.unshift(
    { caseID: 'socks', protocol: 'SOCKS5', url: `http://${EXIT_NAME}:${plain}/socks?v=2#local` },
    { caseID: 'http', protocol: 'HTTP', url: `http://${EXIT_NAME}:${plain}/plain` },
  );
  for (const item of opts.probe.cases) item.expectedText = 'verified-response';
  const progress = [];
  opts.onProgress = (event) => progress.push(event);
  const { results } = await runProbe(opts);
  assert.deepEqual(results.map((r) => [r.caseID, r.outcome, r.httpStatus]), [
    ['socks', 'succeeded', 200], ['http', 'succeeded', 200], ['connect', 'succeeded', 200],
  ]);
  assert.deepEqual(progress.filter((e) => e.outcome), results);
  assert.ok(progress.every((e) => e.probeID === opts.probe.probeID));
  assert.ok(!JSON.stringify(progress).includes('verified-'));
  assert.deepEqual(hits, [
    ['GET', `${EXIT_NAME}:${plain}`, '/socks?v=2'],
    ['GET', `${EXIT_NAME}:${plain}`, `http://${EXIT_NAME}:${plain}/plain`],
    ['GET', `${HOST}:${secure}`, '/connect'],
  ]);
  assert.equal((await route.client.sample()).resolutions, 0);
  assert.ok((await route.exit.sample()).resolutions > 0);
});

test('桌面检查：目标 HTTPS 不借用出口信任，身份不符时不提交 GET', { timeout: 15000 }, async (t) => {
  const route = await createPath('B');
  t.after(() => route.close());
  let hits = 0;
  const port = await serve(t, https.createServer({ cert: CERT, key: KEY }, (_, res) => {
    hits++;
    res.end();
  }));
  const untrusted = await runProbe(options(route.proxy, `https://${HOST}:${port}/`));
  assert.equal(untrusted.results[0].outcome, 'failed');
  assert.equal(untrusted.results[0].stage, 'RESPONSE');
  trustOrigin(t);
  const wrongName = await runProbe(options(route.proxy, `https://${EXIT_NAME}:${port}/`));
  assert.equal(wrongName.results[0].code, 'ERR_TLS_CERT_ALTNAME_INVALID');
  assert.equal(wrongName.results[0].retryable, false);
  assert.equal(hits, 0);
});

test('桌面检查：不跟随重定向，校验预期内容，已命中但正文截断仍失败', { timeout: 15000 }, async (t) => {
  trustOrigin(t);
  const route = await createPath('B');
  t.after(() => route.close());
  const hits = [];
  const port = await serve(t, https.createServer({ cert: CERT, key: KEY }, (req, res) => {
    hits.push(req.url);
    if (req.url === '/redirect') res.writeHead(302, { Location: '/unexpected' });
    if (req.url === '/truncated') res.writeHead(200, { 'Content-Length': 100 });
    res.end('received');
  }));
  async function check(path, expectedText) {
    const { results: [result] } = await runProbe(options(route.proxy, `https://localhost:${port}${path}`, { expectedText }));
    assert.equal(result.outcome, 'failed');
    return result.code;
  }
  assert.equal(await check('/redirect'), 'ERR_HTTP_STATUS');
  assert.equal(await check('/different', 'expected'), 'ERR_BODY_MISMATCH');
  assert.equal(await check('/truncated', 'received'), 'ERR_INCOMPLETE_RESPONSE');
  assert.deepEqual(hits, ['/redirect', '/different', '/truncated']);
});

test('桌面检查：关联合适的失败阶段，不把代理 502 当作站点响应', async (t) => {
  let ctx;
  const proxy = await listen((socket) => socket.once('data', () => {
    ctx.onStage({ stage: 'TCP/TLS', code: 'ECONNREFUSED' });
    socket.end('HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n');
  }));
  t.after(() => proxy.close());
  const opts = options(proxy.port, 'https://example.test/', { expectedStatus: 502 });
  opts.register = (_, context) => { ctx = context; };
  const { results: [result] } = await runProbe(opts);
  assert.equal(result.stage, 'TCP/TLS');
  assert.equal(result.code, 'ECONNREFUSED');
  assert.equal(result.retryable, true);
  assert.equal(result.httpStatus, undefined);
  assert.equal(result.outcome, 'failed');
});

test('桌面检查：未完成协商时撤销，注销关联且不启动下一项', { timeout: 5000 }, async (t) => {
  const controller = new AbortController();
  const proxy = await listen((socket) => socket.once('data', () => controller.abort()));
  t.after(() => proxy.close());
  const opts = options(proxy.port, 'https://example.test/');
  opts.probe.mode = 'full';
  opts.probe.cases.push(
    { caseID: 'socks', protocol: 'SOCKS5', url: 'https://example.test/' },
    { caseID: 'http', protocol: 'HTTP', url: 'http://example.test/' },
  );
  opts.signal = controller.signal;
  let released = 0;
  opts.register = () => () => { released++; };
  const { results } = await runProbe(opts);
  assert.deepEqual(results.map((r) => r.outcome), ['cancelled']);
  assert.equal(released, 1);
});

test('桌面检查：单项期限覆盖本地协商，错误目标在拨号前拒绝', { timeout: 5000 }, async (t) => {
  let accepts = 0;
  const proxy = await listen(() => accepts++);
  t.after(() => proxy.close());
  for (const url of ['https://user:pass@example.test', 'http://example.test/', 'https://example.test:0/', 'https:example.test']) {
    await assert.rejects(runProbe(options(proxy.port, url)), { code: 'ERR_PROBE_CONFIG' });
  }
  const invalid = options(proxy.port, 'https://example.test/');
  const tcp = { mode: 'fixed', probeID: 'check', cases: [{ caseID: 'fixed', protocol: 'TCP' }] };
  await assert.rejects(runProbe({ ...invalid, probe: tcp }), { code: 'ERR_PROBE_CONFIG' });
  tcp.cases[0].url = 'https://example.test/';
  await assert.rejects(runProbe({ ...invalid, fixed: true, probe: tcp }), { code: 'ERR_PROBE_CONFIG' });
  invalid.probe.mode = 'full';
  invalid.probe.cases.push(
    { caseID: 'socks', protocol: 'SOCKS5', url: 'https://example.test/' },
    { caseID: 'socks', protocol: 'HTTP', url: 'http://example.test/' },
  );
  await assert.rejects(runProbe(invalid), { code: 'ERR_PROBE_CONFIG' });
  const opts = options(proxy.port, 'https://example.test');
  opts.register = () => {};
  opts.probe.deadlineMs = 100;
  const { results: [result] } = await runProbe(opts);
  assert.equal(result.outcome, 'failed');
  assert.equal(result.code, 'ETIMEDOUT');
  assert.equal(accepts, 1);
});

test('固定检查在 accept 登记前取消：迟到的连接不可交给业务', { timeout: 5000 }, async (t) => {
  const registry = createProbeRegistry();
  const controller = new AbortController();
  const arrived = Promise.withResolvers();
  const proxy = await listen((socket) => arrived.resolve(socket));
  t.after(() => proxy.close());
  const checking = runProbe({
    host: HOST, port: proxy.port, fixed: true, signal: controller.signal,
    probe: { mode: 'fixed', probeID: 'early', cases: [{ caseID: 'fixed', protocol: 'TCP' }] },
    register: registry.register, onProgress() {},
  });
  // 先让 TCP 建连，但把入口接管推迟到撤销已送达且检查调用返回之后。
  const pending = await arrived.promise;
  const ended = once(pending, 'end');
  pending.resume();
  controller.abort();
  assert.equal((await checking).results[0].outcome, 'cancelled');
  await ended;
  assert.equal(pending.bytesRead, 0);
  registry.accept(pending);
  assert.equal(pending.destroyed, true);
});

test('固定检查：真实出口只建立一次 TCP，目标读到无正文的正常 EOF 而非 RST', { timeout: 10000 }, async (t) => {
  const closed = Promise.withResolvers();
  let count = 0;
  const target = await listen((socket) => {
    count++;
    socket.write('welcome');
    socket.resume();
    socket.once('end', () => socket.end());
    socket.once('close', (hadError) => {
      closed.resolve({ hadError, bytes: socket.bytesRead, ended: socket.readableEnded });
    });
  });
  t.after(() => target.close());
  const fixedTarget = `${HOST}:${target.port}`;
  const route = await createPath('B', { allowTarget: fixedTarget });
  t.after(() => route.close());
  const { client, receive, sample } = await startDesktopClient(t, route.entry.port, {}, ['--target', fixedTarget]);
  const probe = { mode: 'fixed', probeID: 'check', cases: [{ caseID: 'fixed', protocol: 'TCP' }] };
  client.send({ type: 'probe', id: probe.probeID, probe });
  const { data } = await receive('probeResult');
  assert.equal(data.results[0].outcome, 'succeeded');
  assert.deepEqual(await closed.promise, { hadError: false, bytes: 0, ended: true });
  await route.drained();
  assert.equal(count, 1);
  assert.equal((await sample()).downBytes, 0);
});

test('桌面入口：分项关联 IPC 进度与事件，区分目标响应和入口生成的 502', { timeout: 15000 }, async (t) => {
  const route = await createPath('B');
  t.after(() => route.close());
  const secure = await serve(t, https.createServer({ cert: CERT, key: KEY }, (_, res) => res.end('ok')));
  const stalled = Promise.withResolvers();
  const plain = await serve(t, http.createServer((req, res) => {
    if (req.url.endsWith('/broken')) return req.socket.destroy();
    if (req.url.endsWith('/cancelled')) return stalled.resolve();
    res.writeHead(502);
    res.end();
  }));
  const { client, receive, events, progress, port } = await startDesktopClient(t, route.entry.port, {
    NODE_EXTRA_CA_CERTS: CA_FILE,
  });
  assert.ok(port > 0);
  for (const [probeID, outcome, passedCount] of [
    ['origin', 'succeeded', 3], ['broken', 'failed', 2], ['cancelled', 'cancelled', 1],
  ]) {
    const probe = {
      probeID, mode: 'full', deadlineMs: 3000,
      cases: [
        { caseID: 'socks', protocol: 'SOCKS5', url: `https://${HOST}:${secure}/socks` },
        { caseID: 'http', protocol: 'HTTP', url: `http://${EXIT_NAME}:${plain}/${probeID}`, expectedStatus: 502 },
        { caseID: 'connect', protocol: 'CONNECT', url: `https://${HOST}:${secure}/connect` },
      ],
    };
    client.send({ type: 'probe', id: probeID, probe });
    if (probeID === 'cancelled') {
      await stalled.promise;
      client.send({ type: 'cancelProbe', id: probeID });
    }
    const { data, error } = await receive('probeResult');
    assert.equal(error, undefined);
    assert.equal(data.probeID, probeID);
    const [socks, httpResult, connect] = data.results;
    const summaries = events.filter((e) => e.probeID === probeID && e.kind === 'probe.summary');
    assert.equal(summaries.length, 1);
    const [summary] = summaries;
    assert.equal(summary.caseID, undefined);
    assert.equal(summary.totalCount, 3);
    assert.equal(summary.passedCount, passedCount);
    assert.equal(summary.outcome, outcome);
    assert.equal(events.at(-1), summary, '最近事件须保留整次检查结论而非最后一个协议的结果');
    assert.equal(socks.outcome, 'succeeded');
    if (probeID !== 'cancelled') assert.equal(connect.outcome, 'succeeded');
    if (probeID === 'origin') {
      assert.equal(httpResult.outcome, 'succeeded');
      assert.equal(httpResult.httpStatus, 502);
    } else if (probeID === 'cancelled') {
      assert.equal(httpResult.outcome, 'cancelled');
      assert.equal(connect, undefined);
    } else {
      assert.equal(httpResult.outcome, 'failed');
      assert.equal(httpResult.code, 'ERR_INCOMPLETE_RESPONSE');
      assert.equal(httpResult.httpStatus, undefined);
    }
    for (const result of data.results) {
      const belongs = (e) => e.probeID === probeID && e.caseID === result.caseID;
      const steps = progress.filter(belongs);
      assert.deepEqual(steps.slice(0, -1).map((s) => s.stage), ['LOCAL', 'TCP/TLS', 'AUTH', 'OPEN/RESULT', 'RESPONSE']);
      assert.deepEqual(steps.at(-1), result);
      assert.equal(events.filter(belongs).at(-1).kind, `probe.${result.outcome}`);
    }
  }
});
