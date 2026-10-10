'use strict';

/**
 * 端到端测试：真的启动 server.js 与 client.js 两个进程，用最小 SOCKS5 客户通过隧道取数据。
 * 覆盖单测碰不到的部分：命令行参数、默认值、真实进程间的转发与失败应答。
 */

const test = require('node:test');
const assert = require('node:assert/strict');
const net = require('node:net');
const http = require('node:http');
const crypto = require('node:crypto');
const path = require('node:path');
const { spawn } = require('node:child_process');

const ROOT = path.join(__dirname, '..');
const PASSWORD = 'e2e-password-1';

const children = [];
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

function startProcess(args) {
  const child = spawn(process.execPath, args, { cwd: ROOT, stdio: ['ignore', 'pipe', 'pipe'] });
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
  await new Promise((resolve) => echoServer.listen(0, '127.0.0.1', resolve));
  echoPort = echoServer.address().port;

  serverPort = await freePort();
  clientPort = await freePort();

  const server = startProcess(['server.js', '--host', '127.0.0.1', '--port', String(serverPort), '--password', PASSWORD]);
  await waitListening(serverPort, server);

  const client = startProcess([
    'client.js',
    '--server',
    `127.0.0.1:${serverPort}`,
    '--port',
    String(clientPort),
    '--password',
    PASSWORD,
  ]);
  await waitListening(clientPort, client);
});

test.after(() => {
  for (const child of children) child.kill('SIGTERM');
  origin?.close();
  echoServer?.close();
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

test('端到端口令不一致：本地 SOCKS5 回"常规失败"而不是把连接挂住', async () => {
  const badPort = await freePort();
  const bad = startProcess([
    'client.js',
    '--server',
    `127.0.0.1:${serverPort}`,
    '--port',
    String(badPort),
    '--password',
    'definitely-wrong-password',
  ]);
  await waitListening(badPort, bad);

  const { socket, rep } = await socksConnect({ socksPort: badPort, targetHost: '127.0.0.1', targetPort: originPort });
  assert.equal(rep, 1, '口令不一致时应答常规失败');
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
  raw.write(Buffer.from([0x05, 0x01, 0x00]));
  await closed;
  assert.deepEqual(Buffer.concat(replies), Buffer.alloc(0), '服务器不应给出代理应答');
});
