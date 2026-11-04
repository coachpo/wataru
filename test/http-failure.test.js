'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const http = require('node:http');
const net = require('node:net');
const tls = require('node:tls');
const { once } = require('node:events');
const { createHttpProxy } = require('../http-proxy.js');
const { serverHandshake, STATUS } = require('../tunnel.js');
const { SocketReader, dial, relay } = require('../util.js');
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
  const gateway = async (beforeStatus = async () => {}) => {
    let count = 0;
    const server = tls.createServer(serverOptions(), (raw) => {
      track(raw);
      const id = ++count;
      serverHandshake(raw, TOKEN).then(async (tunnel) => {
        const target = await tunnel.readTarget();
        const upstream = track(await dial({ ...target, timeoutMs: 2_000 }));
        await beforeStatus({ id, raw, tunnel, upstream, target });
        if (tunnel.destroyed) {
          upstream.destroy();
          return;
        }
        tunnel.write(Buffer.from([STATUS.OK]));
        relay(tunnel, upstream);
      }).catch(() => raw.destroy());
    });
    return { port: await listen(server), count: () => count };
  };
  const proxy = async (serverPort, onConnection = () => {}) => {
    const accept = createHttpProxy(clientConfig(serverPort, 2_000));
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
  // 给并行实现制造第二条先完成的窗口，但修复后不能依赖 GET 执行才放行 PUT。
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
  // 首响应保持门控；不能依赖 CONNECT 执行来放行，否则正确排队会死锁。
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
