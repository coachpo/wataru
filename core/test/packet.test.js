'use strict';

const assert = require('node:assert/strict');
const dgram = require('node:dgram');
const fs = require('node:fs');
const net = require('node:net');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');
const { fork } = require('node:child_process');
const { on, once } = require('node:events');
const { duplexPair } = require('node:stream');
const { finished } = require('node:stream/promises');
const { setTimeout: delay } = require('node:timers/promises');
const { openRemote } = require('../src/client/open-tunnel.js');
const { openPacket } = require('../src/packet/client.js');
const { openUdp } = require('../src/packet/udp.js');
const { loadConfig } = require('../src/server/main.js');
const { SocketReader } = require('../src/shared/socket-reader.js');
const { clientHandshake, serverHandshake } = require('../src/tunnel/handshake.js');
const { createTlsServer } = require('../src/tunnel/tls-transport.js');
const { childEnv, clientConfig, connectTls, serverArgs, serverOptions, TOKEN, WRONG_TOKEN } = require('./fixtures/tls.js');

const host = '127.0.0.1';
const domain = 'only-at-exit.test';
const protocol = 'twinferry/7';
const timeout = 10000;

async function exitServer(t, extra = [], gated = false) {
  const [entry, ...args] = serverArgs(0, extra);
  const execArgv = ['--require', './test/fixtures/path-role.js'];
  if (gated) execArgv.push('--require', './test/fixtures/server-dial-gate.js');
  const child = fork(entry, args, {
    cwd: path.join(__dirname, '..'), env: childEnv({ TUNNEL_TEST_DIAL_GATE: 'dns' }), execArgv, silent: true,
  });
  let log = '';
  child.stdout.on('data', (data) => { log += data; });
  child.stderr.on('data', (data) => { log += data; });
  const messages = on(child, 'message', { close: ['exit'] });
  async function wait(type) {
    for (;;) {
      const { value, done } = await messages.next();
      assert.equal(done, false, log);
      if (value[0].type === type) return value[0];
    }
  }
  t.after(async () => {
    if (child.exitCode === null && child.signalCode === null) {
      const done = once(child, 'exit');
      child.kill();
      await done;
    }
    assert.doesNotMatch(log, /未捕获异常|未处理的 Promise|MaxListenersExceeded/);
    assert.ok(!log.includes(TOKEN.toString('base64url')));
  });
  const { port } = await wait('listening');
  const sample = () => {
    child.send({ type: 'sample' });
    return wait('sample');
  };
  async function drained() {
    const deadline = Date.now() + 3000;
    for (;;) {
      const { resources } = await sample();
      if (!resources.UDPWrap && !resources.ProcessWrap && !resources.TCPSocketWrap) return;
      assert.ok(Date.now() < deadline, `出口未回收会话：${JSON.stringify(resources)}`);
      await delay(10);
    }
  }
  return { child, port, wait, sample, drained, config: clientConfig(port) };
}

async function echo(t, ipv6 = false) {
  const socket = dgram.createSocket(ipv6 ? 'udp6' : 'udp4');
  const packets = [];
  socket.on('message', (message, sender) => {
    packets.push(message);
    socket.send(message, sender.port, sender.address);
  });
  socket.bind(0, ipv6 ? '::1' : host);
  await once(socket, 'listening');
  t.after(() => socket.close());
  return { port: socket.address().port, packets };
}

// 仅验证管道握手、数据报边界和回收；真实 Linux 转发另在独立网络空间验证。
function helper(t, script) {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'packet-test-'));
  const executable = path.join(directory, 'twinferry-tun');
  const marker = path.join(directory, 'opened');
  fs.writeFileSync(executable, `#!/bin/sh
set -e
[ -z "$TUNNEL_TOKEN$TUNNEL_TOKEN_FILE$TUNNEL_TLS_KEY_FILE" ]
[ "$1" = --mtu ]
echo "$2" >> "$(dirname "$0")/opened"
${script}
`, { mode: 0o700 });
  t.after(() => fs.rmSync(directory, { recursive: true }));
  return { executable, marker };
}

function frame(payload) {
  const size = Buffer.alloc(2);
  size.writeUInt16BE(payload.length);
  return Buffer.concat([size, payload]);
}

function ip(version, length) {
  const packet = Buffer.alloc(length);
  packet[0] = version === 4 ? 0x45 : 0x60;
  if (version === 4) {
    packet.writeUInt16BE(length, 2);
    packet.writeUInt16BE(0x2000, 6);
  } else {
    packet.writeUInt16BE(length - 40, 4);
    packet[6] = 44;
  }
  return packet;
}

async function exchange(stream, frames) {
  const reader = new SocketReader(stream);
  const bytes = Buffer.concat(frames);
  stream.write(bytes.subarray(0, 1));
  stream.write(bytes.subarray(1, 5));
  stream.write(bytes.subarray(5));
  assert.deepEqual(await reader.read(bytes.length), bytes);
  reader.release();
  stream.end();
  await finished(stream, { cleanup: true });
}

test('限定 TCP 目标不可叠加 UDP 或 IP，MTU 和组件路径非法时不启动', () => {
  const target = ['--allow-target', '127.0.0.1:8080'];
  assert.throws(() => loadConfig([...target, '--udp', '1']), /allow-target/);
  assert.throws(() => loadConfig([...target, '--tun-helper', '/bin/false']), /allow-target/);
  assert.throws(() => loadConfig(['--tun-helper', 'twinferry-tun']), /绝对路径/);
  assert.throws(() => loadConfig(['--udp', 'true']), /--udp/);
  for (const mtu of ['1279', '9001', 'mtu']) assert.throws(() => loadConfig(['--mtu', mtu]), /--mtu/);
});

test('同一 TLS 入口区分 v6 TCP 与 v7，关闭的数据面不查询目标也不降级', { timeout }, async (t) => {
  const server = await exitServer(t, ['--allow-target', '127.0.0.1:9']);
  const tcp = await connectTls(server.port);
  t.after(() => tcp.destroy());
  assert.equal(tcp.alpnProtocol, 'simple-tunnel/6');
  const tunnel = await clientHandshake(tcp, TOKEN);
  tunnel.write(Buffer.from([1, 127, 0, 0, 1, 0, 10]));
  assert.deepEqual(await tunnel.readExactly(1), Buffer.from([2]));
  tunnel.destroy();
  assert.deepEqual(await openPacket(server.config, { kind: 'probe' }),
    { capabilities: { udp: false, ip: false }, mtu: 0, peerAddress: host });
  for (const kind of ['udp', 'ip']) {
    await assert.rejects(openPacket(server.config, { kind, target: { host: domain, port: 53 } }), { code: 'ERR_TUNNEL_CAPABILITY' });
  }
  assert.equal((await server.sample()).resolutions, 0);
  await server.drained();
});

test('v7 未认证、交叉版本或截断 OPEN 不得启动组件、查询或投递 UDP', { timeout }, async (t) => {
  const device = helper(t, 'exit 1');
  const server = await exitServer(t, ['--udp', '1', '--tun-helper', device.executable]);
  const target = await echo(t);
  const udp = Buffer.concat([
    Buffer.from([1, 0, 0, 3, domain.length]), Buffer.from(domain),
    Buffer.from([target.port >> 8, target.port & 255, 0, 1, 0xab]),
  ]);
  const tun = Buffer.from([2, 5, 0]);
  for (const [alpn, version, token, body] of [
    [protocol, 6, TOKEN, udp], [protocol, 7, WRONG_TOKEN, udp],
    [protocol, 7, WRONG_TOKEN, tun], ['simple-tunnel/6', 7, TOKEN, tun],
    [protocol, 7, TOKEN, udp.subarray(0, -4)], [protocol, 7, TOKEN, tun.subarray(0, 2)],
    [protocol, 7, TOKEN, Buffer.from([2, 0, 1])], [protocol, 7, TOKEN, Buffer.from([3, 0, 0])],
  ]) {
    const raw = await connectTls(server.port, { ALPNProtocols: [alpn] });
    raw.resume();
    const closed = new Promise((resolve) => raw.once('close', resolve));
    raw.end(Buffer.concat([Buffer.from([version]), token, Buffer.from([0, 0, 4, 0, 0]), frame(body)]));
    await closed;
  }
  await assert.rejects(openPacket({ ...server.config, token: WRONG_TOKEN }, { kind: 'ip' }), { code: 'ERR_TUNNEL_AUTH' });
  assert.deepEqual(await openPacket(server.config, { kind: 'probe' }),
    { capabilities: { udp: true, ip: true }, mtu: 1280, peerAddress: host });
  await server.drained();
  assert.deepEqual(target.packets, []);
  assert.equal((await server.sample()).resolutions, 0);
  assert.equal(fs.existsSync(device.marker), false);
});

test('v7 独立字节向量：AUTH、早到 OPEN、UDP 数据、心跳、双向会话终止', { timeout }, async (t) => {
  const server = await exitServer(t, ['--udp', '1']);
  const target = await echo(t);
  const raw = await connectTls(server.port, { ALPNProtocols: [protocol] });
  t.after(() => raw.destroy());
  assert.equal(raw.getProtocol(), 'TLSv1.3');
  assert.equal(raw.getCipher().standardName, 'TLS_CHACHA20_POLY1305_SHA256');
  const reader = new SocketReader(raw);
  const request = Buffer.from([1, 0, 0, 1, 127, 0, 0, 1, target.port >> 8, target.port & 255, 0, 1, 0x42]);
  raw.write(Buffer.concat([Buffer.from([7]), TOKEN, Buffer.from([0, 1, 95, 144, 0]), frame(request), Buffer.from([2, 0, 0])]));
  assert.deepEqual(await reader.read(5), Buffer.from([0, 0, 1, 95, 144]));
  assert.deepEqual(await reader.read(7), Buffer.from([0, 0, 4, 0, 1, 0, 0]));
  assert.deepEqual(await reader.read(6), Buffer.from([0, 0, 3, 0, 1, 0x42]));
  raw.write(Buffer.from([1, 0, 0]));
  assert.deepEqual(await reader.read(3), Buffer.from([1, 0, 0]));
  raw.end();
  assert.deepEqual(target.packets, [Buffer.from([0x42])]);
  await server.drained();
});

test('UDP 双栈、出口解析、零长度报文及跨多个 TLS 记录的完整边界', { timeout }, async (t) => {
  const server = await exitServer(t, ['--udp', '1', '--heartbeat-timeout', '400']);
  const payloads = [Buffer.alloc(0), Buffer.from('one'), Buffer.alloc(1200, 0xfa), Buffer.alloc(60000, 0xa5)];
  await Promise.all([domain, host, '::1'].map(async (address) => {
    const target = await echo(t, address === '::1');
    const { stream, peerAddress } = await openPacket(server.config, { kind: 'udp', target: { host: address, port: target.port } });
    t.after(() => stream.destroy());
    assert.equal(peerAddress, host);
    const traffic = stream.measureTraffic();
    await delay(600);
    assert.deepEqual(traffic, { upBytes: 0, downBytes: 0 });
    await exchange(stream, payloads.map(frame));
    assert.deepEqual(target.packets, payloads);
    assert.deepEqual(traffic, { upBytes: 61203, downBytes: 61203 });
  }));
  await server.drained();
  assert.equal((await server.sample()).resolutions, 1);
});

test('UDP 直连会话跟随长度前缀流关闭，只统计 UDP 载荷', { timeout }, async (t) => {
  const { port, packets } = await echo(t);
  const controller = new AbortController();
  t.after(() => controller.abort());
  const attach = await openUdp({ host, port }, {}, controller.signal);
  const [client, bridge] = duplexPair();
  const traffic = attach(bridge);
  assert.deepEqual(traffic, { upBytes: 0, downBytes: 0 });
  const messages = [Buffer.alloc(0), Buffer.from('abcd'), Buffer.alloc(128)];
  await exchange(client, messages.map(frame));
  assert.deepEqual(packets, messages);
  assert.deepEqual(traffic, { upBytes: 132, downBytes: 132 });
});

test('取消在途 UDP 解析，迟到 DNS 不建 socket 也不污染缓存', { timeout }, async (t) => {
  const server = await exitServer(t, ['--udp', '1'], true);
  const target = { host: 'cancel-target.test', port: 8100 };
  for (let attempt = 0; attempt < 2; attempt++) {
    const controller = new AbortController();
    const result = openPacket(server.config, { kind: 'udp', target, signal: controller.signal });
    await server.wait('lookup-held');
    const reason = new Error('test cancellation');
    controller.abort(reason);
    await assert.rejects(result, (error) => error === reason);
    await server.wait('ingress-close');
    server.child.send({ type: 'release-lookup' });
    await server.wait('lookup-released');
    await server.drained();
  }
});

test('UDP 出口解析超时与线路失败分开报告', { timeout }, async (t) => {
  const server = await exitServer(t, ['--udp', '1', '--connect-timeout', '300'], true);
  const target = { host: 'cancel-target.test', port: 8100 };
  await assert.rejects(openPacket(server.config, { kind: 'udp', target }), { code: 'ERR_TARGET_DNS' });
  server.child.send({ type: 'release-lookup' });
  await server.wait('lookup-released');
  await server.drained();
});

test('断开、取消及不完整报文释放 UDP，重连只发送本代数据', { timeout }, async (t) => {
  const server = await exitServer(t, ['--udp', '1']);
  const remote = await echo(t);
  const request = { kind: 'udp', target: { host, port: remote.port } };
  await Promise.all(Array.from({ length: 10 }, async (_, i) => {
    const controller = new AbortController();
    const { stream } = await openPacket(server.config, { ...request, signal: controller.signal });
    const closed = new Promise((resolve) => stream.once('close', resolve));
    stream.write(Buffer.from([0, 10, i]));
    if (i % 3 === 0) stream.end();
    else if (i % 3 === 1) controller.abort();
    else stream.destroy();
    await closed;
    if (i % 3 === 0) assert.equal(stream.errored.code, 'ERR_PACKET_PROTOCOL');
    if (i % 3 === 1) assert.equal(stream.errored.code, 'ABORT_ERR');
  }));
  await server.drained();
  const { stream } = await openPacket(server.config, request);
  const message = Buffer.from('new');
  await exchange(stream, [frame(message)]);
  assert.deepEqual(remote.packets, [message]);
});

test('IP 管道协商 MTU，不继承凭据，包分片及扩展首部原样交付', { timeout }, async (t) => {
  const device = helper(t, "printf '\\000\\000'; exec /bin/cat");
  const server = await exitServer(t, ['--tun-helper', device.executable, '--mtu', '1450']);
  for (const mtu of [1280, 1500]) {
    const opened = await openPacket(server.config, { kind: 'ip', mtu });
    t.after(() => opened.stream.destroy());
    assert.deepEqual(opened.capabilities, { udp: false, ip: true });
    assert.equal(opened.mtu, Math.min(mtu, 1450));
    const traffic = opened.stream.measureTraffic();
    await exchange(opened.stream, [frame(ip(4, opened.mtu)), frame(ip(6, opened.mtu))]);
    assert.deepEqual(traffic, { upBytes: 2 * opened.mtu, downBytes: 2 * opened.mtu });
    await server.drained();
  }
  assert.equal(fs.readFileSync(device.marker, 'utf8'), '1280\n1450\n');
});

async function mapping(t, port) {
  const sockets = new Set();
  const relay = net.createServer({ allowHalfOpen: true }, (local) => {
    const far = net.connect({ host, port, allowHalfOpen: true });
    for (const socket of [local, far]) {
      sockets.add(socket);
      socket.on('error', () => {});
    }
    // 两段保持打开，不把本地 FIN、错误或 close 当成远端的取消。
    local.pipe(far, { end: false });
    far.pipe(local, { end: false });
  });
  relay.listen(0, host);
  await once(relay, 'listening');
  t.after(() => {
    for (const socket of sockets) socket.destroy();
    return new Promise((resolve) => relay.close(resolve));
  });
  return clientConfig(relay.address().port);
}

for (const alpn of ['simple-tunnel/6', protocol]) {
  test(`外层不传播 FIN 时，${alpn} 取消 AUTH 等待仍关闭出口，绝不发送 OPEN`, { timeout: 4000 }, async (t) => {
    const held = Promise.withResolvers();
    const server = createTlsServer(serverOptions({ allowPackets: true }), (raw) => {
      t.after(() => raw.destroy());
      // 真实服务端校验 AUTH；只扣住成功应答，以便确定性地撤销已提交的 AUTH。
      raw.cork();
      serverHandshake(raw, TOKEN, 90000, alpn).then(held.resolve, held.reject);
    });
    server.listen(0, host);
    await once(server, 'listening');
    t.after(() => server.close());
    const config = await mapping(t, server.address().port);
    const controller = new AbortController();
    const target = { host: domain, port: 53 };
    const reason = new Error('test cancellation');
    const opening = alpn === protocol ? openPacket(config, { kind: 'udp', target, signal: controller.signal })
      : openRemote(config, target, controller.signal);
    const denied = assert.rejects(opening, (error) => error === reason);
    const tunnel = await held.promise;
    assert.ok(tunnel.raw.writableLength > 0);
    const noOpen = assert.rejects(tunnel.readExactly(1), /双向应用 END 完成前 TLS 已结束/);
    const closed = assert.rejects(finished(tunnel), /双向应用 END 完成前 TLS 已结束/);
    controller.abort(reason);
    await Promise.all([denied, noOpen, closed]);
    assert.equal(tunnel.receivedEnd, false);
  });
}

test('外层不传播 FIN 时，撤销 v6 RESULT 立即取消目标解析，迟到 DNS 不得交接', { timeout: 4000 }, async (t) => {
  const server = await exitServer(t, ['--connect-timeout', '10000'], true);
  const config = await mapping(t, server.port);
  let visits = 0;
  const target = net.createServer((socket) => {
    visits++;
    socket.destroy();
  });
  target.listen(0, host);
  await once(target, 'listening');
  t.after(() => target.close());
  const controller = new AbortController();
  const opening = openRemote(config, { host: 'cancel-target.test', port: target.address().port }, controller.signal);
  const reason = new Error('cancel target setup');
  const denied = assert.rejects(opening, (error) => error === reason && error.stage === 'OPEN/RESULT');
  await server.wait('lookup-held');
  controller.abort(reason);
  await denied;
  assert.equal((await server.wait('dial-rejected')).code, 'ABORT_ERR');
  server.child.send({ type: 'release-lookup' });
  await server.wait('lookup-released');
  await server.drained();
  assert.equal(visits, 0);
});

test('外层不传播 FIN 时，v7 识别旧出口也能通过 TLS 结束其认证等待', { timeout }, async (t) => {
  const peer = Promise.withResolvers();
  const server = createTlsServer(serverOptions(), (socket) => {
    let bytes = 0;
    socket.on('data', (data) => { bytes += data.length; });
    socket.once('end', () => {
      socket.end();
      peer.resolve(bytes);
    });
  });
  server.listen(0, host);
  await once(server, 'listening');
  t.after(() => server.close());
  const config = await mapping(t, server.address().port);
  await assert.rejects(openPacket(config, { kind: 'probe' }), { code: 'ERR_TUNNEL_CAPABILITY', stage: 'TCP/TLS' });
  assert.equal(await peer.promise, 0);
});

test('外层不传播 FIN 时，v7 取消帧仍能释放远端 UDP 和独占 IP 组件', { timeout }, async (t) => {
  const device = helper(t, "printf '\\000\\000'; exec /bin/cat");
  const server = await exitServer(t, ['--udp', '1', '--tun-helper', device.executable]);
  const config = await mapping(t, server.port);
  for (const kind of ['udp', 'ip']) {
    const { stream } = await openPacket(config, { kind, target: { host, port: 53 } });
    const { resources } = await server.sample();
    assert.equal(resources[kind === 'ip' ? 'ProcessWrap' : 'UDPWrap'], 1);
    const closed = once(stream, 'close');
    stream.destroy();
    await closed;
    await server.drained();
  }
});

test('IP 不能接收包长、版本、首部、MTU 错误及残帧', { timeout }, async (t) => {
  const device = helper(t, "printf '\\000\\000'; exec /bin/cat");
  const server = await exitServer(t, ['--tun-helper', device.executable]);
  const badV4 = ip(4, 20);
  badV4[0] = 0x46;
  for (const bytes of [
    frame(Buffer.alloc(0)), frame(ip(6, 1281)), frame(Buffer.alloc(20)), frame(badV4), frame(ip(4, 32).subarray(1)),
    frame(ip(6, 42).subarray(0, 41)), frame(ip(4, 20)).subarray(0, 21), Buffer.from([0]),
  ]) {
    const { stream } = await openPacket(server.config, { kind: 'ip' });
    const data = [];
    stream.on('data', (chunk) => data.push(chunk));
    stream.end(bytes);
    await assert.rejects(finished(stream), { code: 'ERR_PACKET_PROTOCOL' });
    assert.deepEqual(data, []);
  }
  await server.drained();
});

test('IP 组件拒绝、就绪标志错误及卡死均不报告可用，回收后仍可探测', { timeout }, async (t) => {
  for (const script of ['exit 1', "printf '\\001\\002'; exec /bin/cat", 'exec /bin/cat']) {
    const device = helper(t, script);
    const server = await exitServer(t, ['--tun-helper', device.executable, '--connect-timeout', '300']);
    await assert.rejects(openPacket(server.config, { kind: 'ip' }), { code: 'ERR_TUN_DEVICE' });
    await server.drained();
    const { capabilities } = await openPacket(server.config, { kind: 'probe' });
    assert.equal(capabilities.ip, true, '配置能力和本次会话能否建立独立报告');
  }
});

test('IP 组件排空输入后非零退出不能报告正常 END', { timeout }, async (t) => {
  const device = helper(t, "printf '\\000\\000'; /bin/cat >/dev/null; exit 1");
  const server = await exitServer(t, ['--tun-helper', device.executable]);
  const { stream } = await openPacket(server.config, { kind: 'ip' });
  stream.resume();
  stream.end(frame(ip(4, 20)));
  await assert.rejects(finished(stream), { code: 'ERR_PACKET_CANCELLED' });
  await server.drained();
});
