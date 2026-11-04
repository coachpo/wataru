'use strict';

/**
 * 端到端测试：真的启动 server.js 与 client.js 两个进程，用最小 SOCKS5 客户通过隧道取数据。
 * 覆盖单测碰不到的部分：命令行参数、默认值、真实进程间的转发与失败应答。
 */

const test = require('node:test');
const assert = require('node:assert/strict');
const net = require('node:net');
const tls = require('node:tls');
const http = require('node:http');
const crypto = require('node:crypto');
const { once } = require('node:events');
const path = require('node:path');
const { spawn } = require('node:child_process');

const { serverHandshake, clientHandshake, encodeTarget } = require('../tunnel.js');
const { TOKEN, WRONG_TOKEN, serverOptions, connectTls, childEnv, serverArgs, clientArgs } = require('./fixtures/tls.js');

const ROOT = path.join(__dirname, '..');
const children = [];
const peerSockets = new Set();
let origin = null;
let originPort = 0;
let echoServer = null;
let echoPort = 0;
let serverPort = 0;
let clientPort = 0;

function hash(buffer) {
  return crypto.createHash('sha256').update(buffer).digest('hex');
}

/** 让操作系统分配一个空闲端口（先占后放，供子进程监听用）。 */
function freePort() {
  return new Promise((resolve, reject) => {
    const probe = net.createServer();
    probe.on('error', reject);
    probe.listen(0, '127.0.0.1', () => {
      const { port } = probe.address();
      probe.close(() => resolve(port));
    });
  });
}

function startProcess(args, env = childEnv()) {
  const child = spawn(process.execPath, args, { cwd: ROOT, env, stdio: ['ignore', 'pipe', 'pipe'] });
  child.log = '';
  child.stdout.on('data', (chunk) => {
    child.log += chunk.toString();
  });
  child.stderr.on('data', (chunk) => {
    child.log += chunk.toString();
  });
  child.on('error', (err) => {
    child.log += `spawn error: ${err.message}\n`;
  });
  children.push(child);
  return child;
}

async function waitListening(port, child) {
  const deadline = Date.now() + 10_000;
  while (Date.now() < deadline) {
    if (child.exitCode !== null) throw new Error(`子进程提前退出: ${child.log}`);
    const ok = await new Promise((resolve) => {
      const socket = net.connect({ port, host: '127.0.0.1' });
      socket.on('connect', () => {
        socket.destroy();
        resolve(true);
      });
      socket.on('error', () => resolve(false));
    });
    if (ok) return;
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  throw new Error(`等待 ${port} 监听超时: ${child.log}`);
}

/** 最小 SOCKS5 客户端：只支持无认证 + CONNECT，返回已连通的 socket 与服务端应答码。 */
function socksConnect({ socksPort, targetHost, targetPort }) {
  return new Promise((resolve, reject) => {
    const socket = net.connect({ port: socksPort, host: '127.0.0.1' });
    socket.on('error', reject);
    let buffer = Buffer.alloc(0);
    let stage = 'method';

    socket.on('connect', () => socket.write(Buffer.from([0x05, 0x01, 0x00])));
    socket.on('end', () => reject(new Error('SOCKS5 连接在握手完成前关闭')));

    socket.on('data', (chunk) => {
      buffer = Buffer.concat([buffer, chunk]);

      if (stage === 'method') {
        if (buffer.length < 2) return;
        if (buffer[0] !== 0x05 || buffer[1] !== 0x00) {
          socket.destroy();
          reject(new Error(`方式协商失败: ${buffer.toString('hex')}`));
          return;
        }
        buffer = buffer.subarray(2);
        stage = 'reply';
        const name = Buffer.from(targetHost, 'utf8');
        socket.write(
          Buffer.concat([
            Buffer.from([0x05, 0x01, 0x00, 0x03, name.length]),
            name,
            Buffer.from([targetPort >> 8, targetPort & 0xff]),
          ]),
        );
        return;
      }

      // CONNECT 应答：| ver | rep | rsv | atyp | addr | port |
      if (buffer.length < 5) return;
      const rep = buffer[1];
      const atyp = buffer[3];
      const addressLength = atyp === 0x01 ? 4 : atyp === 0x04 ? 16 : buffer[4] + 1;
      const replyLength = 4 + addressLength + 2;
      if (buffer.length < replyLength) return;
      buffer = buffer.subarray(replyLength);
      socket.removeAllListeners('data');
      socket.removeAllListeners('end');
      if (buffer.length > 0) socket.unshift(buffer);
      resolve({ socket, rep });
    });
  });
}

function readAll(socket) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    socket.on('data', (chunk) => chunks.push(chunk));
    socket.on('end', () => resolve(Buffer.concat(chunks)));
    socket.on('error', reject);
  });
}

/** 通过本地 SOCKS5 发一个 HTTP/1.1 请求（Connection: close）并解析响应。 */
async function httpThroughTunnel({ socksPort, targetHost, targetPort, method = 'GET', path: urlPath = '/', body = Buffer.alloc(0) }) {
  const { socket, rep } = await socksConnect({ socksPort, targetHost, targetPort });
  assert.equal(rep, 0, `CONNECT 应答码应为 0，收到 ${rep}`);

  const head =
    `${method} ${urlPath} HTTP/1.1\r\n` +
    `host: ${targetHost}:${targetPort}\r\n` +
    `content-length: ${body.length}\r\n` +
    'connection: close\r\n\r\n';
  socket.write(Buffer.concat([Buffer.from(head, 'latin1'), body]));

  const raw = await readAll(socket);
  const split = raw.indexOf('\r\n\r\n');
  assert.notEqual(split, -1, '响应缺少头部结束标记');
  const headText = raw.subarray(0, split).toString('latin1');
  const status = Number(headText.split(' ')[1]);
  return { status, head: headText, body: raw.subarray(split + 4) };
}

/** 经本地 HTTP 代理发绝对地址请求（代理形式），直接拿到状态码与正文。 */
function httpProxyGet({ proxyPort, target, agent }) {
  return new Promise((resolve, reject) => {
    const request = http.request({ host: '127.0.0.1', port: proxyPort, path: target, method: 'GET', agent }, (response) => {
      const chunks = [];
      response.on('data', (chunk) => chunks.push(chunk));
      response.on('end', () => resolve({ status: response.statusCode, body: Buffer.concat(chunks).toString() }));
    });
    request.on('error', reject);
    request.end();
  });
}

/** 经本地 HTTP 代理发 CONNECT，把已建立的隧道 socket 交给调用方。 */
function httpProxyConnect({ proxyPort, authority }) {
  return new Promise((resolve, reject) => {
    const request = http.request({ host: '127.0.0.1', port: proxyPort, method: 'CONNECT', path: authority });
    request.on('connect', (response, socket) => resolve({ status: response.statusCode, socket }));
    request.on('error', reject);
    request.end();
  });
}

function delay(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

/** 在 TLS 外层注入真实 TCP RST，不依赖 TLSSocket 的底层句柄实现。 */
async function resetTap(t, upstreamPort) {
  const sockets = new Set();
  const track = (socket) => {
    sockets.add(socket);
    socket.on('error', () => {});
    socket.once('close', () => sockets.delete(socket));
    return socket;
  };
  const server = net.createServer({ allowHalfOpen: true }, (downstream) => {
    track(downstream);
    const upstream = track(net.connect({ host: '127.0.0.1', port: upstreamPort, allowHalfOpen: true }));
    downstream.pipe(upstream);
    upstream.pipe(downstream);
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  t.after(() => {
    for (const socket of sockets) socket.destroy();
    return new Promise((resolve) => server.close(resolve));
  });
  return {
    port: server.address().port,
    reset() { for (const socket of sockets) socket.resetAndDestroy(); },
  };
}

function trackPeer(socket) {
  peerSockets.add(socket);
  socket.once('close', () => peerSockets.delete(socket));
}

test.before(async () => {
  origin = http.createServer((req, res) => {
    if (req.url === '/big') {
      const payload = Buffer.alloc(1 << 20);
      for (let i = 0; i < payload.length; i += 1) payload[i] = i % 251;
      res.writeHead(200, { 'content-type': 'application/octet-stream', 'content-length': payload.length });
      res.end(payload);
      return;
    }
    if (req.url === '/echo') {
      const chunks = [];
      req.on('data', (chunk) => chunks.push(chunk));
      req.on('end', () => {
        const payload = Buffer.concat(chunks);
        res.writeHead(200, { 'content-type': 'application/octet-stream', 'content-length': payload.length });
        res.end(payload);
      });
      return;
    }
    const message = `origin ok:${req.url}`;
    res.writeHead(200, { 'content-type': 'text/plain', 'content-length': Buffer.byteLength(message) });
    res.end(message);
  });
  origin.on('connection', trackPeer);
  await new Promise((resolve) => origin.listen(0, '127.0.0.1', resolve));
  originPort = origin.address().port;

  // 原始 TCP 回显：收到什么立刻回什么，用来制造“上下行同时流动”的背压场景。
  echoServer = net.createServer((socket) => {
    socket.on('error', () => {});
    socket.on('data', (chunk) => {
      if (!socket.write(chunk)) {
        socket.pause();
        socket.once('drain', () => socket.resume());
      }
    });
  });
  echoServer.on('connection', trackPeer);
  await new Promise((resolve) => echoServer.listen(0, '127.0.0.1', resolve));
  echoPort = echoServer.address().port;

  serverPort = await freePort();
  clientPort = await freePort();

  const server = startProcess(serverArgs(serverPort));
  await waitListening(serverPort, server);

  const client = startProcess(clientArgs(serverPort, clientPort));
  await waitListening(clientPort, client);
});

test.after(async () => {
  for (const socket of peerSockets) socket.destroy();
  await Promise.all(children.map(async (child) => {
    if (child.exitCode !== null || child.signalCode !== null) return;
    const exited = once(child, 'exit');
    child.kill('SIGTERM');
    await exited;
  }));
  await Promise.all([origin, echoServer].filter(Boolean).map((server) => new Promise((resolve) => server.close(resolve))));
});

test('端到端：域名交给服务器解析（本机不做 DNS）', async () => {
  // 目标是 localhost：本地 SOCKS5 只按字符串转发，解析发生在服务器侧。
  const response = await httpThroughTunnel({
    socksPort: clientPort,
    targetHost: 'localhost',
    targetPort: originPort,
    path: '/hello',
  });
  assert.equal(response.status, 200);
  assert.equal(response.body.toString(), 'origin ok:/hello');
});

test('端到端：1 MiB 上行与下行都完整', async () => {
  const download = await httpThroughTunnel({
    socksPort: clientPort,
    targetHost: '127.0.0.1',
    targetPort: originPort,
    path: '/big',
  });
  assert.equal(download.status, 200);
  assert.equal(download.body.length, 1 << 20);

  const upload = crypto.randomBytes(1 << 20);
  const echoed = await httpThroughTunnel({
    socksPort: clientPort,
    targetHost: '127.0.0.1',
    targetPort: originPort,
    method: 'POST',
    path: '/echo',
    body: upload,
  });
  assert.equal(echoed.status, 200);
  assert.equal(hash(echoed.body), hash(upload));
});

test('端到端：8 MiB 双向同时流动不被截断（背压回归）', { timeout: 20_000 }, async () => {
  // 回归测试：单帧上限 16 KiB，一块明文会被切成多帧。
  // 早期实现在底层写满时直接丢掉本次剩余帧并等待 drain，同时漏掉 raw 的恢复时机，
  // 于是一旦出现背压连接就静默停住。回显型流量（WebSocket 流式响应、隧道里跑代理）
  // 会让上下行同时有大块数据，1 MiB 时缓冲吃得下不会触发，必须用更大的载荷。
  const { socket, rep } = await socksConnect({ socksPort: clientPort, targetHost: '127.0.0.1', targetPort: echoPort });
  assert.equal(rep, 0, `CONNECT 应答码应为 0，收到 ${rep}`);

  const payload = crypto.randomBytes(8 << 20);
  let received = 0;
  const finished = new Promise((resolve, reject) => {
    socket.on('data', (chunk) => {
      received += chunk.length;
      if (received >= payload.length) resolve();
    });
    socket.on('error', reject);
    socket.on('close', resolve);
  });

  socket.write(payload);
  await finished;
  assert.equal(received, payload.length, '回显字节数应与上传一致');
  socket.destroy();
});

test('端到端：20 条并发隧道互不干扰', async () => {
  const responses = await Promise.all(
    Array.from({ length: 20 }, (unused, index) =>
      httpThroughTunnel({
        socksPort: clientPort,
        targetHost: '127.0.0.1',
        targetPort: originPort,
        path: `/c${index}`,
      }),
    ),
  );
  responses.forEach((response, index) => {
    assert.equal(response.status, 200);
    assert.equal(response.body.toString(), `origin ok:/c${index}`);
  });
});

test('端到端凭据不一致：本地 SOCKS5 回"常规失败"而不是把连接挂住', async () => {
  const badPort = await freePort();
  const bad = startProcess(clientArgs(serverPort, badPort), childEnv({ TUNNEL_TOKEN: WRONG_TOKEN.toString('base64url') }));
  await waitListening(badPort, bad);

  const { socket, rep } = await socksConnect({ socksPort: badPort, targetHost: '127.0.0.1', targetPort: originPort });
  assert.equal(rep, 1, '客户端凭据不一致时应答常规失败');
  socket.destroy();
});

test('端到端：服务器端口不再接受 SOCKS5 请求', async () => {
  const raw = net.connect({ port: serverPort, host: '127.0.0.1' });
  raw.on('error', () => {});
  const replies = [];
  raw.on('data', (chunk) => replies.push(chunk));

  const closed = new Promise((resolve) => {
    raw.once('close', resolve);
    raw.once('end', () => {
      raw.destroy();
      resolve();
    });
  });
  raw.write(Buffer.from([0x05, 0x01, 0x00, 0x05, 0x01]));
  await closed;
  assert.deepEqual(Buffer.concat(replies), Buffer.alloc(0), '服务器不应给出代理应答');
});

test('端到端：HTTP 代理绝对地址请求可用，且支持同连接 keep-alive', async () => {
  const agent = new http.Agent({ keepAlive: true, maxSockets: 1 });
  try {
    const first = await httpProxyGet({ proxyPort: clientPort, target: `http://127.0.0.1:${originPort}/abs-one`, agent });
    assert.equal(first.status, 200);
    assert.equal(first.body, `origin ok:http://127.0.0.1:${originPort}/abs-one`);

    const second = await httpProxyGet({ proxyPort: clientPort, target: `http://127.0.0.1:${originPort}/abs-two`, agent });
    assert.equal(second.status, 200);
    assert.equal(second.body, `origin ok:http://127.0.0.1:${originPort}/abs-two`);
  } finally {
    agent.destroy();
  }
});

test('端到端：HTTP 代理 CONNECT 可用（HTTPS 类客户端走的就是这条路径）', async () => {
  const { status, socket } = await httpProxyConnect({ proxyPort: clientPort, authority: `127.0.0.1:${originPort}` });
  assert.equal(status, 200);

  const response = new Promise((resolve, reject) => {
    const chunks = [];
    socket.on('data', (chunk) => chunks.push(chunk));
    socket.on('end', () => resolve(Buffer.concat(chunks)));
    socket.on('error', reject);
  });
  socket.write(`GET /via-connect HTTP/1.1\r\nhost: 127.0.0.1:${originPort}\r\nconnection: close\r\n\r\n`);

  const raw = await response;
  const split = raw.indexOf('\r\n\r\n');
  assert.notEqual(split, -1, 'CONNECT 之后的响应缺少头部结束标记');
  assert.equal(raw.subarray(0, split).toString('latin1').split(' ')[1], '200');
  assert.equal(raw.subarray(split + 4).toString(), 'origin ok:/via-connect');
});

test('端到端：HTTP 代理把隧道失败映射为 502，并拒绝非代理形式请求', async () => {
  const deadPort = await freePort();
  const failed = await httpProxyGet({ proxyPort: clientPort, target: `http://127.0.0.1:${deadPort}/nope` });
  assert.equal(failed.status, 502, '目标连不上时应答 502（而不是把连接挂住）');

  // 相对地址不是代理请求（例如把代理端口当成网站直接访问）。
  const relative = await new Promise((resolve, reject) => {
    const request = http.request({ host: '127.0.0.1', port: clientPort, path: '/relative', method: 'GET' }, (response) => {
      response.resume();
      response.on('end', () => resolve(response.statusCode));
    });
    request.on('error', reject);
    request.end();
  });
  assert.equal(relative, 400);
});

test('端到端：隧道握手后对端 RST 不会杀掉进程（客户端与服务器都存活）', { timeout: 20_000 }, async (t) => {
  // 回归：FramedSocket 必须在创建时常驻 error 监听。此前从握手完成到 relay() 之间
  // 没有任何监听，握手后对端 RST 会变成未捕获的 'error' 事件，进程以非 0 退出。

  // --- 客户端侧：握手成功后 100ms 立刻 RST 的“坏服务器” ---
  let rogueTap;
  const rogueSockets = new Set();
  const rogue = tls.createServer(serverOptions(), (raw) => {
    rogueSockets.add(raw);
    raw.on('error', () => {});
    raw.once('close', () => rogueSockets.delete(raw));
    serverHandshake(raw, TOKEN)
      .then((tunnel) => {
        tunnel.on('data', () => {});
        setTimeout(() => rogueTap.reset(), 100);
      })
      .catch(() => raw.destroy());
  });
  await new Promise((resolve) => rogue.listen(0, '127.0.0.1', resolve));
  t.after(() => {
    for (const socket of rogueSockets) socket.destroy();
    return new Promise((resolve) => rogue.close(resolve));
  });
  rogueTap = await resetTap(t, rogue.address().port);

  const victimPort = await freePort();
  const victimClient = startProcess(clientArgs(rogueTap.port, victimPort));
  await waitListening(victimPort, victimClient);

  const probe = await socksConnect({ socksPort: victimPort, targetHost: 'example.com', targetPort: 80 });
  assert.equal(probe.rep, 1, '握手后 RST 应答“常规失败”，而不是把本地连接直接关掉');
  probe.socket.destroy();
  await delay(300);
  assert.equal(victimClient.exitCode, null, `客户端不应因 RST 退出: ${victimClient.log}`);

  // --- 服务器侧：握手后只发半个请求头就 RST 的“坏客户端” ---
  const victimServerPort = await freePort();
  const victimServer = startProcess(serverArgs(victimServerPort));
  await waitListening(victimServerPort, victimServer);

  const badClientTap = await resetTap(t, victimServerPort);
  const raw = await connectTls(badClientTap.port);
  const rogueTunnel = await clientHandshake(raw, TOKEN);
  t.after(() => rogueTunnel.destroy());
  rogueTunnel.write(encodeTarget('example.com', 80).subarray(0, 2)); // 半个请求头
  await delay(150);
  badClientTap.reset();
  await delay(300);
  assert.equal(victimServer.exitCode, null, `服务器不应因 RST 退出: ${victimServer.log}`);

  // RST 之后服务器必须还能继续服务：另开一条隧道，经回显端口取回 4 字节。
  const live = await connectTls(victimServerPort);
  const liveTunnel = await clientHandshake(live, TOKEN);
  liveTunnel.write(encodeTarget('127.0.0.1', echoPort));
  const [status] = await liveTunnel.readExactly(1);
  assert.equal(status, 0, 'RST 之后服务器仍应能建立新隧道');
  liveTunnel.write(Buffer.from('ping'));
  const echoed = await liveTunnel.readExactly(4);
  assert.equal(echoed.toString(), 'ping');
  liveTunnel.destroy();
  live.destroy();
});

async function startSilentTunnel(t, handshake) {
  const sockets = new Set();
  let ready;
  let closed;
  const targetReady = new Promise((resolve) => { ready = resolve; });
  const remoteClosed = new Promise((resolve) => { closed = resolve; });
  const accept = (raw) => {
    sockets.add(raw);
    raw.on('error', () => {});
    raw.once('close', () => { sockets.delete(raw); closed(); });
    if (!handshake) {
      raw.once('data', ready);
      return;
    }
    serverHandshake(raw, TOKEN).then(async (tunnel) => {
      await tunnel.readTarget();
      ready();
    }).catch(() => raw.destroy());
  };
  const fake = handshake ? tls.createServer(serverOptions(), accept) : net.createServer(accept);
  await new Promise((resolve) => fake.listen(0, '127.0.0.1', resolve));
  const proxyPort = await freePort();
  const child = startProcess(clientArgs(fake.address().port, proxyPort, ['--connect-timeout', '500']));
  t.after(async () => {
    for (const raw of sockets) raw.destroy();
    await new Promise((resolve) => fake.close(resolve));
    if (child.exitCode === null && child.signalCode === null) {
      const exited = once(child, 'exit');
      child.kill('SIGTERM');
      await exited;
    }
  });
  await waitListening(proxyPort, child);
  return { proxyPort, targetReady, remoteClosed };
}

test('端到端：HTTP 握手 / 目标状态超时返回 504 并关闭远端连接', { timeout: 10_000 }, async (t) => {
  for (const handshake of [false, true]) {
    const remote = await startSilentTunnel(t, handshake);
    const pending = handshake
      ? httpProxyGet({ proxyPort: remote.proxyPort, target: 'http://target.invalid/' })
      : httpProxyConnect({ proxyPort: remote.proxyPort, authority: 'target.invalid:443' });
    await remote.targetReady;
    const response = await pending;
    assert.equal(response.status, 504);
    response.socket?.destroy();
    await remote.remoteClosed;
  }
});

test('端到端：SOCKS5 握手 / 目标状态超时返回 0x06 并关闭远端连接', { timeout: 10_000 }, async (t) => {
  for (const handshake of [false, true]) {
    const remote = await startSilentTunnel(t, handshake);
    const pending = socksConnect({ socksPort: remote.proxyPort, targetHost: 'target.invalid', targetPort: 443 });
    await remote.targetReady;
    const { socket, rep } = await pending;
    assert.equal(rep, 0x06);
    socket.destroy();
    await remote.remoteClosed;
  }
});
