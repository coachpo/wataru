'use strict';

const assert = require('node:assert/strict');
const { spawn } = require('node:child_process');
const { once } = require('node:events');
const http = require('node:http');
const net = require('node:net');
const { setTimeout: delay } = require('node:timers/promises');
const { SocketReader } = require('../../src/shared/socket-reader.js');
const { encodeTarget } = require('../../src/tunnel/protocol.js');
const { childEnv, clientArgs, serverArgs } = require('./tls.js');

const HOST = '127.0.0.1';
const EXIT_NAME = 'only-at-exit.test';
const MODELS = ['A', 'B'];

async function until(condition, message, ms = 5000) {
  const end = performance.now() + ms;
  while (!condition()) {
    if (performance.now() > end) throw new Error(message);
    await delay(10);
  }
}

async function startRole(args, env = {}) {
  const child = spawn(process.execPath, ['--expose-gc', '--require', './test/fixtures/path-role.js', ...args], {
    stdio: ['ignore', 'pipe', 'pipe', 'ipc'], env: childEnv(env),
  });
  let output = '';
  let warning = false;
  const capture = (chunk) => {
    output = (output + chunk).slice(-4096);
    if (/MaxListenersExceeded|未捕获异常|未处理的 Promise/.test(output)) warning = true;
  };
  child.stdout.on('data', capture);
  child.stderr.on('data', capture);
  const exited = new Promise((resolve) => child.once('exit', resolve));
  const stop = async (signal = 'SIGTERM') => {
    if (child.exitCode === null && child.signalCode === null) child.kill(signal);
    await exited;
  };
  const receive = (type) => new Promise((resolve, reject) => {
    function cleanup() {
      clearTimeout(timer);
      child.off('error', fail);
      child.off('exit', fail);
      child.off('message', received);
    }
    function fail() {
      cleanup();
      reject(new Error(`${args[0]} 未交付 ${type}: ${output}`));
    }
    function received(message) {
      if (message.type !== type) return;
      cleanup();
      resolve(message);
    }
    const timer = setTimeout(fail, 10000);
    child.once('error', fail);
    child.once('exit', fail);
    child.on('message', received);
  });
  try {
    const { port } = await receive('listening');
    return {
      child, port, stop, output: () => output,
      sample() {
        assert.equal(child.connected, true, output);
        assert.equal(warning, false, output);
        const sample = receive('sample');
        child.send({ type: 'sample' });
        return sample;
      },
    };
  } catch (error) {
    await stop();
    throw error;
  }
}

async function listen(handler, port = 0) {
  const sockets = new Set();
  const track = (socket) => {
    socket.on('error', () => {});
    sockets.add(socket);
    socket.once('close', () => sockets.delete(socket));
    return socket;
  };
  const server = net.createServer({ allowHalfOpen: true }, (socket) => handler(track(socket), track));
  server.listen(port, HOST);
  await once(server, 'listening');
  const reset = () => {
    for (const socket of sockets) {
      if (socket.writableEnded || socket.destroyed) socket.destroy();
      else socket.resetAndDestroy();
    }
  };
  return {
    port: server.address().port, sockets, reset,
    close() {
      if (!server.listening) return;
      reset();
      return new Promise((resolve) => server.close(resolve));
    },
  };
}

/** 不解 TLS 的 TCP 转发点。断流可以吞掉载荷和 FIN，分别保留两端本地连接。 */
async function forwarder(target, port) {
  const point = {
    drop: null, capture: null, corrupt: false,
    pause() { for (const s of point.sockets) s.pause(); },
    resume() { for (const s of point.sockets) s.resume(); },
  };
  const listener = await listen((left, track) => {
    const right = track(net.connect({ host: HOST, port: target, allowHalfOpen: true }));
    const bridge = (source, destination, direction) => {
      let pacing;
      const dropped = () => point.drop === 'both' || point.drop === direction;
      source.on('data', (data) => {
        if (dropped() || destination.writableEnded || destination.destroyed) return;
        point.capture?.[direction].push(Buffer.from(data));
        if (point.corrupt && direction === 'out') {
          point.corrupt = false;
          data[data.length - 1] ^= 1;
        }
        if (!destination.write(data)) source.pause();
        if (point.slow === direction) {
          source.pause();
          pacing = setTimeout(() => {
            pacing = null;
            if (!destination.writableNeedDrain) source.resume();
          }, 100);
        }
      });
      destination.on('drain', () => { if (!pacing) source.resume(); });
      source.once('close', () => clearTimeout(pacing));
      source.on('end', () => {
        // 断流不替任一端传 FIN；分别观察两个端点自行释放后才回收这两段 TCP。
        if (point.drop) source.end();
        else destination.end();
      });
      source.on('error', () => { if (!point.drop) destination.destroy(); });
    };
    bridge(left, right, 'out');
    bridge(right, left, 'in');
  }, port);
  return Object.assign(point, listener);
}

/** 两种独立拓扑。A 有可单独中断的入口和出口转发器，B 只有独立映射端口。 */
async function createPath(model, {
  heartbeat = 1200, clientHeartbeat = heartbeat, connect = 3000, max = 64, idle = 3000, cork,
  target, allowTarget,
} = {}) {
  assert.ok(MODELS.includes(model));
  const env = {
    TUNNEL_TEST_CORK: cork,
    TUNNEL_HEARTBEAT_TIMEOUT_MS: String(heartbeat), TUNNEL_STALL_TIMEOUT_MS: String(idle),
    TUNNEL_MAX_CONNECTIONS: String(max), TUNNEL_CONNECT_TIMEOUT_MS: String(connect),
  };
  const route = {
    model, hops: [],
    async startExit() {
      route.exit = await startRole(serverArgs(route.exit?.port ?? 0,
        allowTarget === undefined ? [] : ['--allow-target', allowTarget]), env);
    },
    async startClient(extra = [], overrides = {}) {
      const options = target === undefined ? extra : ['--target', target, ...extra];
      route.client = await startRole(clientArgs(route.entry.port, route.client?.port ?? 0, options), {
        ...env, TUNNEL_HEARTBEAT_TIMEOUT_MS: String(clientHeartbeat), ...overrides,
      });
    },
    async restore(index) {
      const old = route.hops[index];
      const next = index === 0 ? route.exit : route.hops[index - 1];
      route.hops[index] = await forwarder(next.port, old?.port);
    },
    get entry() { return route.hops.at(-1); },
    get proxy() { return route.client.port; },
    async close() {
      await Promise.all([route.client?.stop(), route.exit?.stop(), ...route.hops.map((hop) => hop.close())]);
    },
    async drained() {
      await until(() => route.hops.every((hop) => !hop.sockets.size), '转发器仍有未回收连接');
    },
  };
  try {
    await route.startExit();
    await route.restore(0);
    if (model === 'A') await route.restore(1);
    await route.startClient();
    return route;
  } catch (error) {
    await route.close();
    throw error;
  }
}

async function application(proxy) {
  const socket = net.connect({ host: HOST, port: proxy, allowHalfOpen: true });
  const reader = new SocketReader(socket);
  const closed = new Promise((resolve) => socket.once('close', resolve));
  await once(socket, 'connect');
  return { socket, reader, closed };
}

function greeting(port, protocol = 'SOCKS5') {
  if (protocol === 'SOCKS5') {
    return Buffer.concat([Buffer.from([5, 1, 0, 5, 1, 0]), encodeTarget(EXIT_NAME, port)]);
  }
  return Buffer.from(`CONNECT ${EXIT_NAME}:${port} HTTP/1.1\r\nHost: ${EXIT_NAME}:${port}\r\n\r\n`);
}

async function open(proxy, port, protocol = 'SOCKS5', early = Buffer.alloc(0)) {
  const app = await application(proxy);
  try {
    app.socket.write(Buffer.concat([greeting(port, protocol), early]));
    const expected = protocol === 'SOCKS5' ? Buffer.from([5, 0, 5, 0, 0, 1, 0, 0, 0, 0, 0, 0]) :
      Buffer.from('HTTP/1.1 200 Connection Established\r\n\r\n');
    assert.deepEqual(await app.reader.read(expected.length), expected);
    return app;
  } catch (error) {
    app.socket.destroy();
    throw error;
  }
}

async function exchange(app, bytes) {
  app.socket.write(bytes);
  assert.deepEqual(await app.reader.read(bytes.length), bytes);
}

async function roundtrip(proxy, port, payload, protocol) {
  const app = await open(proxy, port, protocol);
  try {
    app.socket.end(payload);
    assert.deepEqual(await app.reader.read(payload.length), payload);
    assert.equal(await app.closed, false);
    assert.equal(app.reader.length, 0);
    assert.equal(app.socket.readableEnded, true);
  } finally {
    app.socket.destroy();
  }
}

function post(proxy, port, payload) {
  return new Promise((resolve, reject) => {
    const req = http.request({
      host: HOST, port: proxy, path: `http://${EXIT_NAME}:${port}/upload`, method: 'POST', agent: false,
      headers: { 'Content-Length': payload.length },
    }, (response) => {
      const chunks = [];
      response.on('data', (chunk) => chunks.push(chunk));
      response.once('error', reject);
      response.once('end', () => resolve({ status: response.statusCode, data: Buffer.concat(chunks) }));
    });
    req.once('error', reject);
    req.end(payload);
  });
}

module.exports = {
  HOST, EXIT_NAME, MODELS, until, createPath, listen, application, greeting, open, exchange, roundtrip, post,
};
