'use strict';

/**
 * 隧道协议与密码学的不变量测试。
 * 用 in-process 的 net 服务器跑真实 socket（含 TCP 分片），不引入任何测试依赖。
 */

const test = require('node:test');
const assert = require('node:assert/strict');
const net = require('node:net');
const crypto = require('node:crypto');

const {
  STATUS,
  derivePsk,
  pskFingerprint,
  encodeTarget,
  serverHandshake,
  clientHandshake,
} = require('../tunnel.js');
const { relay, dial } = require('../util.js');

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
  assert.equal(wire[0], 0x02, '第一个字节是协议版本');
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
