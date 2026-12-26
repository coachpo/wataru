'use strict';

/**
 * 隧道协议与密码学的不变量测试。
 * 用 in-process 的 net 服务器跑真实 socket（含 TCP 分片），不引入任何测试依赖。
 */

const test = require('node:test');
const assert = require('node:assert/strict');
const net = require('node:net');
const tls = require('node:tls');
const crypto = require('node:crypto');
const { Duplex } = require('node:stream');
const { finished } = require('node:stream/promises');

const { STATUS, encodeTarget, AUTH_VERSION, AUTH_OK } = require('../src/tunnel/protocol.js');
const { serverHandshake, clientHandshake } = require('../src/tunnel/handshake.js');
const { relay } = require('../src/shared/relay.js');
const { dial } = require('../src/shared/dial.js');
const { SocketReader } = require('../src/shared/socket-reader.js');

const { TOKEN, WRONG_TOKEN, serverOptions, connectTls } = require('./fixtures/tls.js');

function hash(buffer) {
  return crypto.createHash('sha256').update(buffer).digest('hex');
}

function waitDrain(stream) {
  return new Promise((resolve) => stream.once('drain', resolve));
}

/** 轮询等待一个已发生的状态变化（例如隧道被销毁），避免依赖事件时序。 */
async function waitUntil(predicate, timeoutMs = 3_000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (predicate()) return;
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
  throw new Error('等待条件超时');
}

async function writeAll(stream, buffer, chunkSize) {
  for (let offset = 0; offset < buffer.length; offset += chunkSize) {
    if (!stream.write(buffer.subarray(offset, offset + chunkSize))) await waitDrain(stream);
  }
}

/** 起一个隧道服务器：握手 → 读目标 → 交给 handler。 */
async function startServer(token, handler, heartbeatMs) {
  const sockets = new Set();
  const server = tls.createServer(serverOptions(), (client) => {
    sockets.add(client);
    client.on('error', () => {});
    client.on('close', () => sockets.delete(client));
    serverHandshake(client, token, heartbeatMs)
      .then(async (tunnel) => {
        // 异步错误必须由分帧流自己接收，不能依赖测试夹具兜底。
        const target = await tunnel.readTarget();
        await handler(tunnel, target);
      })
      .catch(() => client.destroy());
  });
  server.on('tlsClientError', () => {});
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  return {
    port: server.address().port,
    close: () => {
      server.close();
      for (const socket of sockets) socket.destroy();
    },
  };
}

/** 客户端侧：连接 + 握手 + 发送目标请求头。 */
async function openTunnel(port, token, target) {
  const raw = await connectTls(port);
  const tunnel = await clientHandshake(raw, token);
  tunnel.write(encodeTarget(target.host, target.port));
  return tunnel;
}

/** 完整请求半关闭后，真实 TCP 目标正常结束响应；观察源端关闭与隧道排空的边界。 */
async function relayResponseFixture(t, payload, reverse = false) {
  const request = Buffer.from('complete request before response');
  const targetSockets = new Set();
  let requestReceived;
  const receivedRequest = new Promise((resolve) => { requestReceived = resolve; });
  const target = net.createServer({ allowHalfOpen: true }, (socket) => {
    targetSockets.add(socket);
    socket.on('error', () => {});
    socket.once('close', () => targetSockets.delete(socket));
    const chunks = [];
    socket.on('data', (chunk) => chunks.push(chunk));
    socket.once('end', () => {
      requestReceived(Buffer.concat(chunks));
      socket.end(payload);
    });
  });
  await new Promise((resolve) => target.listen(0, '127.0.0.1', resolve));
  t.after(() => {
    for (const socket of targetSockets) socket.destroy();
    return new Promise((resolve) => target.close(resolve));
  });

  let ready;
  const serverReady = new Promise((resolve) => { ready = resolve; });
  let sourceClosed;
  const closedSource = new Promise((resolve) => { sourceClosed = resolve; });
  let sourcePaused;
  const pausedSource = new Promise((resolve) => { sourcePaused = resolve; });
  const state = { serverFinishCalls: 0, serverEndCalls: 0, clientEndCalls: 0 };
  const server = await startServer(TOKEN, async (tunnel) => {
    const upstream = await dial({ host: '127.0.0.1', port: target.address().port, timeoutMs: 5_000 });
    t.after(() => upstream.destroy());
    upstream.once('close', (hadError) => sourceClosed({
      hadError,
      readableEnded: upstream.readableEnded,
      writableFinished: upstream.writableFinished,
      errored: upstream.errored,
      rawWritableLength: tunnel.raw.writableLength,
      tunnelWritableFinished: tunnel.writableFinished,
    }));
    upstream.on('pause', () => {
      if (tunnel.writableLength > 0 || tunnel.raw.writableNeedDrain) sourcePaused();
    });
    tunnel.on('finish', () => { state.serverFinishCalls += 1; });
    const completion = finished(tunnel).then(() => null, (error) => error);
    tunnel.write(Buffer.from([STATUS.OK]));
    if (reverse) relay(upstream, tunnel);
    else relay(tunnel, upstream);
    // pipe 已调用 end；额外的结束回调观察其恰好一次成功收尾，不提前结束响应。
    upstream.once('end', () => tunnel.end((error) => {
      state.serverEndCalls += 1;
      state.serverEndError = error ?? null;
    }));
    ready({ tunnel, completion });
  });
  t.after(() => server.close());
  const client = await openTunnel(server.port, TOKEN, { host: '127.0.0.1', port: target.address().port });
  t.after(() => client.destroy());
  assert.equal((await client.readExactly(1))[0], STATUS.OK);
  const gateway = await serverReady;
  const chunks = [];
  const response = new Promise((resolve) => {
    client.on('data', (chunk) => chunks.push(chunk));
    client.once('end', () => resolve({ payload: Buffer.concat(chunks), error: null }));
    client.once('error', (error) => resolve({ payload: Buffer.concat(chunks), error }));
  });
  const clientCompletion = finished(client).then(() => null, (error) => error);
  return {
    client, gateway, response, clientCompletion, state, request, receivedRequest, closedSource, pausedSource,
    sendRequest() {
      client.end(request, (error) => {
        state.clientEndCalls += 1;
        state.clientEndError = error ?? null;
      });
    },
  };
}

/** 中间人：转发并记录客户端 → 服务器的原始字节（用来证明线上确实是密文）。 */
async function startTap(upstreamPort) {
  const seen = [];
  const sockets = new Set();
  const track = (socket) => {
    sockets.add(socket);
    socket.on('close', () => sockets.delete(socket));
  };
  const server = net.createServer({ allowHalfOpen: true }, (client) => {
    const upstream = net.connect({ port: upstreamPort, host: '127.0.0.1', allowHalfOpen: true });
    track(client);
    track(upstream);
    client.on('error', () => {});
    upstream.on('error', () => {});
    client.on('data', (chunk) => {
      seen.push(chunk);
      upstream.write(chunk);
    });
    upstream.on('data', (chunk) => client.write(chunk));
    // TCP 观察点须如实传递双向半关闭。
    client.on('end', () => upstream.end());
    upstream.on('end', () => client.end());
    client.on('close', () => upstream.destroy());
    upstream.on('close', () => client.destroy());
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  return {
    port: server.address().port,
    bytes: () => Buffer.concat(seen),
    close: () => {
      server.close();
      for (const socket of sockets) socket.destroy();
    },
  };
}

/** TCP tap 只识别 TLS record 边界，不拥有应用密钥；门控后篡改或截断下一条记录。 */
async function startRecordTap(upstreamPort) {
  const sockets = new Set();
  let action = null;
  const server = net.createServer({ allowHalfOpen: true }, (client) => {
    const upstream = net.connect({ host: '127.0.0.1', port: upstreamPort, allowHalfOpen: true });
    for (const socket of [client, upstream]) {
      sockets.add(socket);
      socket.on('error', () => {});
      socket.once('close', () => sockets.delete(socket));
    }
    const forward = (source, destination, role) => {
      let buffered = Buffer.alloc(0);
      let stopped = false;
      source.on('data', (chunk) => {
        if (stopped) return;
        buffered = Buffer.concat([buffered, chunk]);
        while (buffered.length >= 5) {
          const size = 5 + buffered.readUInt16BE(3);
          if (buffered.length < size) return;
          const record = Buffer.from(buffered.subarray(0, size));
          buffered = Buffer.from(buffered.subarray(size));
          if (action?.role === role && record[0] === 23) {
            const mode = action.mode;
            action = null;
            if (mode === 'truncate') {
              stopped = true;
              destination.end(record.subarray(0, record.length - 5));
              return;
            }
            record[record.length - 1] ^= 0xff;
          }
          destination.write(record);
        }
      });
      source.on('end', () => { if (!destination.writableEnded) destination.end(); });
      source.once('close', () => destination.destroy());
    };
    forward(client, upstream, 'client');
    forward(upstream, client, 'server');
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  return {
    port: server.address().port,
    tamperNext: () => { action = { role: 'client', mode: 'tamper' }; },
    truncateFrom: (role) => { action = { role, mode: 'truncate' }; },
    resetAll: () => { for (const socket of sockets) socket.resetAndDestroy(); },
    close: () => { server.close(); for (const socket of sockets) socket.destroy(); },
  };
}

/** 已通过 TLS 和 AUTH 的独立应用协议客户端，可发送不符合 END 契约的原始帧。 */
async function openWirePeer(port, serverHeartbeat = 90_000) {
  const raw = await connectTls(port);
  const reader = new SocketReader(raw);
  const timeout = Buffer.alloc(4);
  timeout.writeUInt32BE(90_000);
  raw.write(Buffer.concat([Buffer.from([AUTH_VERSION]), TOKEN, timeout]));
  const reply = await reader.read(5);
  assert.equal(reply[0], AUTH_OK);
  assert.equal(reply.readUInt32BE(1), serverHeartbeat);
  reader.release();
  return {
    raw,
    frame(type, payload = Buffer.alloc(0)) {
      const header = Buffer.alloc(3);
      header[0] = type;
      header.writeUInt16BE(payload.length, 1);
      return Buffer.concat([header, payload]);
    },
  };
}

test('目标请求头编码：IPv4 / 域名', () => {
  assert.deepEqual(encodeTarget('1.2.3.4', 80), Buffer.from([0x01, 1, 2, 3, 4, 0x00, 0x50]));
  assert.deepEqual(
    encodeTarget('::1', 65535),
    Buffer.concat([Buffer.from([0x04]), Buffer.alloc(15), Buffer.from([0x01, 0xff, 0xff])]),
  );
  const domain = encodeTarget('example.com', 443);
  assert.equal(domain[0], 0x03);
  assert.equal(domain[1], 'example.com'.length);
  assert.equal(domain.subarray(2, 2 + 11).toString(), 'example.com');
  assert.equal(domain.readUInt16BE(13), 443);
  assert.throws(() => encodeTarget('', 80));
});

test('目标请求头解码：IPv6 经隧道往返', async (t) => {
  // 期望值是规范化（RFC 5952 压缩）写法：解码端会把全零段压成“::”。
  const addresses = ['::', '::1', 'fe80::1', '2001:db8::1', '2001:db8::ff00:42:8329', '1:2:3:4:5:6:7:8'];
  let index = 0;

  const server = await startServer(TOKEN, async (tunnel, target) => {
    assert.ok(index < addresses.length, '服务器收到的目标数量超出预期');
    assert.equal(target.host, addresses[index]);
    assert.equal(target.port, 8443);
    index += 1;
    tunnel.end(Buffer.from([STATUS.OK]));
  });
  t.after(() => server.close());

  for (const address of addresses) {
    const tunnel = await openTunnel(server.port, TOKEN, { host: address, port: 8443 });
    const [status] = await tunnel.readExactly(1);
    assert.equal(status, STATUS.OK, `地址 ${address} 应当连通`);
    tunnel.destroy();
  }
  assert.equal(index, addresses.length);

  // 无法编码的写法必须报错，而不是静默连到另一个地址；不是 IPv6 字面量的字符串按域名处理。
  assert.throws(() => encodeTarget('::ffff:192.0.2.1', 80), /无法编码的 IPv6 地址/);
  assert.equal(encodeTarget('1:2:3:4:5:6:7:8:9', 80)[0], 0x03);
});

test('双向大流量转发 + 半关闭：写侧 end 后仍能收回全部数据', async (t) => {
  const payload = crypto.randomBytes(1 << 20);
  // 隧道可读侧结束时，pipe 让另一方向发送应用 END。
  const server = await startServer(TOKEN, async (tunnel) => {
    tunnel.write(Buffer.from([STATUS.OK]));
    tunnel.pipe(tunnel);
  });
  t.after(() => server.close());

  const tunnel = await openTunnel(server.port, TOKEN, { host: '192.0.2.10', port: 8080 });
  const [status] = await tunnel.readExactly(1);
  assert.equal(status, STATUS.OK);

  const echoed = new Promise((resolve, reject) => {
    const chunks = [];
    tunnel.on('data', (chunk) => chunks.push(chunk));
    tunnel.on('end', () => resolve(Buffer.concat(chunks)));
    tunnel.on('error', reject);
  });

  await writeAll(tunnel, payload, 8192);
  tunnel.end();
  const received = await echoed;

  assert.equal(received.length, payload.length);
  assert.equal(hash(received), hash(payload));
});

test('背压取消：当前、排队写入与结束等待均恰好一次失败', { timeout: 15_000 }, async (t) => {
  const payload = Buffer.alloc(64 * 1024 * 1024, 0x5a);
  for (const cancellation of ['远端 RST', '主动错误销毁', '主动普通销毁']) {
    await t.test(cancellation, { timeout: 5_000 }, async (t) => {
      let ready;
      const paused = new Promise((resolve) => { ready = resolve; });
      const server = await startServer(TOKEN, async (tunnel) => {
        tunnel.write(Buffer.from([STATUS.OK]));
        tunnel.raw.pause();
        ready(tunnel);
      });
      t.after(() => server.close());
      const tap = await startRecordTap(server.port);
      t.after(() => tap.close());
      const tunnel = await openTunnel(tap.port, TOKEN, { host: '192.0.2.20', port: 8080 });
      t.after(() => tunnel.destroy());
      assert.equal((await tunnel.readExactly(1))[0], STATUS.OK);
      const peer = await paused;
      const calls = Array.from({ length: 3 }, () => ({ count: 0, error: undefined }));
      const callback = (index) => (error) => { calls[index].count += 1; calls[index].error = error; };
      const completion = finished(tunnel).then(() => ({ success: true }), (error) => ({ error }));
      const closed = new Promise((resolve) => tunnel.once('close', resolve));
      tunnel.write(payload, callback(0));
      tunnel.write(Buffer.from('queued write'), callback(1));
      tunnel.end(callback(2));
      await waitUntil(() => tunnel.raw.writableNeedDrain && tunnel.raw.listenerCount('drain') > 0);
      if (cancellation === '远端 RST') tap.resetAll();
      else if (cancellation === '主动错误销毁') tunnel.destroy(new Error('cancel pending upload'));
      else tunnel.destroy();
      await closed;
      const result = await completion;
      await new Promise(setImmediate);
      assert.ok(result.error instanceof Error, 'finished 必须失败，不能误报写入完成');
      for (const [index, call] of calls.entries()) {
        assert.equal(call.count, 1, `第 ${index + 1} 个写入 / end 回调必须恰好一次完成`);
        assert.ok(call.error instanceof Error, '取消不能将未发送的字节报告为写入成功');
      }
      assert.equal(tunnel.raw.listenerCount('drain'), 0, '销毁后不能保留等待续写的 drain 监听');
      assert.equal(tunnel.writableLength, 0, '已取消的排队写入必须完成收尾');
    });
  }
});

test('END 在途时取消：结束回调与 finished 恰好一次失败', { timeout: 5_000 }, async (t) => {
  for (const error of [undefined, new Error('cancel pending END')]) {
    await t.test(error ? '错误销毁' : '普通销毁', async (t) => {
      const server = await startServer(TOKEN, async (tunnel) => {
        tunnel.resume();
        tunnel.write(Buffer.from([STATUS.OK]));
      });
      t.after(() => server.close());
      const tunnel = await openTunnel(server.port, TOKEN, { host: '192.0.2.20', port: 8080 });
      t.after(() => tunnel.destroy());
      assert.equal((await tunnel.readExactly(1))[0], STATUS.OK);
      const completion = finished(tunnel).then(() => null, (failure) => failure);
      let calls = 0;
      let endError;
      tunnel.raw.cork();
      tunnel.end((failure) => { calls += 1; endError = failure; });
      assert.ok(tunnel.raw.writableLength > 0, 'END 必须尚未排空');
      assert.equal(tunnel.writableFinished, false);
      tunnel.destroy(error);
      assert.ok(await completion instanceof Error);
      await new Promise(setImmediate);
      assert.equal(calls, 1);
      assert.ok(endError instanceof Error);
      assert.equal(tunnel.raw.destroyed, true);
      assert.equal(tunnel.raw.listenerCount('drain'), 0);
    });
  }
});

test('背压恢复：drain 后续写完整数据并认证半关闭', { timeout: 10_000 }, async (t) => {
  const payload = Buffer.alloc(8 * 1024 * 1024, 0x6b);
  let ready;
  const paused = new Promise((resolve) => { ready = resolve; });
  const server = await startServer(TOKEN, async (tunnel) => {
    tunnel.write(Buffer.from([STATUS.OK]));
    tunnel.raw.pause();
    ready(tunnel);
  });
  t.after(() => server.close());
  const tunnel = await openTunnel(server.port, TOKEN, { host: '192.0.2.21', port: 8080 });
  t.after(() => tunnel.destroy());
  assert.equal((await tunnel.readExactly(1))[0], STATUS.OK);
  const peer = await paused;
  const received = [];
  peer.on('data', (chunk) => received.push(chunk));
  peer.once('end', () => peer.end());
  tunnel.resume();
  const completion = finished(tunnel);
  let calls = 0;
  let writeError;
  tunnel.end(payload, (error) => { calls += 1; writeError = error; });
  await waitUntil(() => tunnel.raw.writableNeedDrain && tunnel.raw.listenerCount('drain') > 0);
  peer.raw.resume();
  await completion;
  assert.equal(calls, 1);
  assert.equal(writeError ?? null, null);
  assert.deepEqual(Buffer.concat(received), payload);
  assert.equal(tunnel.raw.listenerCount('drain'), 0);
});

test('线上是密文：记录不含任何明文片段', async (t) => {
  const marker = Buffer.from('PLAINTEXT-MARKER-0123456789-'.repeat(4));
  const server = await startServer(TOKEN, async (tunnel) => {
    tunnel.write(Buffer.from([STATUS.OK]));
    tunnel.on('data', () => {});
    tunnel.on('end', () => tunnel.end());
  });
  t.after(() => server.close());
  const tap = await startTap(server.port);
  t.after(() => tap.close());

  const tunnel = await openTunnel(tap.port, TOKEN, { host: 'secret.example', port: 443 });
  const [status] = await tunnel.readExactly(1);
  assert.equal(status, STATUS.OK);
  await writeAll(tunnel, marker, 4096);
  await new Promise((resolve) => setTimeout(resolve, 50));

  const wire = tap.bytes();
  assert.ok(wire.length > marker.length, '中间人应当看到字节');
  assert.equal(wire.includes(marker), false, '线上不应出现明文负载');
  assert.equal(wire.includes(Buffer.from('secret.example')), false, '线上不应出现目标域名');
  assert.equal(wire[0], 0x16, '线上从 TLS ClientHello 开始');
  assert.equal(wire.includes(TOKEN), false, '客户端凭据也必须在 TLS 中传输');
  tunnel.destroy();
});

test('凭据不一致：客户端 AUTH 明确失败，服务器不交付目标', async (t) => {
  let handlerCalled = false;
  const server = await startServer(TOKEN, async (tunnel) => {
    handlerCalled = true;
    tunnel.destroy();
  });
  t.after(() => server.close());

  const raw = await connectTls(server.port);
  raw.on('error', () => {});
  await assert.rejects(() => clientHandshake(raw, WRONG_TOKEN), /凭据|关闭/);
  raw.destroy();
  await new Promise((resolve) => setTimeout(resolve, 50));
  assert.equal(handlerCalled, false);
});

test('密文被篡改：接收端拒绝该帧而不是把坏数据交付上层', async (t) => {
  const delivered = [];
  const server = await startServer(TOKEN, async (tunnel) => {
    tunnel.write(Buffer.from([STATUS.OK]));
    tunnel.on('data', (chunk) => delivered.push(chunk));
  });
  t.after(() => server.close());

  // AUTH 与 OPEN 已完成后，再改写下一条客户端 TLS 记录。
  const tap = await startRecordTap(server.port);
  t.after(() => tap.close());

  const tunnel = await openTunnel(tap.port, TOKEN, { host: '192.0.2.11', port: 8080 });
  t.after(() => tunnel.destroy());

  // 确认目标头完好后才开启 TCP tap 的篡改门控。
  const [status] = await tunnel.readExactly(1);
  assert.equal(status, STATUS.OK);

  const received = [];
  let finished = false;
  tunnel.on('data', (chunk) => received.push(chunk));
  tunnel.on('end', () => {
    finished = true;
  });
  tunnel.on('close', () => {
    finished = true;
  });
  tap.tamperNext();
  tunnel.write(Buffer.from('payload-after-tamper'));

  // 校验失败的连接必须以错误或中断结束，而不是把截断伪装成正常数据流。
  await waitUntil(() => finished);
  await new Promise((resolve) => setTimeout(resolve, 50));

  assert.equal(Buffer.concat(received).includes(Buffer.from('payload-after-tamper')), false, '被篡改的帧不应交付上层');
  assert.equal(
    delivered.some((chunk) => chunk.includes(Buffer.from('payload-after-tamper'))),
    false,
    '服务器同样不应把被篡改的帧交付给上游',
  );
});

test('目标所在 TLS 记录被篡改：服务器在交付目标之前拒绝', async (t) => {
  let handlerCalled = false;
  const server = await startServer(TOKEN, async (tunnel) => {
    handlerCalled = true;
    tunnel.destroy();
  });
  t.after(() => server.close());

  const tap = await startRecordTap(server.port);
  t.after(() => tap.close());

  const raw = await connectTls(tap.port);
  const tunnel = await clientHandshake(raw, TOKEN);
  tap.tamperNext();
  tunnel.write(encodeTarget('tamper.example', 8080));
  t.after(() => tunnel.destroy());

  // 认证后仍不能交付被 TCP 中转篡改的 TLS 明文。
  await assert.rejects(() => tunnel.readExactly(1));
  await new Promise((resolve) => setTimeout(resolve, 50));
  assert.equal(handlerCalled, false, '未通过校验的请求不应交给上游');
});

test('目标请求头被拆成多个 TCP 分段也能正确解析', async (t) => {
  const server = await startServer(TOKEN, async (tunnel, target) => {
    assert.equal(target.host, 'split.example.com');
    assert.equal(target.port, 1234);
    tunnel.end(Buffer.from([STATUS.OK]));
  });
  t.after(() => server.close());

  const tunnel = await openTunnel(server.port, TOKEN, { host: 'split.example.com', port: 1234 });
  const [status] = await tunnel.readExactly(1);
  assert.equal(status, STATUS.OK);
  tunnel.destroy();
});

test('把请求头逐字节写入（强制多段到达）仍然解析正确', async (t) => {
  const server = await startServer(TOKEN, async (tunnel, target) => {
    assert.equal(target.host, 'byte.example.com');
    assert.equal(target.port, 65535);
    tunnel.end(Buffer.from([STATUS.OK]));
  });
  t.after(() => server.close());

  const raw = await connectTls(server.port);
  const tunnel = await clientHandshake(raw, TOKEN);
  tunnel.on('error', () => {});
  const header = encodeTarget('byte.example.com', 65535);
  for (const byte of header) {
    tunnel.write(Buffer.from([byte]));
    await new Promise((resolve) => setTimeout(resolve, 2));
  }

  const [status] = await tunnel.readExactly(1);
  assert.equal(status, STATUS.OK);
  tunnel.destroy();
});

test('TLS 入口拒绝 SOCKS5、HTTP 和明文字节', async (t) => {
  let handlerCalled = false;
  const server = await startServer(TOKEN, async () => {
    handlerCalled = true;
  });
  t.after(() => server.close());

  for (const probe of [Buffer.from([0x05, 0x01, 0x00, 0, 0, 0]), Buffer.from([0x03, ...Array(40).fill(0)]), Buffer.from('GET http://example.com/ HTTP/1.1\r\n\r\n')]) {
    const raw = await dial({ host: '127.0.0.1', port: server.port, timeoutMs: 5_000 });
    // 拒绝可能表现为 RST（'close'）或 FIN（'end'）：两者都算“没有提供代理服务”。
    const closed = new Promise((resolve) => {
      raw.once('close', resolve);
      raw.once('end', () => {
        raw.destroy();
        resolve();
      });
    });
    raw.resume(); // TLS 可以返回协议警报，但不能交付应用目标。
    raw.end(probe);
    await closed;
  }

  await new Promise((resolve) => setTimeout(resolve, 50));
  assert.equal(handlerCalled, false);
});

test('relay 在一条隧道崩溃时销毁另一侧', async (t) => {
  const server = await startServer(TOKEN, async (tunnel) => {
    tunnel.write(Buffer.from([STATUS.OK]));
    tunnel.pipe(tunnel);
  });
  t.after(() => server.close());

  const tunnel = await openTunnel(server.port, TOKEN, { host: '192.0.2.12', port: 80 });
  const [status] = await tunnel.readExactly(1);
  assert.equal(status, STATUS.OK);

  const peer = new net.Socket();
  peer.on('error', () => {});
  const peerClosed = new Promise((resolve) => peer.once('close', resolve));
  relay(tunnel, peer);

  tunnel.destroy();
  await peerClosed;
  server.close();
});

test('relay 正常关闭：双向参数顺序都等待背压写入和应用结束排空', { timeout: 10_000 }, async (t) => {
  const payload = Buffer.alloc(64 * 1024, 0x61);
  for (const reverse of [false, true]) {
    await t.test(reverse ? '原始 socket 在前' : '隧道流在前', { timeout: 4_000 }, async (t) => {
      const fixture = await relayResponseFixture(t, payload, reverse);
      fixture.gateway.tunnel.raw.cork();
      fixture.client.raw.pause();
      fixture.sendRequest();
      const closed = await fixture.closedSource;
      assert.equal(closed.hadError, false);
      assert.equal(closed.readableEnded, true);
      assert.equal(closed.writableFinished, true);
      assert.equal(closed.errored, null);
      assert.ok(closed.rawWritableLength > 0, '源端关闭时必须仍有等待排空的密文');
      assert.equal(closed.tunnelWritableFinished, false);
      assert.equal(fixture.gateway.tunnel.destroyed, false, '正常源端关闭不能取消合法待写');
      fixture.gateway.tunnel.raw.uncork();
      fixture.client.raw.resume();
      const response = await fixture.response;
      assert.equal(response.error, null);
      assert.deepEqual(response.payload, payload);
      assert.deepEqual(await fixture.receivedRequest, fixture.request);
      assert.equal(await fixture.gateway.completion, null);
      assert.equal(await fixture.clientCompletion, null);
      assert.deepEqual(fixture.state, {
        serverFinishCalls: 1, serverEndCalls: 1, clientEndCalls: 1,
        serverEndError: null, clientEndError: null,
      });
    });
  }
});

test('relay 正常关闭：接收暂停恢复后仍收完整 4 MiB 响应', { timeout: 10_000 }, async (t) => {
  const payload = Buffer.alloc(4 * 1024 * 1024, 0x62);
  const fixture = await relayResponseFixture(t, payload);
  fixture.client.raw.pause();
  fixture.sendRequest();
  await fixture.pausedSource;
  fixture.client.raw.resume();
  const response = await fixture.response;
  assert.equal(response.error, null);
  assert.deepEqual(response.payload, payload);
  assert.deepEqual(await fixture.receivedRequest, fixture.request);
  const closed = await fixture.closedSource;
  assert.equal(closed.hadError, false);
  assert.equal(closed.readableEnded, true);
  assert.equal(closed.writableFinished, true);
  assert.equal(await fixture.gateway.completion, null);
  assert.equal(await fixture.clientCompletion, null);
  assert.equal(fixture.state.serverFinishCalls, 1);
  assert.equal(fixture.state.serverEndCalls, 1);
  assert.equal(fixture.state.clientEndCalls, 1);
  assert.equal(fixture.state.serverEndError, null);
  assert.equal(fixture.state.clientEndError, null);
});

test('relay 将认证截断传播为应用 TCP 错误，而非正常 EOF', { timeout: 10_000 }, async (t) => {
  for (const receivingRole of ['client', 'server']) {
    await t.test(`${receivingRole} 解密侧到应用`, async (t) => {
      let accepted;
      const socketAccepted = new Promise((resolve) => { accepted = resolve; });
      const applicationServer = net.createServer({ allowHalfOpen: true }, accepted);
      await new Promise((resolve) => applicationServer.listen(0, '127.0.0.1', resolve));
      t.after(() => applicationServer.close());
      const application = await dial({ host: '127.0.0.1', port: applicationServer.address().port, timeoutMs: 5_000 });
      t.after(() => application.destroy());
      const proxySide = await socketAccepted;
      t.after(() => proxySide.destroy());
      const observed = new Promise((resolve) => {
        application.once('error', (error) => resolve({ normalEnd: false, error }));
        application.once('end', () => resolve({ normalEnd: true }));
        application.resume();
      });

      let connected;
      const serverConnected = new Promise((resolve) => { connected = resolve; });
      const server = await startServer(TOKEN, async (tunnel) => {
        tunnel.write(Buffer.from([STATUS.OK]));
        connected(tunnel);
      });
      t.after(() => server.close());
      const tap = await startRecordTap(server.port);
      t.after(() => tap.close());
      const client = await openTunnel(tap.port, TOKEN, { host: '192.0.2.3', port: 80 });
      t.after(() => client.destroy());
      const [status] = await client.readExactly(1);
      assert.equal(status, STATUS.OK);
      const serverSide = await serverConnected;
      const receiver = receivingRole === 'client' ? client : serverSide;
      const sender = receivingRole === 'client' ? serverSide : client;
      relay(receiver, proxySide);
      tap.truncateFrom(receivingRole === 'client' ? 'server' : 'client');
      sender.write(Buffer.from('must-not-silently-disappear'));

      const result = await observed;
      assert.equal(result.normalEnd, false, '应用必须观察到失败，不可只收到正常 FIN');
      assert.equal(result.error.code, 'ECONNRESET');
    });
  }
});

test('应用结束：截断、缺失结束、结束后的字节与非法 END 均不能变成正常 EOF', { timeout: 10_000 }, async (t) => {
  const cases = [
    ['数据记录被截断', (peer) => peer.frame(0x00, Buffer.from('truncated')).subarray(0, -5), /截断/],
    ['完整数据记录之后缺少 END', (peer) => peer.frame(0x00, Buffer.from('complete-prefix')), /截断/],
    ['END 记录被截断', (peer) => peer.frame(0x01).subarray(0, -1), /截断/],
    ['非空 END', (peer) => peer.frame(0x01, Buffer.from('not-empty')), /载荷必须为空/],
    ['非空心跳', (peer) => peer.frame(0x02, Buffer.from('invalid')), /载荷必须为空/],
    ['无效控制类型', (peer) => peer.frame(0x03), /未知帧类型/],
    ['心跳不能替代 END', (peer) => peer.frame(0x02), /截断/],
    ['重复 END', (peer) => Buffer.concat([peer.frame(0x01), peer.frame(0x01)]), /END 之后/],
    ['END 后数据记录', (peer) => Buffer.concat([peer.frame(0x01), peer.frame(0x00, Buffer.from('late'))]), /END 之后/],
    ['END 后不足帧头的残片', (peer) => Buffer.concat([peer.frame(0x01), Buffer.from([0x00])]), /END 之后/],
    ['未知应用帧类型', (peer) => peer.frame(0x7f), /未知帧类型/],
    ['DATA 超过单帧长度', () => Buffer.from([0x00, 0x40, 0x01]), /帧长度非法/],
  ];
  for (const [name, makeRecords, expectedError] of cases) {
    await t.test(name, async (t) => {
      let ready;
      let outcome;
      const observing = new Promise((resolve) => { ready = resolve; });
      const result = new Promise((resolve) => { outcome = resolve; });
      const server = await startServer(TOKEN, async (tunnel) => {
        tunnel.on('data', () => {});
        tunnel.once('end', () => outcome({ normalEnd: true }));
        tunnel.once('error', (error) => outcome({ normalEnd: false, error }));
        ready();
      });
      t.after(() => server.close());
      const peer = await openWirePeer(server.port);
      t.after(() => peer.raw.destroy());
      peer.raw.write(peer.frame(0x00, encodeTarget('192.0.2.1', 80)));
      await observing;
      peer.raw.end(makeRecords(peer));
      const observed = await result;
      assert.equal(observed.normalEnd, false, `${name} 必须报错而非正常结束`);
      assert.match(observed.error.message, expectedError);
    });
  }
});

test('应用半关闭：END 交付逻辑 EOF 但保留 TLS，随后底层关闭仍报取消', { timeout: 5_000 }, async (t) => {
  let ready;
  let ended;
  const observing = new Promise((resolve) => { ready = resolve; });
  const logicalEnd = new Promise((resolve) => { ended = resolve; });
  const server = await startServer(TOKEN, async (tunnel) => {
    const completion = finished(tunnel).then(() => null, (error) => error);
    tunnel.once('end', ended);
    tunnel.resume();
    ready({ tunnel, completion });
  });
  t.after(() => server.close());
  const peer = await openWirePeer(server.port);
  t.after(() => peer.raw.destroy());
  peer.raw.write(peer.frame(0x00, encodeTarget('192.0.2.1', 80)));
  const { tunnel, completion } = await observing;
  peer.raw.write(peer.frame(0x01));
  await logicalEnd;
  assert.equal(tunnel.readableEnded, true);
  assert.equal(tunnel.raw.readableEnded, false);
  assert.equal(tunnel.raw.writableEnded, false);
  peer.raw.destroy();
  assert.ok(await completion instanceof Error, '对端尚未发送响应 END，不能将 TLS 关闭当成正常结束');
});

for (const mode of ['正常关闭', '跨批非法尾部', '普通取消', '错误取消', 'relay 错误取消']) {
  test(`双向 END 后等待 TLS 关闭：${mode}`, { timeout: 5_000 }, async (t) => {
    let ready;
    let local;
    let completed = false;
    const observing = new Promise((resolve) => { ready = resolve; });
    const server = await startServer(TOKEN, async (tunnel) => {
      const completion = finished(tunnel).then(() => null, (error) => error);
      completion.then(() => { completed = true; });
      if (mode === 'relay 错误取消') {
        local = new Duplex({
          allowHalfOpen: true, autoDestroy: false,
          read() {}, write(_chunk, _encoding, callback) { callback(); },
        });
        relay(tunnel, local);
        local.push(null);
      } else {
        tunnel.resume();
        tunnel.end();
      }
      ready({ tunnel, completion });
    });
    t.after(() => server.close());
    const peer = await openWirePeer(server.port);
    t.after(() => peer.raw.destroy());
    const tlsEnd = new Promise((resolve) => peer.raw.once('end', resolve));
    peer.raw.resume();
    peer.raw.write(peer.frame(0x00, encodeTarget('192.0.2.1', 80)));
    const { tunnel, completion } = await observing;
    peer.raw.write(peer.frame(0x01));
    await tlsEnd;
    assert.equal(tunnel.destroyed, true, '应用流已结束，正在排空 TLS 关闭');
    assert.equal(completed, false, 'finished 必须等待对端 TLS 写侧关闭');
    const cancellation = new Error('cancel TLS close wait');
    if (mode === 'relay 错误取消') local.destroy(cancellation);
    else if (mode.endsWith('取消')) tunnel.destroy(mode === '错误取消' ? cancellation : undefined);
    else peer.raw.end(mode === '跨批非法尾部' ? Buffer.from([0x00]) : undefined);
    const error = await completion;
    if (mode.endsWith('取消')) {
      assert.ok(error instanceof Error);
      assert.equal(tunnel.raw.destroyed, true);
      if (mode.includes('错误')) assert.equal(error, cancellation);
    } else if (mode === '跨批非法尾部') assert.match(error?.message ?? '', /END 之后/);
    else assert.equal(error, null);
  });
}

test('认证半关闭：TCP 已关闭但尚未消费的明文仍完整交付', { timeout: 5_000 }, async (t) => {
  const payload = crypto.randomBytes(64 * 1024);
  const server = await startServer(TOKEN, async (tunnel) => {
    tunnel.resume();
    tunnel.end(Buffer.concat([Buffer.from([STATUS.OK]), payload]));
  });
  t.after(() => server.close());
  const raw = await connectTls(server.port);
  const closed = new Promise((resolve) => raw.once('close', resolve));
  const tunnel = await clientHandshake(raw, TOKEN);
  tunnel.write(encodeTarget('192.0.2.2', 80));
  t.after(() => tunnel.destroy());
  const [status] = await tunnel.readExactly(1);
  assert.equal(status, STATUS.OK);
  await new Promise((resolve, reject) => tunnel.end((err) => err ? reject(err) : resolve()));
  await closed;
  const received = [];
  await new Promise((resolve, reject) => {
    tunnel.on('data', (chunk) => received.push(chunk));
    tunnel.once('end', resolve);
    tunnel.once('error', reject);
  });
  assert.deepEqual(Buffer.concat(received), payload);
});

test('TLS 与 ALPN：客户端拒绝明文端点且只尝试一次', { timeout: 5_000 }, async (t) => {
  const sockets = new Set();
  let attempts = 0;
  const plainServer = net.createServer((socket) => {
    attempts += 1;
    sockets.add(socket);
    socket.on('error', () => {});
    socket.once('data', (hello) => {
      assert.equal(hello[0], 0x16, '首个 TLS 记录必须是握手');
      socket.end(Buffer.from([0x03, ...Array(40).fill(0)]));
    });
  });
  await new Promise((resolve) => plainServer.listen(0, '127.0.0.1', resolve));
  t.after(() => { plainServer.close(); for (const socket of sockets) socket.destroy(); });
  await assert.rejects(() => connectTls(plainServer.address().port));
  assert.equal(attempts, 1);
});

test('AUTH 发送前必须检查 TLS 与 ALPN', { timeout: 5_000 }, async (t) => {
  const sockets = new Set();
  let credentialBytes = 0;
  const server = tls.createServer(serverOptions({ ALPNProtocols: [] }), (raw) => {
    sockets.add(raw);
    raw.on('error', () => {});
    raw.on('data', (chunk) => { credentialBytes += chunk.length; });
  });
  server.on('tlsClientError', () => {});
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  t.after(() => { server.close(); for (const socket of sockets) socket.destroy(); });
  const raw = await connectTls(server.address().port);
  t.after(() => raw.destroy());
  await assert.rejects(() => clientHandshake(raw, TOKEN), /ALPN/);
  raw.destroy();
  await new Promise(setImmediate);
  assert.equal(credentialBytes, 0);
  const plain = new net.Socket();
  t.after(() => plain.destroy());
  await assert.rejects(() => clientHandshake(plain, TOKEN), /TLS 1\.3/);
});

test('无效凭据长度不能被发送到 TLS 通道', { timeout: 5_000 }, async (t) => {
  const sockets = new Set();
  let bytes = 0;
  const server = tls.createServer(serverOptions(), (raw) => {
    sockets.add(raw);
    raw.on('error', () => {});
    raw.on('data', (chunk) => { bytes += chunk.length; });
  });
  server.on('tlsClientError', () => {});
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  t.after(() => { server.close(); for (const raw of sockets) raw.destroy(); });
  const raw = await connectTls(server.address().port);
  t.after(() => raw.destroy());
  await assert.rejects(() => clientHandshake(raw, TOKEN.subarray(1)), /32 字节/);
  raw.destroy();
  await new Promise(setImmediate);
  assert.equal(bytes, 0);
});

for (const version of [0x00, 0x02, 0x06, 0x07, 0xff]) {
  test(`TLS 内错误认证版本 0x${version.toString(16)} 不能交付目标`, { timeout: 5_000 }, async (t) => {
    let called = false;
    const server = await startServer(TOKEN, async () => { called = true; });
    t.after(() => server.close());
    const raw = await connectTls(server.port);
    t.after(() => raw.destroy());
    const closed = new Promise((resolve) => {
      raw.once('close', resolve);
      raw.once('end', () => { raw.destroy(); resolve(); });
    });
    raw.write(Buffer.concat([Buffer.from([version]), TOKEN]));
    await closed;
    assert.equal(called, false);
  });
}

test('精确读取与流式读取互斥，剩余字节仍按序交付', { timeout: 5_000 }, async (t) => {
  const server = await startServer(TOKEN, async (stream) => {
    stream.resume();
    stream.end(Buffer.from([STATUS.OK, 1, 2, 3]));
  });
  t.after(() => server.close());
  const stream = await openTunnel(server.port, TOKEN, { host: 'example.test', port: 443 });
  t.after(() => stream.destroy());
  assert.equal((await stream.readExactly(1))[0], STATUS.OK);
  const chunks = [];
  stream.on('data', (chunk) => chunks.push(chunk));
  await assert.rejects(() => stream.readExactly(1), /流式读取/);
  stream.end();
  await finished(stream);
  assert.deepEqual(Buffer.concat(chunks), Buffer.from([1, 2, 3]));
});

test('精确读取超过高水位仍能恢复，切换流式后保留余下字节', { timeout: 10000 }, async (t) => {
  const block = crypto.randomBytes(1024 * 1024);
  const server = await startServer(TOKEN, async (tunnel) => {
    tunnel.resume();
    tunnel.end(block);
  });
  t.after(() => server.close());
  const tunnel = await openTunnel(server.port, TOKEN, { host: 'example.test', port: 80 });
  t.after(() => tunnel.destroy());
  await waitUntil(() => tunnel.raw.isPaused());
  assert.deepEqual(await tunnel.readExactly(700000), block.subarray(0, 700000));
  tunnel.end();
  const rest = [];
  for await (const chunk of tunnel) rest.push(chunk);
  assert.deepEqual(Buffer.concat(rest), block.subarray(700000));
});

test('双向 END 后 TLS 未关闭必须到期失败，即使应用流已自动销毁', { timeout: 8000 }, async (t) => {
  const ready = Promise.withResolvers();
  const server = await startServer(TOKEN, async (tunnel) => {
    const completion = finished(tunnel).then(() => null, (err) => err);
    tunnel.monitor();
    tunnel.resume();
    tunnel.end();
    ready.resolve({ tunnel, completion });
  }, 1000);
  t.after(() => server.close());
  const peer = await openWirePeer(server.port, 1000);
  t.after(() => peer.raw.destroy());
  const peerEnd = new Promise((resolve) => peer.raw.once('end', resolve));
  peer.raw.resume();
  peer.raw.write(Buffer.concat([peer.frame(0, encodeTarget('example.test', 80)), peer.frame(1)]));
  const { tunnel, completion } = await ready.promise;
  await peerEnd;
  assert.equal(tunnel.destroyed, true);
  const error = await completion;
  assert.equal(error?.code, 'ETIMEDOUT');
  assert.match(error.message, /TLS 关闭/);
  assert.equal(tunnel.raw.destroyed, true);
});

test('半关闭期间心跳不进入应用，完整 END 之后仍拒绝 DATA', { timeout: 8000 }, async (t) => {
  const ready = Promise.withResolvers();
  const server = await startServer(TOKEN, async (tunnel) => {
    const chunks = [];
    tunnel.monitor();
    tunnel.on('data', (chunk) => chunks.push(chunk));
    tunnel.once('end', () => ready.resolve({ chunks, tunnel }));
  }, 1500);
  t.after(() => server.close());
  const peer = await openWirePeer(server.port, 1500);
  t.after(() => peer.raw.destroy());
  const reader = new SocketReader(peer.raw);
  const payload = crypto.randomBytes(150);
  peer.raw.write(Buffer.concat([
    peer.frame(0, encodeTarget('example.test', 80)), peer.frame(2),
    peer.frame(0, payload), peer.frame(1), peer.frame(2).subarray(0, 1),
  ]));
  const { chunks, tunnel } = await ready.promise;
  assert.deepEqual(Buffer.concat(chunks), payload);
  peer.raw.write(peer.frame(2).subarray(1));
  assert.deepEqual(await reader.read(3), peer.frame(2));
  const failure = new Promise((resolve) => tunnel.once('error', resolve));
  peer.raw.write(peer.frame(0, payload));
  assert.match((await failure).message, /END 之后/);
  assert.deepEqual(Buffer.concat(chunks), payload);
});

for (const held of [false, true]) {
  test(`TCP 最后一块低于高水位：${held ? '超时显式失败' : '等待排空再发送 FIN'}`, { timeout: 10000 }, async (t) => {
    const accepted = Promise.withResolvers();
    const local = net.createServer({ allowHalfOpen: true }, accepted.resolve);
    await new Promise((resolve) => local.listen(0, '127.0.0.1', resolve));
    t.after(() => local.close());
    const app = net.connect(local.address().port, '127.0.0.1');
    const reader = new SocketReader(app);
    const closed = new Promise((resolve) => app.once('close', resolve));
    t.after(() => app.destroy());
    const socket = await accepted.promise;
    t.after(() => socket.destroy());
    const ready = Promise.withResolvers();
    const server = await startServer(TOKEN, async (tunnel) => {
      tunnel.resume();
      tunnel.once('end', () => ready.resolve(tunnel));
    });
    t.after(() => server.close());
    const client = await openTunnel(server.port, TOKEN, { host: 'only-at-exit.test', port: 80 });
    t.after(() => client.destroy());
    relay(client, socket, 1200);
    app.end('request');
    const peer = await ready.promise;
    const prefix = crypto.randomBytes(4096);
    const tail = crypto.randomBytes(4096);
    peer.write(prefix);
    assert.deepEqual(await reader.read(prefix.length), prefix);
    socket.cork();
    peer.end(tail);
    await waitUntil(() => client.readableEnded && socket.writableLength === tail.length);
    assert.equal(socket.writableNeedDrain, false);
    assert.equal(socket.writableEnded, false);
    if (!held) socket.uncork();
    await closed;
    if (held) {
      assert.equal(reader.error?.code, 'ECONNRESET');
      assert.equal(reader.length, 0);
      assert.equal(app.readableEnded, false);
    } else {
      assert.deepEqual(await reader.read(tail.length), tail);
      assert.equal(app.readableEnded, true);
      assert.equal(reader.error, null);
    }
  });
}
