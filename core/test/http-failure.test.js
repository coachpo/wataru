'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const http = require('node:http');
const net = require('node:net');
const tls = require('node:tls');
const { once } = require('node:events');
const { setTimeout: delay } = require('node:timers/promises');
const { createHttpProxy } = require('../src/client/http-proxy.js');
const { serverHandshake } = require('../src/tunnel/handshake.js');
const { STATUS } = require('../src/tunnel/protocol.js');
const { SocketReader } = require('../src/shared/socket-reader.js');
const { dial } = require('../src/server/dial.js');
const { relay } = require('../src/shared/relay.js');
const { TOKEN, serverOptions, clientConfig } = require('./fixtures/tls.js');

function deferred() {
  let resolve;
  const promise = new Promise((done) => { resolve = done; });
  return { promise, resolve };
}

async function deadline(promise, message, milliseconds = 2_000) {
  let timer;
  try {
    return await Promise.race([
      promise,
      new Promise((_, reject) => { timer = setTimeout(() => reject(new Error(message)), milliseconds); }),
    ]);
  } finally {
    clearTimeout(timer);
  }
}

function fixture(t) {
  const sockets = new Set();
  const servers = new Set();
  const track = (socket) => {
    sockets.add(socket);
    socket.on('error', () => {});
    socket.once('close', () => sockets.delete(socket));
    return socket;
  };
  t.after(async () => {
    for (const socket of sockets) socket.destroy();
    await Promise.all([...servers].map((server) => new Promise((resolve) => server.close(resolve))));
  });
  const listen = async (server) => {
    servers.add(server);
    server.on('connection', track);
    await new Promise((resolve, reject) => {
      server.once('error', reject);
      server.listen(0, '127.0.0.1', resolve);
    });
    return server.address().port;
  };
  const gateway = async (beforeStatus = async () => {}, heartbeatMs) => {
    let count = 0;
    const server = tls.createServer(serverOptions(), (raw) => {
      track(raw);
      const id = ++count;
      serverHandshake(raw, TOKEN, heartbeatMs).then(async (tunnel) => {
        const target = await tunnel.readTarget();
        const upstream = track(await dial({ ...target, timeoutMs: 2_000 }));
        await beforeStatus({ id, raw, tunnel, upstream, target });
        if (tunnel.destroyed) {
          upstream.destroy();
          return;
        }
        tunnel.write(Buffer.from([STATUS.OK]));
        tunnel.monitor();
        relay(tunnel, upstream);
      }).catch(() => raw.destroy());
    });
    return { port: await listen(server), count: () => count };
  };
  const proxy = async (serverPort, onConnection = () => {}, options = {}) => {
    const accept = createHttpProxy(clientConfig(serverPort, 2_000, options));
    return listen(net.createServer({ allowHalfOpen: true }, (socket) => {
      onConnection(socket);
      accept(socket, new SocketReader(socket));
    }));
  };
  const connect = async (port) => {
    const socket = track(net.connect({ host: '127.0.0.1', port }));
    await once(socket, 'connect');
    return socket;
  };
  return { track, listen, gateway, proxy, connect };
}

function observe(socket) {
  const chunks = [];
  const errors = [];
  const waiting = new Set();
  let ended = false;
  let closed = false;
  const data = () => Buffer.concat(chunks);
  const settle = () => {
    for (const waiter of waiting) {
      if (waiter.predicate(data())) {
        waiting.delete(waiter);
        waiter.resolve(data());
      } else if (closed) {
        waiting.delete(waiter);
        waiter.reject(new Error('连接在等待的响应到达前关闭'));
      }
    }
  };
  const done = new Promise((resolve) => socket.once('close', () => {
    closed = true;
    settle();
    resolve();
  }));
  socket.on('data', (chunk) => { chunks.push(chunk); settle(); });
  socket.on('error', (error) => errors.push(error));
  socket.once('end', () => { ended = true; });
  return {
    data, errors, done,
    ended: () => ended,
    until(predicate) {
      if (predicate(data())) return Promise.resolve(data());
      if (closed) return Promise.reject(new Error('连接已经关闭'));
      return new Promise((resolve, reject) => waiting.add({ predicate, resolve, reject }));
    },
  };
}

function absolute(port, path) {
  return `http://127.0.0.1:${port}${path}`;
}

async function streamWhile(response, wait) {
  response.writeHead(200, { 'content-length': '100' });
  let written = 0;
  const progress = setInterval(() => {
    response.write('x');
    written++;
  }, 100);
  try {
    await wait();
  } finally {
    clearInterval(progress);
  }
  assert.ok(written > 0);
  response.end('x'.repeat(100 - written));
}

function responseBodies(wire) {
  const result = [];
  let offset = 0;
  while (offset < wire.length) {
    const split = wire.indexOf('\r\n\r\n', offset);
    assert.notEqual(split, -1, '响应应有完整头部');
    const head = wire.subarray(offset, split).toString('latin1');
    const size = /\r\ncontent-length:\s*(\d+)/i.exec(head);
    assert.ok(size, '测试响应必须有 Content-Length');
    const bodyStart = split + 4;
    const end = bodyStart + Number(size[1]);
    assert.ok(end <= wire.length, '响应正文不得截断');
    result.push({ status: Number(head.split(' ')[1]), body: wire.subarray(bodyStart, end).toString() });
    offset = end;
  }
  return result;
}

test('HTTP 后序解析错误不能补进已开始的响应正文', { timeout: 5_000 }, async (t) => {
  const env = fixture(t);
  const errorReply = 'HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n';
  const prefix = 'A'.repeat(50);
  const declared = prefix.length + Buffer.byteLength(errorReply);
  const origin = await env.listen(http.createServer({ maxHeaderSize: 64 * 1024 }, (_request, response) => {
    response.writeHead(200, { 'content-length': declared });
    response.write(prefix);
  }));
  const gateway = await env.gateway();
  const client = await env.connect(await env.proxy(gateway.port));
  const observed = observe(client);
  client.write(`GET ${absolute(origin, '/first')} HTTP/1.1\r\nHost: localhost\r\n\r\n`);
  await deadline(observed.until((wire) => wire.includes(prefix)), '首个正文前缀没有到达');
  client.write(`GET ${absolute(origin, '/second')} HTTP/1.1\r\nHost: localhost\r\nCookie: ${'x'.repeat(17_000)}\r\n\r\n`);
  await deadline(observed.done, '解析失败后连接没有关闭');
  const wire = observed.data();
  const split = wire.indexOf('\r\n\r\n');
  assert.match(wire.subarray(0, split).toString(), /^HTTP\/1\.1 200 /);
  assert.equal(wire.subarray(split + 4).includes(errorReply), false, '400 不得成为前序响应正文');
  assert.ok(wire.length - split - 4 < declared, '失败响应不得伪装为长度完整的成功正文');
  assert.ok(observed.errors.some((error) => error.code === 'ECONNRESET'));
});

test('HTTP 后序解析错误不能冒充尚未开始的首个响应', { timeout: 5_000 }, async (t) => {
  const env = fixture(t);
  const firstReceived = deferred();
  const origin = await env.listen(http.createServer(() => firstReceived.resolve()));
  const gateway = await env.gateway();
  const client = await env.connect(await env.proxy(gateway.port));
  const observed = observe(client);
  client.write(`GET ${absolute(origin, '/first')} HTTP/1.1\r\nHost: localhost\r\n\r\n`);
  await deadline(firstReceived.promise, '源站没有收到首个请求');
  client.write(`GET ${absolute(origin, '/second')} HTTP/1.1\r\nHost: localhost\r\nCookie: ${'x'.repeat(17_000)}\r\n\r\n`);
  await deadline(observed.done, '解析失败后连接没有关闭');
  assert.equal(observed.data().length, 0, '不能将第二请求的 400 错配给首个请求');
  assert.ok(observed.errors.some((error) => error.code === 'ECONNRESET'));
});

test('HTTP 首次请求超限仍明确返回 400 且不建立隧道', { timeout: 5_000 }, async (t) => {
  const env = fixture(t);
  const gateway = await env.gateway();
  const client = await env.connect(await env.proxy(gateway.port));
  const observed = observe(client);
  client.write(`GET http://target.invalid/ HTTP/1.1\r\nHost: target.invalid\r\nCookie: ${'x'.repeat(17_000)}\r\n\r\n`);
  await deadline(observed.done, '超限请求没有结束');
  assert.match(observed.data().toString(), /^HTTP\/1\.1 400 /);
  assert.equal(gateway.count(), 0);
});

test('HTTP/1.0 关闭分帧的隧道截断必须传播为应用 TCP 错误', { timeout: 5_000 }, async (t) => {
  const env = fixture(t);
  const prefixReceived = deferred();
  const gateway = await env.listen(tls.createServer(serverOptions(), (raw) => {
    env.track(raw);
    serverHandshake(raw, TOKEN).then(async (tunnel) => {
      await tunnel.readTarget();
      const headReceived = deferred();
      let request = '';
      tunnel.on('data', (chunk) => {
        request += chunk;
        if (request.includes('\r\n\r\n')) headReceived.resolve();
      });
      tunnel.write(Buffer.from([STATUS.OK]));
      await headReceived.promise;
      tunnel.write(Buffer.from('HTTP/1.0 200 OK\r\n\r\nvalid-prefix'));
      await prefixReceived.promise;
      // TLS 本身正常结束，但应用 DATA 被截断且缺少 END，仍须向本地传播失败。
      const payload = Buffer.from('lost-final-data');
      const frame = Buffer.alloc(3 + payload.length);
      frame.writeUInt16BE(payload.length, 1);
      payload.copy(frame, 3);
      raw.end(frame.subarray(0, -5));
    }).catch(() => raw.destroy());
  }));
  const client = await env.connect(await env.proxy(gateway));
  const observed = observe(client);
  client.write('GET http://target.invalid/ HTTP/1.0\r\nHost: target.invalid\r\n\r\n');
  await deadline(observed.until((wire) => wire.includes('valid-prefix')), '响应前缀没有到达');
  prefixReceived.resolve();
  await deadline(observed.done, '截断后应用连接没有结束');
  assert.equal(observed.ended(), false, '未完成的关闭分帧响应不得变成正常 EOF');
  assert.ok(observed.errors.some((error) => error.code === 'ECONNRESET'));
});

test('HTTP 非安全 pipeline 保持 PUT 再 GET 的源站处理顺序', { timeout: 5_000 }, async (t) => {
  const env = fixture(t);
  const firstReady = deferred();
  const firstStatus = deferred();
  const readProcessed = deferred();
  t.after(() => firstStatus.resolve());
  const received = [];
  let state = 0;
  let processing = Promise.resolve();
  const origin = await env.listen(http.createServer((request, response) => {
    received.push(request.method);
    processing = processing.then(async () => {
      if (request.method === 'PUT') {
        const chunks = [];
        for await (const chunk of request) chunks.push(chunk);
        state = Number(Buffer.concat(chunks).toString());
        response.end('stored');
      } else {
        response.end(String(state));
        readProcessed.resolve();
      }
    });
  }));
  const gateway = await env.gateway(async ({ id }) => {
    if (id === 1) {
      firstReady.resolve();
      await firstStatus.promise;
    }
  });
  const client = await env.connect(await env.proxy(gateway.port));
  const observed = observe(client);
  client.write(`PUT ${absolute(origin, '/state')} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 1\r\n\r\n1` +
    `GET ${absolute(origin, '/state')} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n`);
  await deadline(firstReady.promise, '首条隧道未到达状态门控');
  // 允许观察 GET 抢先到达，但 PUT 的放行不能依赖 GET，否则串行调度会死锁。
  let timer;
  await Promise.race([readProcessed.promise, new Promise((resolve) => { timer = setTimeout(resolve, 50); })]);
  clearTimeout(timer);
  firstStatus.resolve();
  await deadline(observed.done, 'pipeline 没有完成');
  assert.deepEqual(received, ['PUT', 'GET']);
  assert.deepEqual(responseBodies(observed.data()), [{ status: 200, body: 'stored' }, { status: 200, body: '1' }]);
});

test('HTTP 安全 GET pipeline 仍可并发建链且按请求顺序响应', { timeout: 5_000 }, async (t) => {
  const env = fixture(t);
  const firstStatus = deferred();
  const secondReceived = deferred();
  t.after(() => firstStatus.resolve());
  const origin = await env.listen(http.createServer((request, response) => {
    const path = new URL(request.url, 'http://source.invalid').pathname;
    if (path === '/second') secondReceived.resolve();
    response.end(path);
  }));
  const gateway = await env.gateway(async ({ id }) => {
    if (id === 1) await firstStatus.promise;
  });
  const client = await env.connect(await env.proxy(gateway.port));
  const observed = observe(client);
  client.write(`GET ${absolute(origin, '/first')} HTTP/1.1\r\nHost: localhost\r\n\r\n` +
    `GET ${absolute(origin, '/second')} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n`);
  await deadline(secondReceived.promise, '安全 GET 不应被前一条 GET 的建链等待阻塞');
  firstStatus.resolve();
  await deadline(observed.done, '安全 pipeline 没有完成');
  assert.deepEqual(responseBodies(observed.data()), [{ status: 200, body: '/first' }, { status: 200, body: '/second' }]);
});

test('HTTP pipeline CONNECT 不得将状态行插进尚未完成的普通响应', { timeout: 5_000 }, async (t) => {
  const env = fixture(t);
  const releaseFirst = deferred();
  t.after(() => releaseFirst.resolve());
  const origin = await env.listen(http.createServer((_request, response) => {
    response.writeHead(200, { 'content-length': '8' });
    response.write('1234');
    releaseFirst.promise.then(() => response.end('5678'));
  }));
  const echo = await env.listen(net.createServer({ allowHalfOpen: true }, (socket) => socket.pipe(socket)));
  const gateway = await env.gateway();
  let accepted;
  const proxy = await env.proxy(gateway.port, (socket) => { accepted = socket; });
  const client = await env.connect(proxy);
  const observed = observe(client);
  const first = Buffer.from(`GET ${absolute(origin, '/first')} HTTP/1.1\r\nHost: localhost\r\n\r\n`);
  client.write(first);
  const prefix = await deadline(observed.until((wire) => {
    const split = wire.indexOf('\r\n\r\n');
    return split !== -1 && wire.length >= split + 8;
  }), '首个响应前缀没有到达');
  const bodyStart = prefix.indexOf('\r\n\r\n') + 4;
  assert.equal(prefix.subarray(bodyStart).toString(), '1234');
  const payload = Buffer.from('optimistic-data');
  const connect = Buffer.concat([
    Buffer.from(`CONNECT 127.0.0.1:${echo} HTTP/1.1\r\nHost: 127.0.0.1:${echo}\r\n\r\n`), payload,
  ]);
  client.write(connect);
  const receiveDeadline = Date.now() + 2_000;
  while (accepted.bytesRead < first.length + connect.length) {
    if (accepted.destroyed || Date.now() >= receiveDeadline) throw new Error('代理未收到 CONNECT 与乐观发送数据');
    await new Promise(setImmediate);
  }
  // 首响应的放行不能依赖 CONNECT，否则有序调度会死锁。
  await new Promise((resolve) => setTimeout(resolve, 50));
  assert.equal(observed.data().length - bodyStart, 4, 'CONNECT 状态行不得混入首个正文');
  releaseFirst.resolve();
  const wire = await deadline(observed.until((bytes) => {
    const second = bytes.subarray(bodyStart + 8);
    const split = second.indexOf('\r\n\r\n');
    return split !== -1 && second.length >= split + 4 + payload.length;
  }), 'CONNECT 未在完整首响应之后建立');
  assert.equal(wire.subarray(bodyStart, bodyStart + 8).toString(), '12345678');
  const second = wire.subarray(bodyStart + 8);
  const split = second.indexOf('\r\n\r\n');
  assert.match(second.subarray(0, split).toString(), /^HTTP\/1\.1 200 /);
  assert.deepEqual(second.subarray(split + 4), payload);
});

test('HTTP 提前 413 后必须安全排空上传或明确关闭连接', { timeout: 5_000 }, async (t) => {
  const env = fixture(t);
  let requests = 0;
  const origin = await env.listen(http.createServer((request, response) => {
    requests += 1;
    if (request.url.includes('/reject')) {
      response.writeHead(413, { 'content-length': '0', connection: 'close' });
      response.end();
    } else response.end('followup');
  }));
  const gateway = await env.gateway();
  const client = await env.connect(await env.proxy(gateway.port));
  const observed = observe(client);
  client.write(`POST ${absolute(origin, '/reject')} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 524288\r\n\r\nx`);
  const first = await deadline(observed.until((wire) => wire.includes('\r\n\r\n')), '没有收到提前响应');
  assert.match(first.toString(), /^HTTP\/1\.1 413 /);
  if (/\r\nconnection:\s*close\r\n/i.test(first.toString())) {
    await deadline(observed.done, '宣告 close 后没有关闭连接');
    assert.equal(requests, 1);
    return;
  }
  client.write(Buffer.concat([
    Buffer.alloc(524287, 'x'),
    Buffer.from(`GET ${absolute(origin, '/next')} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n`),
  ]));
  await deadline(observed.done, '宣告 keep-alive 后没有消费剩余正文及下一请求');
  assert.deepEqual(responseBodies(observed.data()), [{ status: 413, body: '' }, { status: 200, body: 'followup' }]);
  assert.equal(requests, 2);
});

test('HTTP 客户端取消后，排队中的请求不得继续拨号', { timeout: 5_000 }, async (t) => {
  const env = fixture(t);
  const firstReady = deferred();
  const firstClosed = deferred();
  const firstStatus = deferred();
  t.after(() => firstStatus.resolve());
  const origin = await env.listen(http.createServer((_request, response) => response.end('ok')));
  const gateway = await env.gateway(async ({ id, raw }) => {
    if (id === 1) {
      raw.once('close', () => firstClosed.resolve());
      firstReady.resolve();
      await firstStatus.promise;
    }
  });
  const proxyPort = await env.proxy(gateway.port);
  const client = await env.connect(proxyPort);
  const observed = observe(client);
  client.write(`PUT ${absolute(origin, '/cancel')} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 1\r\n\r\nx` +
    `GET ${absolute(origin, '/queued')} HTTP/1.1\r\nHost: localhost\r\n\r\n`);
  await deadline(firstReady.promise, '首条请求未到达门控');
  client.resetAndDestroy();
  await deadline(observed.done, '本地取消未关闭');
  await deadline(firstClosed.promise, '本地取消没有传播到在途隧道');
  firstStatus.resolve();
  const probe = await env.connect(proxyPort);
  const result = observe(probe);
  probe.write(`GET ${absolute(origin, '/probe')} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n`);
  await deadline(result.done, '取消后代理不能继续服务');
  assert.deepEqual(responseBodies(result.data()), [{ status: 200, body: 'ok' }]);
  assert.equal(gateway.count(), 2, '仅首条取消请求与独立探测请求可以建立隧道');
});

test('HTTP 两条已发送的 GET 后排队 CONNECT，应用取消仍释放全部隧道', { timeout: 5_000 }, async (t) => {
  const env = fixture(t);
  const started = deferred();
  const closed = deferred();
  let requests = 0;
  let closures = 0;
  const origin = await env.listen(http.createServer(() => {
    if (++requests === 2) started.resolve();
  }));
  const gateway = await env.gateway(async ({ raw }) => {
    raw.once('close', () => { if (++closures === 2) closed.resolve(); });
  });
  const client = await env.connect(await env.proxy(gateway.port));
  const observed = observe(client);
  client.write(`GET ${absolute(origin, '/wait')} HTTP/1.1\r\nHost: localhost\r\n\r\n`.repeat(2) +
    `CONNECT 127.0.0.1:${origin} HTTP/1.1\r\nHost: localhost\r\n\r\n`);
  await deadline(started.promise, '两个 GET 未到达源站');
  client.resetAndDestroy();
  await deadline(observed.done, '应用连接未关闭');
  await deadline(closed.promise, 'CONNECT 摘除解析器后，后序 GET 隧道仍被占用');
  assert.equal(gateway.count(), 2, '已取消的 CONNECT 不能建链');
});

test('HTTP 无进展期限区分等待响应、已发送前缀和提前响应后的未完上传', { timeout: 8_000 }, async (t) => {
  const env = fixture(t);
  const origin = await env.listen(http.createServer((request, response) => {
    if (request.url.endsWith('/partial')) {
      response.writeHead(200, { 'content-length': '30' });
      response.write('partial-body');
    } else if (request.url.endsWith('/early')) {
      response.writeHead(413, { 'content-length': '0' });
      response.end();
    } else if (request.url.endsWith('/probe')) response.end('ok');
  }));
  const closed = [deferred(), deferred(), deferred()];
  const gateway = await env.gateway(async ({ raw, id }) => {
    raw.once('close', () => closed[id - 1]?.resolve());
  });
  const proxy = await env.proxy(gateway.port, undefined, { stallTimeoutMs: 300 });
  for (const [index, path] of ['/silent', '/partial', '/early'].entries()) {
    const client = await env.connect(proxy);
    const observed = observe(client);
    client.write(path === '/early'
      ? `POST ${absolute(origin, path)} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 1000\r\n\r\nx`
      : `GET ${absolute(origin, path)} HTTP/1.1\r\nHost: localhost\r\n\r\n`);
    await deadline(observed.done, `${path} 无进展后本地连接没有结束`);
    await deadline(closed[index].promise, `${path} 没有释放隧道`);
    if (path === '/silent') {
      assert.deepEqual(responseBodies(observed.data()), [{ status: 504, body: '' }]);
    } else if (path === '/partial') {
      assert.match(observed.data().toString(), /^HTTP\/1\.1 200 [\s\S]*\r\n\r\npartial-body$/);
      assert.ok(observed.errors.some((err) => err.code === 'ECONNRESET'), '已发送的响应必须明确失败');
      assert.equal(observed.ended(), false);
    } else {
      assert.deepEqual(responseBodies(observed.data()), [{ status: 413, body: '' }]);
    }
  }
  const probe = await env.connect(proxy);
  const observed = observe(probe);
  probe.write(`GET ${absolute(origin, '/probe')} HTTP/1.1\r\nHost: localhost\r\n\r\n`);
  await deadline(observed.done, '完整响应后的空闲 keep-alive 没有结束');
  assert.deepEqual(responseBodies(observed.data()), [{ status: 200, body: 'ok' }]);
  assert.ok(observed.ended(), '正常空闲回收应该发送 FIN');
});

test('HTTP 无进展期限只由对应请求刷新，排队等待发送的完整响应不能误伤前序', { timeout: 10_000 }, async (t) => {
  const env = fixture(t);
  const ready = deferred();
  const timedOut = deferred();
  const streams = new Map();
  const transports = new Map();
  let probeReceived = false;
  const origin = await env.listen(http.createServer((request, response) => {
    const path = new URL(request.url, 'http://source.invalid').pathname;
    streams.set(path, response);
    if (path === '/ready') response.end('ready');
    if (path === '/silent') {
      // 该 GET 没有正文，首部之后的 TLS 应用流量仅来自隧道控制帧。
      transports.get(request.socket.remotePort).once('data', () => { probeReceived = true; });
      request.socket.once('close', () => timedOut.resolve());
    }
    if (streams.size === 3) ready.resolve();
  }));
  const gateway = await env.gateway(async ({ upstream, raw }) => {
    transports.set(upstream.localPort, raw);
  });
  const client = await env.connect(await env.proxy(gateway.port, undefined, { heartbeatTimeoutMs: 1_200, stallTimeoutMs: 1_500 }));
  const observed = observe(client);
  client.write(['/stream', '/ready', '/silent'].map((path) =>
    `GET ${absolute(origin, path)} HTTP/1.1\r\nHost: localhost\r\n\r\n`).join(''));
  await deadline(ready.promise, '并行请求没有全部送达');
  await streamWhile(streams.get('/stream'), () => deadline(timedOut.promise, '首请求的持续流量不能替静默请求续期', 4_000));
  assert.ok(probeReceived, '静默隧道应在超时前实际传输心跳');
  await deadline(observed.done, '超时后未按序发送完整响应');
  assert.deepEqual(responseBodies(observed.data()), [
    { status: 200, body: 'x'.repeat(100) },
    { status: 200, body: 'ready' },
    { status: 504, body: '' },
  ]);
});

test('普通 HTTP 与 CONNECT 建链期间不受本地握手和 HTTP 空闲计时影响', { timeout: 6_000 }, async (t) => {
  const env = fixture(t);
  const echo = await env.listen(net.createServer({ allowHalfOpen: true }, (socket) => socket.pipe(socket)));
  const origin = await env.listen(http.createServer((_request, response) => response.end('ok')));
  const gateway = await env.gateway(async () => delay(300));
  const proxy = await env.proxy(gateway.port, (socket) => {
    socket.setTimeout(150, () => socket.destroy());
  }, { stallTimeoutMs: 150 });
  const client = await env.connect(proxy);
  const observed = observe(client);
  client.write(`GET ${absolute(origin, '/first')} HTTP/1.1\r\nHost: localhost\r\n\r\n`);
  await deadline(observed.until((data) => data.includes('\r\n\r\nok')), '普通 HTTP 在等待目标状态时被误杀');
  client.write(`CONNECT 127.0.0.1:${echo} HTTP/1.1\r\nHost: localhost\r\n\r\n`);
  await deadline(observed.until((data) => data.includes('200 Connection Established\r\n\r\n')), 'CONNECT 建链被空闲计时打断');
  await delay(300);
  client.write('after-idle');
  await deadline(observed.until((data) => data.includes('after-idle')), '已接管 CONNECT 留下 HTTP 空闲定时器');

  const fresh = await env.connect(proxy);
  const independent = observe(fresh);
  fresh.write(`CONNECT 127.0.0.1:${echo} HTTP/1.1\r\nHost: localhost\r\n\r\ndirect`);
  await deadline(independent.until((data) => data.includes('200 Connection Established\r\n\r\ndirect')),
    '首次 CONNECT 在等待目标状态时被本地握手计时打断');
});

test('HTTP 长 pipeline 限制单连接在途请求，排队的大正文跨包慢传后仍能继续', { timeout: 15_000 }, async (t) => {
  const env = fixture(t);
  const firstGroup = deferred();
  const gate = deferred();
  t.after(() => gate.resolve());
  let incoming = 0;
  const count = 16;
  const chunkSize = 32 * 1024;
  const payload = Array.from({ length: 8 }, (_, index) => Buffer.alloc(chunkSize, index));
  const read = payload.map(() => deferred());
  const chunks = [];
  let uploaded = 0;
  let stored = false;
  const origin = await env.listen(http.createServer((request, response) => {
    const path = new URL(request.url, 'http://source.invalid').pathname;
    if (path === '/other') return response.end('other');
    if (path === '/put') {
      request.on('data', (chunk) => {
        uploaded += chunk.length;
        chunks.push(chunk);
        if (uploaded % chunkSize === 0) read[uploaded / chunkSize - 1].resolve();
      });
      request.once('end', () => {
        stored = true;
        response.end('stored');
      });
    } else if (path === '/final') response.end(stored ? 'done' : 'out of order');
    else {
      if (++incoming === 4) firstGroup.resolve();
      gate.promise.then(() => response.end(path));
    }
  }));
  const gateway = await env.gateway();
  let accepted;
  const proxy = await env.proxy(gateway.port, (socket) => { accepted ??= socket; }, { stallTimeoutMs: 1_500 });
  const client = await env.connect(proxy);
  const observed = observe(client);
  const batch = Array.from({ length: count }, (_, n) =>
    `GET ${absolute(origin, '/' + n)} HTTP/1.1\r\nHost: localhost\r\nX-Long: ${'a'.repeat(12 * 1024)}\r\n\r\n`).join('') +
    `PUT ${absolute(origin, '/put')} HTTP/1.1\r\nHost: localhost\r\nContent-Length: ${payload.length * chunkSize}\r\n\r\n`;
  client.write(Buffer.concat([Buffer.from(batch), payload[0]]));
  await deadline(firstGroup.promise, '首批安全方法没有并行送达');
  // 同一代理上的独立请求完成一整次建链，以便观察受阻会话是否抢占额外连接。
  const other = await env.connect(proxy);
  const independent = observe(other);
  other.write(`GET ${absolute(origin, '/other')} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n`);
  await deadline(independent.done, '单连接排队不应阻塞其他应用');
  assert.deepEqual(responseBodies(independent.data()), [{ status: 200, body: 'other' }]);
  assert.equal(gateway.count(), 5, '四条安全请求在途时，后续请求应保持排队');
  assert.ok(accepted.bytesRead < batch.length, '不能在源站受阻期间读入全部后续请求');
  gate.resolve();
  await deadline(read[0].promise, '队首等待完成后未恢复已缓存的上传', 6_000);
  for (let n = 1; n < payload.length; n++) {
    // 总上传时间超过 1500ms，但每轮都由源站确认真实正文进展。
    await delay(250);
    client.write(payload[n]);
    await deadline(read[n].promise, '跨包正文上传未继续');
  }
  client.write(`GET ${absolute(origin, '/final')} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n`);
  await deadline(observed.done, '长 pipeline 未能排空');
  assert.deepEqual(Buffer.concat(chunks), Buffer.concat(payload));
  assert.deepEqual(responseBodies(observed.data()).map(({ body }) => body),
    [...Array.from({ length: count }, (_, n) => '/' + n), 'stored', 'done']);
});

test('HTTP 普通响应遇到背压时，已排队的 CONNECT 不得阻塞排空', { timeout: 8_000 }, async (t) => {
  const env = fixture(t);
  const payload = Buffer.alloc(512 * 1024, 'x');
  const origin = await env.listen(http.createServer((_request, response) => response.end(payload)));
  const echo = await env.listen(net.createServer({ allowHalfOpen: true }, (socket) => socket.pipe(socket)));
  const gateway = await env.gateway();
  const connected = deferred();
  const proxy = await env.proxy(gateway.port, (socket) => {
    // 确定性阻塞本地写侧，直到普通响应触发背压。
    socket.cork();
    connected.resolve(socket);
  });
  const client = await env.connect(proxy);
  const accepted = await deadline(connected.promise, '代理未接管本地连接');
  const observed = observe(client);
  client.write(`GET ${absolute(origin, '/large')} HTTP/1.1\r\nHost: localhost\r\n\r\n` +
    `CONNECT 127.0.0.1:${echo} HTTP/1.1\r\nHost: localhost\r\n\r\nafter-upgrade`);
  const until = Date.now() + 3_000;
  while (!accepted.writableNeedDrain && Date.now() < until) await delay(5);
  assert.ok(accepted.writableNeedDrain, '必须实测普通响应进入背压');
  assert.equal(gateway.count(), 1);
  accepted.uncork();
  const wire = await deadline(observed.until((data) => data.includes('after-upgrade')), '背压解除后响应或 CONNECT 停滞', 3_000);
  const start = wire.indexOf('\r\n\r\n') + 4;
  assert.deepEqual(wire.subarray(start, start + payload.length), payload);
  assert.equal(wire.subarray(start + payload.length).toString(), 'HTTP/1.1 200 Connection Established\r\n\r\nafter-upgrade');
});

test('HTTP 心跳不得误杀前序仍在传输、后序大响应正在背压的 pipeline', { timeout: 15_000 }, async (t) => {
  const env = fixture(t);
  const first = deferred();
  const largeSent = deferred();
  const payload = Buffer.alloc(2 * 1024 * 1024, 'y');
  const origin = await env.listen(http.createServer((request, response) => {
    if (request.url.endsWith('/stream')) first.resolve(response);
    else {
      response.writeHead(200, { 'content-length': payload.length });
      response.write(payload.subarray(0, 128 * 1024), () => {
        response.end(payload.subarray(128 * 1024));
        largeSent.resolve();
      });
    }
  }));
  const echo = await env.listen(net.createServer({ allowHalfOpen: true }, (socket) => socket.pipe(socket)));
  const timeouts = { heartbeatTimeoutMs: 1_500, stallTimeoutMs: 1_800 };
  const gateway = await env.gateway(undefined, timeouts.heartbeatTimeoutMs);
  const client = await env.connect(await env.proxy(gateway.port, undefined, timeouts));
  const observed = observe(client);
  client.write(`GET ${absolute(origin, '/stream')} HTTP/1.1\r\nHost: localhost\r\n\r\n` +
    `GET ${absolute(origin, '/large')} HTTP/1.1\r\nHost: localhost\r\n\r\n` +
    `CONNECT 127.0.0.1:${echo} HTTP/1.1\r\nHost: localhost\r\n\r\noptimistic-`);
  const response = await deadline(first.promise, '首请求没有送达');
  await streamWhile(response, async () => {
    await deadline(largeSent.promise, '后序大响应未发出', 4_000);
    client.write('bytes');
    // 后序隧道停读超过心跳和单次背压期限，前序响应始终有进展。
    await delay(timeouts.stallTimeoutMs * 1.5);
  });
  const wire = await deadline(observed.until((data) => data.includes('optimistic-bytes')), '背压解除后未恢复 CONNECT', 5_000);
  const split = wire.indexOf('\r\n\r\n') + 4;
  assert.equal(wire.subarray(split, split + 100).toString(), 'x'.repeat(100));
  const second = wire.indexOf('\r\n\r\n', split + 100) + 4;
  assert.ok(wire.subarray(second, second + payload.length).equals(payload), '大响应必须完整且有序');
  assert.equal(wire.subarray(second + payload.length).toString(), 'HTTP/1.1 200 Connection Established\r\n\r\noptimistic-bytes');
});

test('前序 HTTP 首部持续分段到达时，已排队的大响应不耗尽其本地停读期限', { timeout: 15000 }, async (t) => {
  const env = fixture(t);
  const started = deferred();
  const first = await env.listen(net.createServer((socket) => {
    socket.once('data', () => {
      socket.write('HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 5\r\nX-Progress: ');
      started.resolve(socket);
    });
  }));
  const payload = Buffer.alloc(2 * 1024 * 1024, 'b');
  const sent = deferred();
  const second = await env.listen(http.createServer((_request, reply) => {
    reply.writeHead(200, { 'content-length': payload.length });
    reply.write(payload.subarray(0, 131072), () => sent.resolve());
    reply.end(payload.subarray(131072));
  }));
  const timeouts = { heartbeatTimeoutMs: 1200, stallTimeoutMs: 1800 };
  const gateway = await env.gateway(undefined, timeouts.heartbeatTimeoutMs);
  const client = await env.connect(await env.proxy(gateway.port, undefined, timeouts));
  const observed = observe(client);
  client.write(`GET ${absolute(first, '/a')} HTTP/1.1\r\nHost: localhost\r\n\r\n` +
    `GET ${absolute(second, '/b')} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n`);
  const writer = await deadline(started.promise, '首请求未送达');
  const pulse = setInterval(() => writer.write('a'), 100);
  try {
    await deadline(sent.promise, '后序大响应未发出');
    await delay(timeouts.stallTimeoutMs * 1.5);
  } finally {
    clearInterval(pulse);
  }
  writer.end('\r\n\r\nabcde');
  await deadline(observed.done, '分段响应后 pipeline 没有排空', 5000);
  assert.deepEqual(observed.errors, []);
  const bodies = responseBodies(observed.data());
  assert.equal(bodies.length, 2);
  assert.equal(bodies[0].body, 'abcde');
  assert.ok(Buffer.from(bodies[1].body).equals(payload));
});
