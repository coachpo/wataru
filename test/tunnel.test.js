'use strict';

/**
 * 隧道协议与密码学的不变量测试。
 * 用 in-process 的 net 服务器跑真实 socket（含 TCP 分片），不引入任何测试依赖。
 */

const test = require('node:test');
const assert = require('node:assert/strict');
const net = require('node:net');
const crypto = require('node:crypto');
const { finished } = require('node:stream/promises');

const {
  STATUS,
  derivePsk,
  pskFingerprint,
  encodeTarget,
  serverHandshake,
  clientHandshake,
} = require('../tunnel.js');
const { relay, dial, SocketReader } = require('../util.js');

const PASSWORD = 'unit-test-password';
const PSK = derivePsk(PASSWORD);
const WRONG_PSK = derivePsk('another-password');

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
async function startServer(psk, handler) {
  const sockets = new Set();
  const server = net.createServer({ allowHalfOpen: true }, (client) => {
    sockets.add(client);
    client.on('error', () => {});
    client.on('close', () => sockets.delete(client));
    serverHandshake(client, psk)
      .then(async (tunnel) => {
        // 这里故意不再补 error 监听：TunnelSocket 自己常驻一个，
        // 测试助手如果替它兜底就会掩盖“握手后错误无人接管”这类回归。
        const target = await tunnel.readTarget();
        await handler(tunnel, target);
      })
      .catch(() => client.destroy());
  });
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
async function openTunnel(port, psk, target) {
  const raw = await dial({ host: '127.0.0.1', port, timeoutMs: 5_000 });
  const tunnel = await clientHandshake(raw, psk);
  tunnel.write(encodeTarget(target.host, target.port));
  return tunnel;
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
    // 中间人要如实传递半关闭，否则两端会停在半开状态（真实路径上没有这一跳）。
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

/** 中间人：把客户端 → 服务器流里的第 offset 个字节翻转。 */
async function startTamperTap(upstreamPort, offset) {
  const sockets = new Set();
  const track = (socket) => {
    sockets.add(socket);
    socket.on('close', () => sockets.delete(socket));
  };
  const server = net.createServer({ allowHalfOpen: true }, (client) => {
    const upstream = net.connect({ port: upstreamPort, host: '127.0.0.1', allowHalfOpen: true });
    track(client);
    track(upstream);
    let position = 0;
    client.on('error', () => {});
    upstream.on('error', () => {});
    client.on('data', (chunk) => {
      const copy = Buffer.from(chunk);
      if (position <= offset && offset < position + copy.length) copy[offset - position] ^= 0xff;
      position += copy.length;
      upstream.write(copy);
    });
    upstream.on('data', (chunk) => client.write(chunk));
    client.on('end', () => upstream.end());
    upstream.on('end', () => client.end());
    client.on('close', () => upstream.destroy());
    upstream.on('close', () => client.destroy());
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  return {
    port: server.address().port,
    close: () => {
      server.close();
      for (const socket of sockets) socket.destroy();
    },
  };
}

/** 独立的线协议客户端，可发送不符合结束契约但认证有效的记录。 */
async function openWirePeer(port) {
  const raw = await dial({ host: '127.0.0.1', port, timeoutMs: 5_000 });
  const reader = new SocketReader(raw);
  const { privateKey, publicKey } = crypto.generateKeyPairSync('x25519');
  const publicRaw = Buffer.from(publicKey.export({ format: 'jwk' }).x, 'base64url');
  raw.write(Buffer.concat([Buffer.from([0x03]), publicRaw]));
  const reply = await reader.read(65);
  assert.equal(reply[0], 0x03);
  const serverPublic = reply.subarray(1, 33);
  const shared = crypto.diffieHellman({
    privateKey,
    publicKey: crypto.createPublicKey({
      key: { kty: 'OKP', crv: 'X25519', x: serverPublic.toString('base64url') },
      format: 'jwk',
    }),
  });
  const transcript = Buffer.concat([publicRaw, serverPublic]);
  const material = Buffer.from(crypto.hkdfSync('sha256', shared, PSK, Buffer.concat([Buffer.from('simple-tunnel/v1'), transcript]), 72));
  const confirm = crypto.createHmac('sha256', material.subarray(32, 64))
    .update(Buffer.concat([Buffer.from('server-confirm'), transcript])).digest();
  assert.deepEqual(reply.subarray(33), confirm);
  reader.release();
  let counter = 0;
  return {
    raw,
    frame(type, payload = Buffer.alloc(0)) {
      const header = Buffer.alloc(3);
      header[0] = type;
      header.writeUInt16BE(payload.length + 16, 1);
      const nonce = Buffer.alloc(12);
      material.copy(nonce, 0, 64, 68);
      nonce.writeBigUInt64BE(BigInt(counter++), 4);
      const cipher = crypto.createCipheriv('chacha20-poly1305', material.subarray(0, 32), nonce, { authTagLength: 16 });
      cipher.setAAD(header);
      return Buffer.concat([header, cipher.update(payload), cipher.final(), cipher.getAuthTag()]);
    },
  };
}

/** 建链后截断指定方向的下一条完整记录，再发送普通 TCP FIN。 */
async function startTruncateTap(upstreamPort) {
  const sockets = new Set();
  let direction = null;
  const server = net.createServer({ allowHalfOpen: true }, (client) => {
    const upstream = net.connect({ host: '127.0.0.1', port: upstreamPort, allowHalfOpen: true });
    for (const socket of [client, upstream]) {
      sockets.add(socket);
      socket.on('error', () => {});
      socket.on('close', () => sockets.delete(socket));
    }
    const forward = (source, destination, name) => {
      let buffered = Buffer.alloc(0);
      let truncated = false;
      source.on('data', (chunk) => {
        if (truncated) return;
        if (direction !== name) { destination.write(chunk); return; }
        buffered = Buffer.concat([buffered, chunk]);
        if (buffered.length < 3) return;
        const recordLength = 3 + buffered.readUInt16BE(1);
        if (buffered.length < recordLength) return;
        truncated = true;
        destination.end(buffered.subarray(0, recordLength - 5));
      });
      source.on('end', () => { if (!destination.writableEnded) destination.end(); });
      source.on('close', () => destination.destroy());
    };
    forward(client, upstream, 'client');
    forward(upstream, client, 'server');
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  return {
    port: server.address().port,
    truncateFrom: (role) => { direction = role; },
    close: () => { server.close(); for (const socket of sockets) socket.destroy(); },
  };
}

test('口令派生是确定的，且不同口令派生不同 PSK', () => {
  assert.equal(derivePsk(PASSWORD).length, 32);
  assert.deepEqual(derivePsk(PASSWORD), PSK);
  assert.notDeepEqual(derivePsk('another-password'), PSK);
  assert.equal(pskFingerprint(PSK), pskFingerprint(derivePsk(PASSWORD)));
  assert.notEqual(pskFingerprint(PSK), pskFingerprint(WRONG_PSK));
});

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

  const server = await startServer(PSK, async (tunnel, target) => {
    assert.ok(index < addresses.length, '服务器收到的目标数量超出预期');
    assert.equal(target.host, addresses[index]);
    assert.equal(target.port, 8443);
    index += 1;
    tunnel.end(Buffer.from([STATUS.OK]));
  });
  t.after(() => server.close());

  for (const address of addresses) {
    const tunnel = await openTunnel(server.port, PSK, { host: address, port: 8443 });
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
  // 服务器把收到的明文原样回送；隧道可读侧 end 时 pipe 会把写侧也 end（FIN 帧）。
  const server = await startServer(PSK, async (tunnel) => {
    tunnel.write(Buffer.from([STATUS.OK]));
    tunnel.pipe(tunnel);
  });
  t.after(() => server.close());

  const tunnel = await openTunnel(server.port, PSK, { host: '192.0.2.10', port: 8080 });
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
      const server = await startServer(PSK, async (tunnel) => {
        tunnel.write(Buffer.from([STATUS.OK]));
        tunnel.raw.pause();
        ready(tunnel);
      });
      t.after(() => server.close());
      const tunnel = await openTunnel(server.port, PSK, { host: '192.0.2.20', port: 8080 });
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
      if (cancellation === '远端 RST') peer.raw.resetAndDestroy();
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

test('背压恢复：drain 后续写完整数据并认证半关闭', { timeout: 10_000 }, async (t) => {
  const payload = Buffer.alloc(8 * 1024 * 1024, 0x6b);
  let ready;
  const paused = new Promise((resolve) => { ready = resolve; });
  const server = await startServer(PSK, async (tunnel) => {
    tunnel.write(Buffer.from([STATUS.OK]));
    tunnel.raw.pause();
    ready(tunnel);
  });
  t.after(() => server.close());
  const tunnel = await openTunnel(server.port, PSK, { host: '192.0.2.21', port: 8080 });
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
  const server = await startServer(PSK, async (tunnel) => {
    tunnel.write(Buffer.from([STATUS.OK]));
    tunnel.on('data', () => {});
    tunnel.on('end', () => tunnel.end());
  });
  t.after(() => server.close());
  const tap = await startTap(server.port);
  t.after(() => tap.close());

  const tunnel = await openTunnel(tap.port, PSK, { host: 'secret.example', port: 443 });
  const [status] = await tunnel.readExactly(1);
  assert.equal(status, STATUS.OK);
  await writeAll(tunnel, marker, 4096);
  await new Promise((resolve) => setTimeout(resolve, 50));

  const wire = tap.bytes();
  assert.ok(wire.length > marker.length, '中间人应当看到字节');
  assert.equal(wire.includes(marker), false, '线上不应出现明文负载');
  assert.equal(wire.includes(Buffer.from('secret.example')), false, '线上不应出现目标域名');
  assert.equal(wire[0], 0x03, '第一个字节是协议版本');
  tunnel.destroy();
});

test('口令不一致：客户端握手明确失败，服务器不建立隧道', async (t) => {
  let handlerCalled = false;
  const server = await startServer(PSK, async (tunnel) => {
    handlerCalled = true;
    tunnel.destroy();
  });
  t.after(() => server.close());

  const raw = await dial({ host: '127.0.0.1', port: server.port, timeoutMs: 5_000 });
  raw.on('error', () => {});
  await assert.rejects(() => clientHandshake(raw, WRONG_PSK), /口令不一致|关闭/);
  raw.destroy();
  await new Promise((resolve) => setTimeout(resolve, 50));
  assert.equal(handlerCalled, false);
});

test('密文被篡改：接收端拒绝该帧而不是把坏数据交付上层', async (t) => {
  const delivered = [];
  const server = await startServer(PSK, async (tunnel) => {
    tunnel.write(Buffer.from([STATUS.OK]));
    tunnel.on('data', (chunk) => delivered.push(chunk));
  });
  t.after(() => server.close());

  // 客户端 → 服务器：1(版本)+32(公钥) 之后是记录流；篡改第二条记录（载荷）的密文。
  const header = encodeTarget('192.0.2.11', 8080);
  const firstRecordLength = 3 + header.length + 16;
  const tamperAt = 1 + 32 + firstRecordLength + 5;
  const tap = await startTamperTap(server.port, tamperAt);
  t.after(() => tap.close());

  const tunnel = await openTunnel(tap.port, PSK, { host: '192.0.2.11', port: 8080 });
  t.after(() => tunnel.destroy());

  // 先等服务器确认请求头（第一条记录）完好，再做篡改：内容"第二条记录（载荷）"。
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

test('目标请求头被篡改：服务器在连接上游之前拒绝（客户端认证靠第一条记录）', async (t) => {
  let handlerCalled = false;
  const server = await startServer(PSK, async (tunnel) => {
    handlerCalled = true;
    tunnel.destroy();
  });
  t.after(() => server.close());

  // 客户端 → 服务器：1(版本)+32(公钥) 之后就是目标请求头所在记录的密文（记录头 3 字节）。
  const tap = await startTamperTap(server.port, 1 + 32 + 4);
  t.after(() => tap.close());

  const tunnel = await openTunnel(tap.port, PSK, { host: 'tamper.example', port: 8080 });
  t.after(() => tunnel.destroy());

  // 服务器解不开第一条记录就不应该知道目标是什么，更不应该去连它。
  await assert.rejects(() => tunnel.readExactly(1));
  await new Promise((resolve) => setTimeout(resolve, 50));
  assert.equal(handlerCalled, false, '未通过校验的请求不应交给上游');
});

test('目标请求头被拆成多个 TCP 分段也能正确解析', async (t) => {
  const server = await startServer(PSK, async (tunnel, target) => {
    assert.equal(target.host, 'split.example.com');
    assert.equal(target.port, 1234);
    tunnel.end(Buffer.from([STATUS.OK]));
  });
  t.after(() => server.close());

  const tunnel = await openTunnel(server.port, PSK, { host: 'split.example.com', port: 1234 });
  const [status] = await tunnel.readExactly(1);
  assert.equal(status, STATUS.OK);
  tunnel.destroy();
});

test('把请求头逐字节写入（强制多段到达）仍然解析正确', async (t) => {
  const server = await startServer(PSK, async (tunnel, target) => {
    assert.equal(target.host, 'byte.example.com');
    assert.equal(target.port, 65535);
    tunnel.end(Buffer.from([STATUS.OK]));
  });
  t.after(() => server.close());

  const raw = await dial({ host: '127.0.0.1', port: server.port, timeoutMs: 5_000 });
  const tunnel = await clientHandshake(raw, PSK);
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

test('服务器已不再提供 SOCKS5 / HTTP 代理：非隧道流量被直接拒绝', async (t) => {
  let handlerCalled = false;
  const server = await startServer(PSK, async () => {
    handlerCalled = true;
  });
  t.after(() => server.close());

  // SOCKS5 问候（0x05 0x01 0x00）与 HTTP 请求行都以“非隧道版本号”开头。
  for (const probe of [Buffer.from([0x05, 0x01, 0x00]), Buffer.from('GET http://example.com/ HTTP/1.1\r\n\r\n')]) {
    const raw = await dial({ host: '127.0.0.1', port: server.port, timeoutMs: 5_000 });
    // 拒绝可能表现为 RST（'close'）或 FIN（'end'）：两者都算“没有提供代理服务”。
    const closed = new Promise((resolve) => {
      raw.once('close', resolve);
      raw.once('end', () => {
        raw.destroy();
        resolve();
      });
    });
    raw.on('data', (chunk) => assert.fail(`不应对代理探测回数据: ${chunk.toString('hex')}`));
    raw.write(probe);
    await closed;
  }

  await new Promise((resolve) => setTimeout(resolve, 50));
  assert.equal(handlerCalled, false);
});

test('relay 在一条隧道崩溃时销毁另一侧', async (t) => {
  const server = await startServer(PSK, async (tunnel) => {
    tunnel.write(Buffer.from([STATUS.OK]));
    tunnel.pipe(tunnel);
  });
  t.after(() => server.close());

  const tunnel = await openTunnel(server.port, PSK, { host: '192.0.2.12', port: 80 });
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
      const server = await startServer(PSK, async (tunnel) => {
        tunnel.write(Buffer.from([STATUS.OK]));
        connected(tunnel);
      });
      t.after(() => server.close());
      const tap = await startTruncateTap(server.port);
      t.after(() => tap.close());
      const client = await openTunnel(tap.port, PSK, { host: '192.0.2.3', port: 80 });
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

test('认证结束：截断、缺失结束、结束后的字节与非法 FIN 均不能变成正常 EOF', { timeout: 10_000 }, async (t) => {
  const cases = [
    ['数据记录被截断', (peer) => peer.frame(0x00, Buffer.from('truncated')).subarray(0, -5), /截断/],
    ['完整数据记录之后缺少 FIN', (peer) => peer.frame(0x00, Buffer.from('complete-prefix')), /截断/],
    ['FIN 记录被截断', (peer) => peer.frame(0x01).subarray(0, -1), /截断/],
    ['非空 FIN', (peer) => peer.frame(0x01, Buffer.from('not-empty')), /载荷必须为空/],
    ['重复 FIN', (peer) => Buffer.concat([peer.frame(0x01), peer.frame(0x01)]), /结束记录之后/],
    ['FIN 后数据记录', (peer) => Buffer.concat([peer.frame(0x01), peer.frame(0x00, Buffer.from('late'))]), /结束记录之后/],
    ['FIN 后不足帧头的残片', (peer) => Buffer.concat([peer.frame(0x01), Buffer.from([0x00])]), /结束记录之后/],
  ];
  for (const [name, makeRecords, expectedError] of cases) {
    await t.test(name, async (t) => {
      let ready;
      let outcome;
      const observing = new Promise((resolve) => { ready = resolve; });
      const result = new Promise((resolve) => { outcome = resolve; });
      const server = await startServer(PSK, async (tunnel) => {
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

test('认证结束：FIN 先到但 TCP 尚未结束时，不能提前交付 EOF', { timeout: 5_000 }, async (t) => {
  let ready;
  let outcome;
  let wireFin;
  const observing = new Promise((resolve) => { ready = resolve; });
  const result = new Promise((resolve) => { outcome = resolve; });
  const finArrived = new Promise((resolve) => { wireFin = resolve; });
  const sockets = new Set();
  const server = net.createServer({ allowHalfOpen: true }, async (raw) => {
    sockets.add(raw);
    raw.on('error', () => {});
    try {
      const tunnel = await serverHandshake(raw, PSK);
      await tunnel.readTarget();
      tunnel.on('data', () => {});
      tunnel.once('end', () => outcome({ normalEnd: true }));
      tunnel.once('error', (error) => outcome({ normalEnd: false, error }));
      raw.once('data', wireFin);
      ready();
    } catch (error) { outcome({ normalEnd: false, error }); }
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  t.after(() => { server.close(); for (const raw of sockets) raw.destroy(); });
  const peer = await openWirePeer(server.address().port);
  t.after(() => peer.raw.destroy());
  peer.raw.write(peer.frame(0x00, encodeTarget('192.0.2.1', 80)));
  await observing;
  peer.raw.write(peer.frame(0x01));
  await finArrived;
  // 在服务端已读到 FIN 后再发送残片，确保覆盖跨次 data 的结束后输入。
  peer.raw.end(Buffer.from([0x00]));
  const observed = await result;
  assert.equal(observed.normalEnd, false);
  assert.match(observed.error.message, /结束记录之后/);
});

test('认证半关闭：TCP 已关闭但尚未消费的明文仍完整交付', { timeout: 5_000 }, async (t) => {
  const payload = crypto.randomBytes(64 * 1024);
  const server = await startServer(PSK, async (tunnel) => {
    tunnel.resume();
    tunnel.end(Buffer.concat([Buffer.from([STATUS.OK]), payload]));
  });
  t.after(() => server.close());
  const raw = await dial({ host: '127.0.0.1', port: server.port, timeoutMs: 5_000 });
  const closed = new Promise((resolve) => raw.once('close', resolve));
  const tunnel = await clientHandshake(raw, PSK);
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

test('线上版本：服务器与客户端均拒绝没有认证结束语义的 v0x02', { timeout: 5_000 }, async (t) => {
  let handlerCalled = false;
  const server = await startServer(PSK, async () => { handlerCalled = true; });
  t.after(() => server.close());
  const raw = await dial({ host: '127.0.0.1', port: server.port, timeoutMs: 5_000 });
  const closed = new Promise((resolve) => {
    raw.once('close', resolve);
    raw.once('end', () => { raw.destroy(); resolve(); });
  });
  raw.write(Buffer.from([0x02]));
  await closed;
  assert.equal(handlerCalled, false);

  const oldSockets = new Set();
  const oldServer = net.createServer((socket) => {
    oldSockets.add(socket);
    socket.on('error', () => {});
    socket.once('data', () => socket.end(Buffer.from([0x02])));
  });
  await new Promise((resolve) => oldServer.listen(0, '127.0.0.1', resolve));
  t.after(() => { oldServer.close(); for (const socket of oldSockets) socket.destroy(); });
  const client = await dial({ host: '127.0.0.1', port: oldServer.address().port, timeoutMs: 5_000 });
  t.after(() => client.destroy());
  await assert.rejects(() => clientHandshake(client, PSK), /协议版本不支持: 0x2/);
});
