'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const http = require('node:http');
const net = require('node:net');
const path = require('node:path');
const { spawn } = require('node:child_process');
const { once } = require('node:events');
const { createHttpProxy } = require('../http-proxy.js');
const { derivePsk, serverHandshake, STATUS } = require('../tunnel.js');
const { SocketReader, relay } = require('../util.js');

const ROOT = path.join(__dirname, '..');
const PASSWORD = 'http-regression-password';
const children = [];
const servers = [];
const sockets = new Set();
const agents = new Set();
let proxyPort;
let originA;
let originB;

function track(socket) {
  sockets.add(socket);
  socket.on('error', () => {});
  socket.once('close', () => sockets.delete(socket));
  return socket;
}

async function listen(server, host = '127.0.0.1') {
  servers.push(server);
  server.on('connection', track);
  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(0, host, resolve);
  });
  return server.address().port;
}

async function freePort() {
  const server = net.createServer();
  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', resolve);
  });
  const port = server.address().port;
  await new Promise((resolve) => server.close(resolve));
  return port;
}

async function startProcess(args) {
  const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => !key.startsWith('TUNNEL_')));
  const child = spawn(process.execPath, args, { cwd: ROOT, env, stdio: ['ignore', 'pipe', 'pipe'] });
  children.push(child);
  await new Promise((resolve, reject) => {
    let log = '';
    const timer = setTimeout(() => reject(new Error(`等待监听超时: ${log}`)), 8_000);
    child.stdout.on('data', (chunk) => {
      log += chunk;
      if (log.includes('已监听')) {
        clearTimeout(timer);
        resolve();
      }
    });
    child.stderr.on('data', (chunk) => { log += chunk; });
    child.once('error', (err) => {
      clearTimeout(timer);
      reject(err);
    });
    child.once('exit', (code, signal) => {
      clearTimeout(timer);
      reject(new Error(`子进程提前退出: code=${code} signal=${signal} ${log}`));
    });
  });
}

async function createOrigin(name, host = '127.0.0.1') {
  const requests = [];
  let connections = 0;
  // 放宽源站限制，确保超长头部是由代理拒绝，而不是源站代为拒绝。
  const server = http.createServer({ maxHeaderSize: 64 * 1024 }, (request, response) => {
    const chunks = [];
    request.on('data', (chunk) => chunks.push(chunk));
    request.on('end', () => {
      const received = {
        origin: name,
        method: request.method,
        path: new URL(request.url, 'http://origin.invalid').pathname,
        authorization: request.headers.authorization ?? null,
        body: Buffer.concat(chunks).toString(),
        trailers: request.trailers,
      };
      requests.push(received);
      const body = JSON.stringify(received);
      response.writeHead(200, { 'content-type': 'application/json', 'content-length': Buffer.byteLength(body) });
      response.end(body);
    });
  });
  server.on('connection', () => { connections += 1; });
  const port = await listen(server, host);
  return { port, requests, host, get connections() { return connections; }, url: `http://${host.includes(':') ? `[${host}]` : host}:${port}` };
}

function proxyRequest({ target, agent, method = 'GET', headers = {}, body = '', trailers = {}, maxHeaderSize }) {
  return new Promise((resolve, reject) => {
    let socket;
    const request = http.request({ host: '127.0.0.1', port: proxyPort, path: target, method, agent, headers, maxHeaderSize }, (response) => {
      const chunks = [];
      response.on('data', (chunk) => chunks.push(chunk));
      response.once('error', reject);
      response.once('end', () => resolve({
        status: response.statusCode, body: Buffer.concat(chunks).toString(), socket,
        headers: response.headers, trailers: response.trailers,
      }));
    });
    request.maxHeadersCount = 0;
    request.on('socket', (value) => { socket = value; });
    request.once('error', reject);
    request.addTrailers(trailers);
    request.end(body);
  });
}

async function rawRequest(parts, { halfClose = false } = {}) {
  const socket = track(net.connect({ host: '127.0.0.1', port: proxyPort }));
  const response = new Promise((resolve, reject) => {
    const chunks = [];
    socket.on('data', (chunk) => chunks.push(chunk));
    socket.once('error', reject);
    socket.once('end', () => {
      socket.destroy();
      resolve(Buffer.concat(chunks));
    });
  });
  await once(socket, 'connect');
  socket.setNoDelay(true);
  for (const part of parts) {
    await new Promise((resolve, reject) => socket.write(part, (err) => err ? reject(err) : resolve()));
    if (parts.length > 1) await new Promise(setImmediate);
  }
  if (halfClose) socket.end();
  return response;
}

function parseResponses(raw) {
  const responses = [];
  let offset = 0;
  while (offset < raw.length) {
    const end = raw.indexOf('\r\n\r\n', offset);
    assert.notEqual(end, -1, '响应应包含完整头部');
    const head = raw.subarray(offset, end).toString('latin1');
    const size = /\r\ncontent-length:\s*(\d+)/i.exec(head);
    assert.ok(size, '测试源站的响应应保留 Content-Length');
    const bodyStart = end + 4;
    const bodyEnd = bodyStart + Number(size[1]);
    assert.ok(bodyEnd <= raw.length, '响应正文不应被截断');
    responses.push({ status: Number(head.split(' ')[1]), body: JSON.parse(raw.subarray(bodyStart, bodyEnd).toString()) });
    offset = bodyEnd;
  }
  return responses;
}

test.before(async () => {
  originA = await createOrigin('A');
  originB = await createOrigin('B');
  const serverPort = await freePort();
  proxyPort = await freePort();
  await startProcess(['server.js', '--host', '127.0.0.1', '--port', String(serverPort), '--password', PASSWORD]);
  await startProcess(['client.js', '--server', `127.0.0.1:${serverPort}`, '--port', String(proxyPort), '--password', PASSWORD]);
});

test.after(async () => {
  for (const agent of agents) agent.destroy();
  for (const socket of sockets) socket.destroy();
  await Promise.all(children.map(async (child) => {
    if (child.exitCode !== null || child.signalCode !== null) return;
    const exited = once(child, 'exit');
    child.kill('SIGTERM');
    await exited;
  }));
  await Promise.all(servers.map((server) => new Promise((resolve) => {
    if (!server.listening) return resolve();
    server.close(resolve);
  })));
});

test('HTTP keep-alive：同一代理连接 A→B→A 按每次目标路由且不泄漏凭据或正文', { timeout: 10_000 }, async () => {
  const agent = new http.Agent({ keepAlive: true, maxSockets: 1 });
  agents.add(agent);
  const aBefore = originA.requests.length;
  const bBefore = originB.requests.length;
  const first = await proxyRequest({ target: `${originA.url}/first`, agent });
  const second = await proxyRequest({
    target: `${originB.url}/private`, agent, method: 'POST',
    headers: { authorization: 'Bearer only-for-B', 'content-type': 'text/plain' }, body: 'body-only-for-B',
  });
  const third = await proxyRequest({ target: `${originA.url}/third`, agent });
  assert.equal(first.socket, second.socket, '回归必须实际复用同一个代理 socket');
  assert.equal(second.socket, third.socket);
  assert.deepEqual([first, second, third].map((response) => response.status), [200, 200, 200]);
  assert.deepEqual([first, second, third].map((response) => JSON.parse(response.body).origin), ['A', 'B', 'A']);
  assert.deepEqual(originA.requests.slice(aBefore).map((request) => request.path), ['/first', '/third']);
  assert.deepEqual(originB.requests.slice(bBefore).map((request) => [request.path, request.authorization, request.body]), [
    ['/private', 'Bearer only-for-B', 'body-only-for-B'],
  ]);
  agent.destroy();
  agents.delete(agent);
});

test('HTTP pipeline：DELETE 分块上传及 trailer 不吞掉下一跨目标请求，响应保持顺序', { timeout: 10_000 }, async () => {
  const aBefore = originA.requests.length;
  const bBefore = originB.requests.length;
  const raw = await rawRequest([Buffer.from(
    `DELETE ${originA.url}/chunked HTTP/1.1\r\nHost: 127.0.0.1:${originA.port}\r\nTransfer-Encoding: chunked\r\nTrailer: X-Request-End\r\n\r\n` +
    '5\r\nhello\r\n6\r\n world\r\n0\r\nX-Request-End: upload-complete\r\n\r\n' +
    `GET ${originB.url}/after-upload HTTP/1.1\r\nHost: 127.0.0.1:${originB.port}\r\nConnection: close\r\n\r\n`,
  )]);
  const responses = parseResponses(raw);
  assert.deepEqual(responses.map((response) => response.status), [200, 200]);
  assert.deepEqual(responses.map((response) => [response.body.origin, response.body.path]), [['A', '/chunked'], ['B', '/after-upload']]);
  assert.equal(originA.requests[aBefore].body, 'hello world');
  assert.equal(originA.requests[aBefore].method, 'DELETE');
  assert.deepEqual(originA.requests[aBefore].trailers, { 'x-request-end': 'upload-complete' });
  assert.equal(originA.requests.length, aBefore + 1);
  assert.equal(originB.requests.length, bBefore + 1);
});

test('HTTP 头部上限：整块与拆分写入的超长头部均返回 400，且不连接源站', { timeout: 10_000 }, async () => {
  for (const split of [false, true]) {
    const before = originA.requests.length;
    const connectionsBefore = originA.connections;
    const request = Buffer.from(
      `GET ${originA.url}/too-large HTTP/1.1\r\nHost: 127.0.0.1:${originA.port}\r\nX-Large: ${'x'.repeat(17_000)}\r\nConnection: close\r\n\r\n`,
    );
    const response = await rawRequest(split ? [request.subarray(0, 8_000), request.subarray(8_000)] : [request]);
    assert.match(response.toString('latin1'), /^HTTP\/1\.1 400 /);
    assert.equal(originA.requests.length, before, '超长头部不应送到源站');
    assert.equal(originA.connections, connectionsBefore, '拒绝超长头部时不应建立源站 TCP 连接');
  }
});

test('HTTP 头部上限不计入紧随头部、同次写入的大正文', { timeout: 10_000 }, async () => {
  const body = 'body-data-'.repeat(8_000);
  const request = Buffer.from(
    `POST ${originA.url}/large-body HTTP/1.1\r\nHost: 127.0.0.1:${originA.port}\r\nContent-Length: ${Buffer.byteLength(body)}\r\nConnection: close\r\n\r\n${body}`,
  );
  const [response] = parseResponses(await rawRequest([request]));
  assert.equal(response.status, 200);
  assert.equal(response.body.origin, 'A');
  assert.equal(response.body.body, body);
});

test('HTTP 绝对地址：IPv6 字面量目标通过真实代理访问成功', { timeout: 10_000 }, async (t) => {
  let origin;
  try {
    origin = await createOrigin('IPv6', '::1');
  } catch (err) {
    if (['EAFNOSUPPORT', 'EADDRNOTAVAIL', 'EPROTONOSUPPORT'].includes(err.code)) {
      t.skip(`本机无法监听 IPv6 回环: ${err.code}`);
      return;
    }
    throw err;
  }
  const response = await proxyRequest({ target: `${origin.url}/ipv6`, agent: false });
  assert.equal(response.status, 200);
  assert.equal(JSON.parse(response.body).origin, 'IPv6');
  assert.deepEqual(origin.requests.map((request) => request.path), ['/ipv6']);
});

test('HTTP 请求完整发送后立即半关闭，仍收到完整源站响应', { timeout: 10_000 }, async () => {
  const body = 'half-close-body-'.repeat(2_000);
  const request = Buffer.from(
    `POST ${originB.url}/half-close HTTP/1.1\r\nHost: 127.0.0.1:${originB.port}\r\nContent-Length: ${Buffer.byteLength(body)}\r\nConnection: close\r\n\r\n${body}`,
  );
  const [response] = parseResponses(await rawRequest([request], { halfClose: true }));
  assert.equal(response.status, 200);
  assert.equal(response.body.origin, 'B');
  assert.equal(response.body.body, body);
});

test('HTTP 不裁剪 2000 项后的合法字段，并透传大于 16 KiB 的源站 Set-Cookie', { timeout: 10_000 }, async () => {
  const smallHeaders = Object.fromEntries(Array.from({ length: 2_100 }, (_, index) => [index.toString(36), 'x']));
  const cookie = `session=${'x'.repeat(20 * 1024)}`;
  const source = http.createServer({ maxHeaderSize: 64 * 1024 }, (request, response) => {
    const body = JSON.stringify({ tail: request.headers['x-request-tail'] });
    response.writeHead(200, {
      ...smallHeaders,
      'set-cookie': [cookie],
      'x-response-tail': 'preserved-response-tail',
      'content-length': Buffer.byteLength(body),
    });
    response.end(body);
  });
  source.maxHeadersCount = 0;
  const sourcePort = await listen(source);
  const response = await proxyRequest({
    target: `http://127.0.0.1:${sourcePort}/many-headers`, agent: false,
    headers: { ...smallHeaders, 'x-request-tail': 'preserved-request-tail' },
    maxHeaderSize: 64 * 1024,
  });
  assert.equal(response.status, 200);
  assert.equal(JSON.parse(response.body).tail, 'preserved-request-tail');
  assert.equal(response.headers['x-response-tail'], 'preserved-response-tail');
  assert.deepEqual(response.headers['set-cookie'], [cookie]);
});

test('HTTP GET 分块正文与请求、响应 trailers 均保留', { timeout: 10_000 }, async () => {
  const source = http.createServer((request, response) => {
    const chunks = [];
    request.on('data', (chunk) => chunks.push(chunk));
    request.on('end', () => {
      response.writeHead(200, { 'transfer-encoding': 'chunked', trailer: 'X-Response-End' });
      response.write(JSON.stringify({ method: request.method, body: Buffer.concat(chunks).toString(), trailers: request.trailers }));
      response.addTrailers({ 'x-response-end': 'response-complete' });
      response.end();
    });
  });
  const sourcePort = await listen(source);
  const response = await proxyRequest({
    target: `http://127.0.0.1:${sourcePort}/get-with-body`, agent: false, method: 'GET',
    headers: { 'transfer-encoding': 'chunked', trailer: 'X-Request-End' },
    body: 'get-request-body', trailers: { 'x-request-end': 'request-complete' },
  });
  assert.equal(response.status, 200);
  assert.deepEqual(JSON.parse(response.body), {
    method: 'GET', body: 'get-request-body', trailers: { 'x-request-end': 'request-complete' },
  });
  assert.deepEqual(response.trailers, { 'x-response-end': 'response-complete' });
});

test('HTTP CONNECT：等待目标状态期间到达的乐观发送字节不丢失', { timeout: 10_000 }, async (t) => {
  const psk = derivePsk(PASSWORD);
  const echo = net.createServer((socket) => socket.pipe(socket));
  const echoPort = await listen(echo);
  let releaseStatus;
  const statusGate = new Promise((resolve) => { releaseStatus = resolve; });
  t.after(releaseStatus);
  let resolveTarget;
  let rejectTarget;
  const targetReady = new Promise((resolve, reject) => { resolveTarget = resolve; rejectTarget = reject; });
  const gateway = net.createServer({ allowHalfOpen: true }, (raw) => {
    serverHandshake(raw, psk).then(async (tunnel) => {
      const target = await tunnel.readTarget();
      resolveTarget(target);
      await statusGate;
      const upstream = track(net.connect({ host: target.host, port: target.port, allowHalfOpen: true }));
      await once(upstream, 'connect');
      tunnel.write(Buffer.from([STATUS.OK]));
      relay(tunnel, upstream);
    }).catch((err) => {
      rejectTarget(err);
      raw.destroy();
    });
  });
  const gatewayPort = await listen(gateway);
  const accept = createHttpProxy({ psk, server: { host: '127.0.0.1', port: gatewayPort }, connectTimeoutMs: 5_000 });
  let local;
  const proxy = net.createServer({ allowHalfOpen: true }, (socket) => {
    local = socket;
    accept(socket, new SocketReader(socket));
  });
  const port = await listen(proxy);
  const client = track(net.connect({ host: '127.0.0.1', port }));
  await once(client, 'connect');
  const initial = Buffer.from('first-optimistic-bytes');
  const later = Buffer.from('later-optimistic-bytes');
  const expected = Buffer.concat([initial, later]);
  const request = Buffer.from(`CONNECT 127.0.0.1:${echoPort} HTTP/1.1\r\nHost: 127.0.0.1:${echoPort}\r\n\r\n`);
  const response = new Promise((resolve, reject) => {
    const chunks = [];
    client.on('data', (chunk) => {
      chunks.push(chunk);
      const all = Buffer.concat(chunks);
      const end = all.indexOf('\r\n\r\n');
      if (end !== -1 && all.length >= end + 4 + expected.length) resolve(all);
    });
    client.once('error', reject);
    client.once('end', () => reject(new Error('CONNECT 在全部乐观发送数据返回前结束')));
  });
  response.catch(() => {}); // 放行条件失败时仍由清理钩子关闭连接，不产生悬空拒绝。
  client.write(Buffer.concat([request, initial]));
  assert.deepEqual(await targetReady, { host: '127.0.0.1', port: echoPort });
  client.write(later);
  // 以代理已接收字节数作为放行条件；不依赖一个猜测的网络延迟。
  const deadline = Date.now() + 3_000;
  while (local.bytesRead < request.length + expected.length && Date.now() < deadline) await new Promise(setImmediate);
  assert.ok(local.bytesRead >= request.length + expected.length, '代理应在目标状态放行前收到两段乐观发送数据');
  releaseStatus();
  const received = await response;
  const end = received.indexOf('\r\n\r\n');
  assert.match(received.subarray(0, end).toString(), /^HTTP\/1\.1 200 /);
  assert.deepEqual(received.subarray(end + 4), expected);
  client.destroy();
});
