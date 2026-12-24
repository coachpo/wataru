'use strict';

// 仅在一次性 Docker 容器中显式运行。两个模型都只在中间的一个 TCP 段上施加网络损伤。
const assert = require('node:assert/strict');
const { execFileSync, spawn } = require('node:child_process');
const { randomBytes } = require('node:crypto');
const { once } = require('node:events');
const { existsSync, readFileSync } = require('node:fs');
const http = require('node:http');
const net = require('node:net');
const { buffer } = require('node:stream/consumers');
const test = require('node:test');
const { setTimeout: delay } = require('node:timers/promises');
const { SocketReader } = require('../src/shared/socket-reader.js');
const { childEnv, clientArgs, serverArgs } = require('./fixtures/tls.js');

const model = process.argv[2];
const LOCAL = '127.0.0.1';
const TRANSIT = '127.0.0.2';
const tc = (args) => execFileSync('tc', args.split(' '), { encoding: 'utf8' });

function installNetem(t) {
  assert.ok(model === 'A' || model === 'B', '用法: node test/netem.js A 或 B');
  assert.equal(process.platform, 'linux');
  assert.ok(existsSync('/.dockerenv'), '仅限任务专属 Docker 容器');
  const devices = readFileSync('/proc/net/dev', 'utf8').trim().split('\n').slice(2);
  assert.deepEqual(devices.map((row) => row.split(':')[0].trim()), ['lo'], '必须使用 --network none');
  assert.match(tc('qdisc show dev lo'), /^qdisc noqueue 0: root/);
  tc('qdisc add dev lo root handle 1: prio bands 3 priomap 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0');
  t.after(() => tc('qdisc del dev lo root handle 1:'));
  tc('qdisc add dev lo parent 1:3 handle 30: netem');
  tc(`filter add dev lo parent 1: protocol ip prio 1 u32 match ip dst ${TRANSIT}/32 flowid 1:3`);
  tc(`filter add dev lo parent 1: protocol ip prio 2 u32 match ip src ${TRANSIT}/32 flowid 1:3`);
}

function measure() {
  const stats = tc('-s qdisc show dev lo').split('qdisc netem 30:')[1];
  const [, packets, drops] = stats.match(/Sent \d+ bytes (\d+) pkt \(dropped (\d+),/);
  const [names, values] = readFileSync('/proc/net/snmp', 'utf8').split('\n')
    .filter((line) => line.startsWith('Tcp:')).map((line) => line.split(/\s+/));
  return { packets: Number(packets), drops: Number(drops), retransmits: Number(values[names.indexOf('RetransSegs')]) };
}

async function role(t, args) {
  const child = spawn(process.execPath, args, { env: childEnv(), stdio: ['ignore', 'pipe', 'inherit'] });
  t.after(async () => {
    if (child.exitCode !== null || child.signalCode !== null) return;
    const exited = once(child, 'exit');
    child.kill('SIGTERM');
    await exited;
  });
  await new Promise((resolve, reject) => {
    let output = '';
    child.stdout.setEncoding('utf8').on('data', (text) => {
      output += text;
      if (output.includes('已监听')) resolve();
    });
    child.once('error', reject);
    child.once('exit', (code) => reject(new Error(`${args[0]} 提前退出 ${code}: ${output}`)));
  });
}

async function listen(t, server, host = LOCAL, port = 0) {
  const sockets = new Set();
  server.on('connection', (socket) => {
    sockets.add(socket);
    socket.once('close', () => sockets.delete(socket));
  });
  server.listen(port, host);
  await once(server, 'listening');
  t.after(() => {
    for (const socket of sockets) socket.destroy();
    return new Promise((resolve) => server.close(resolve));
  });
  return server.address().port;
}

async function bridge(t, host, port, dest, destPort) {
  return listen(t, net.createServer({ allowHalfOpen: true }, (incoming) => {
    const outgoing = net.connect({ host: dest, port: destPort, allowHalfOpen: true });
    incoming.on('error', () => outgoing.destroy());
    outgoing.on('error', () => incoming.destroy());
    incoming.pipe(outgoing).pipe(incoming);
    incoming.once('close', () => outgoing.destroy());
  }), host, port);
}

async function startPath(t) {
  if (model === 'A') {
    await role(t, serverArgs(57723));
    const remote = await bridge(t, TRANSIT, 0, LOCAL, 57723);
    await bridge(t, LOCAL, 57725, TRANSIT, remote);
    await role(t, clientArgs(57725, 57724));
    return 57724;
  }
  await role(t, serverArgs(39821, ['--host', TRANSIT]));
  await bridge(t, LOCAL, 40512, TRANSIT, 39821);
  await role(t, clientArgs(40512, 40513));
  return 40513;
}

async function stream(t, proxy, target, socks) {
  const socket = net.connect({ host: LOCAL, port: proxy });
  const reader = new SocketReader(socket);
  t.after(() => socket.destroy());
  await once(socket, 'connect');
  if (socks) {
    socket.write(Buffer.from([5, 1, 0, 5, 1, 0, 1, 127, 0, 0, 1, target >> 8, target & 255]));
    assert.deepEqual(await reader.read(12), Buffer.from([5, 0, 5, 0, 0, 1, 0, 0, 0, 0, 0, 0]));
  } else {
    socket.write(`CONNECT ${LOCAL}:${target} HTTP/1.1\r\nHost: ${LOCAL}:${target}\r\n\r\n`);
    const expected = 'HTTP/1.1 200 Connection Established\r\n\r\n';
    assert.equal((await reader.read(expected.length)).toString(), expected);
  }
  return {
    socket,
    async exchange(bytes, end = false) {
      const payload = randomBytes(bytes);
      if (end) socket.end(payload);
      else socket.write(payload);
      assert.ok((await reader.read(bytes)).equals(payload), '回传数据错误');
      if (end) {
        if (!socket.readableEnded) await once(socket, 'end');
        assert.equal(reader.length, 0);
      }
    },
  };
}

async function post(proxy, target) {
  const payload = randomBytes(64 * 1024);
  const request = http.request({
    host: LOCAL, port: proxy, method: 'POST', path: `http://${LOCAL}:${target}/check`, agent: false,
  });
  const ready = once(request, 'response');
  request.end(payload);
  const [response] = await ready;
  assert.equal(response.statusCode, 200);
  assert.ok((await buffer(response)).equals(payload), 'HTTP 正文错误');
}

test(`内核网络损伤模型 ${model}`, { timeout: 180_000 }, async (t) => {
  installNetem(t);
  const echo = await listen(t, net.createServer({ allowHalfOpen: true }, (socket) => socket.pipe(socket)));
  let requests = 0;
  const origin = await listen(t, http.createServer((request, response) => {
    requests++;
    request.pipe(response);
  }));
  const proxy = await startPath(t);
  const change = (params) => tc(`qdisc change dev lo parent 1:3 handle 30: netem ${params}`);
  const shape = (rate) => change(`delay 120ms 25ms loss 2% rate ${rate}mbit`);
  const initial = measure();
  shape(8);
  const streams = await Promise.all([stream(t, proxy, echo, true), stream(t, proxy, echo, false)]);
  const transfer = async (rate) => {
    await Promise.all([...streams.map((s) => s.exchange(256 * 1024)), post(proxy, origin)]);
    t.diagnostic(`${rate} Mbit/s ${JSON.stringify(measure())}`);
  };
  await transfer(8);
  shape(2);
  await transfer(2);

  // 中断期间保留两条既有连接，以便验证丢包时没有提前交付，恢复后能继续传输。
  change('loss 100%');
  const before = measure();
  const received = streams.map((s) => s.socket.bytesRead);
  const recover = async () => {
    await delay(1200);
    const outage = measure();
    assert.ok(outage.drops > before.drops);
    assert.deepEqual(streams.map((s) => s.socket.bytesRead), received);
    t.diagnostic(`中断期间丢弃 ${outage.drops - before.drops} 包`);
    shape(8);
  };
  await Promise.all([...streams.map((s) => s.exchange(4096)), recover()]);
  await transfer(8);
  await Promise.all(streams.map((s) => s.exchange(8192, true)));
  await post(proxy, origin);
  assert.equal(requests, 4, 'HTTP 目标请求次数应与客户端一致');
  const final = measure();
  assert.ok(final.retransmits > initial.retransmits);
  t.diagnostic(`结束 ${JSON.stringify(final)}`);
});
