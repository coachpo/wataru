'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const net = require('node:net');
const tls = require('node:tls');
const { spawn } = require('node:child_process');
const { once } = require('node:events');
const { encodeTarget, AUTH_VERSION } = require('../src/tunnel/protocol.js');
const f = require('./fixtures/tls.js');

const ROOT = path.join(__dirname, '..');

async function deadline(promise, message, milliseconds = 3000) {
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
  const temporary = [];
  const track = (socket) => {
    if (sockets.has(socket)) return socket;
    sockets.add(socket);
    socket.on('error', () => {});
    socket.once('close', () => sockets.delete(socket));
    return socket;
  };
  t.after(async () => {
    for (const socket of sockets) socket.destroy();
    await Promise.all([...servers].map((server) => new Promise((resolve) => server.close(resolve))));
    for (const directory of temporary) {
      for (const name of fs.readdirSync(directory)) fs.unlinkSync(path.join(directory, name));
      fs.rmdirSync(directory);
    }
  });
  return {
    track,
    async listen(server) {
      servers.add(server);
      // TLS 包装接管了原始 TCP 对象，生命周期以 TLSSocket 为准。
      if (server instanceof tls.Server) {
        server.on('secureConnection', track);
        server.on('tlsClientError', (_error, socket) => {
          if (socket) track(socket).destroy();
        });
      } else server.on('connection', track);
      await new Promise((resolve, reject) => {
        server.once('error', reject);
        server.listen(0, '127.0.0.1', resolve);
      });
      return server.address().port;
    },
    directory() {
      const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'simple-tunnel-security-'));
      temporary.push(directory);
      return directory;
    },
    async allSocketsClosed() {
      const end = Date.now() + 2500;
      while (sockets.size > 0 && Date.now() < end) await new Promise(setImmediate);
      assert.equal(sockets.size, 0, '失败握手的应用与传输连接应已清理');
    },
  };
}

async function freePort() {
  const probe = net.createServer();
  await new Promise((resolve) => probe.listen(0, '127.0.0.1', resolve));
  const port = probe.address().port;
  await new Promise((resolve) => probe.close(resolve));
  return port;
}

function start(t, args, options = {}) {
  const child = spawn(options.command ?? process.execPath, args, {
    cwd: ROOT, env: options.env ?? f.childEnv(), stdio: ['ignore', 'pipe', 'pipe'],
  });
  let output = '';
  let closed = false;
  const observers = new Set();
  const changed = () => { for (const observer of observers) observer(); };
  child.stdout.on('data', (chunk) => { output += chunk; changed(); });
  child.stderr.on('data', (chunk) => { output += chunk; changed(); });
  const exited = new Promise((resolve, reject) => {
    child.once('error', reject);
    child.once('close', (code, signal) => { closed = true; changed(); resolve({ code, signal, output }); });
  });
  t.after(async () => {
    if (!closed) child.kill('SIGTERM');
    await exited;
  });
  return {
    child, exited, output: () => output,
    async until(text) {
      await deadline(new Promise((resolve, reject) => {
        const check = () => {
          if (output.includes(text)) { observers.delete(check); resolve(); }
          else if (closed) { observers.delete(check); reject(new Error(`子进程未就绪就退出: ${output}`)); }
        };
        observers.add(check);
        check();
      }), `等待子进程 ${text} 超时`);
    },
  };
}

async function realServer(t, options = {}) {
  const port = await freePort();
  const process = start(t, f.serverArgs(port, options.args), { env: options.env });
  await process.until('已监听');
  return { port, process };
}

async function realClient(t, serverPort, options = {}) {
  const port = await freePort();
  const process = start(t, f.clientArgs(serverPort, port, options.args), { env: options.env });
  await process.until('已监听');
  return { port, process };
}

async function target(t, env) {
  let connections = 0;
  const port = await env.listen(net.createServer({ allowHalfOpen: true }, (socket) => {
    connections += 1;
    socket.on('data', (chunk) => socket.write(chunk));
    socket.once('end', () => socket.end());
  }));
  return { port, connections: () => connections };
}

async function proxyConnect(env, proxyPort, targetPort) {
  const socket = env.track(net.connect({ host: '127.0.0.1', port: proxyPort }));
  await once(socket, 'connect');
  const head = await deadline(new Promise((resolve, reject) => {
    let buffered = Buffer.alloc(0);
    const onData = (chunk) => {
      buffered = Buffer.concat([buffered, chunk]);
      const end = buffered.indexOf('\r\n\r\n');
      if (end === -1) return;
      socket.off('data', onData);
      socket.off('error', reject);
      if (buffered.length > end + 4) socket.unshift(buffered.subarray(end + 4));
      resolve(buffered.subarray(0, end + 4).toString());
    };
    socket.on('data', onData);
    socket.once('error', reject);
    socket.write(`CONNECT 127.0.0.1:${targetPort} HTTP/1.1\r\nHost: 127.0.0.1:${targetPort}\r\n\r\n`);
  }), '代理没有返回 CONNECT 状态');
  return { socket, head };
}

async function collect(socket) {
  return deadline(new Promise((resolve) => {
    const chunks = [];
    const errors = [];
    let ended = false;
    socket.on('data', (chunk) => chunks.push(chunk));
    socket.on('error', (error) => errors.push(error));
    socket.once('end', () => {
      ended = true;
      if (!socket.writableEnded) socket.end();
    });
    socket.once('close', () => resolve({ data: Buffer.concat(chunks), errors, ended }));
    socket.resume();
  }), '连接没有按预期结束');
}

function frame(payload) {
  const header = Buffer.from([0, payload.length >> 8, payload.length & 0xff]);
  return Buffer.concat([header, payload]);
}

test('CLI：可信服务器证书和 token 文件可建立半关闭隧道，文件优先于环境凭据', { timeout: 6000 }, async (t) => {
  const env = fixture(t);
  const destination = await target(t, env);
  const server = await realServer(t);
  const directory = env.directory();
  const tokenFile = path.join(directory, 'client.token');
  fs.writeFileSync(tokenFile, `${f.TOKEN_TEXT}\n`, { mode: 0o600 });
  const client = await realClient(t, server.port, {
    args: ['--token-file', tokenFile], env: f.childEnv({ TUNNEL_TOKEN: f.WRONG_TOKEN.toString('base64url') }),
  });
  const { socket, head } = await proxyConnect(env, client.port, destination.port);
  assert.match(head, /^HTTP\/1\.1 200 /);
  const received = collect(socket);
  socket.end('verified TLS response');
  assert.equal((await received).data.toString(), 'verified TLS response');
  assert.equal(destination.connections(), 1);
  assert.equal(client.process.output().includes(f.TOKEN_TEXT), false);
  assert.equal(server.process.output().includes(f.TOKEN_TEXT), false);
});

test('CLI：证书验证失败时不得发送客户端凭据或连接目标', { timeout: 12000 }, async (t) => {
  for (const scenario of [
    { name: '不受信任的 CA', server: {}, args: ['--ca-file', path.join(__dirname, 'fixtures/tls-wrong-ca.pem')] },
    { name: '主机名不匹配', server: {}, args: ['--server-name', 'wrong.invalid'] },
    { name: '已过期证书', server: { cert: f.EXPIRED_CERT }, args: [] },
  ]) {
    await t.test(scenario.name, async (t) => {
      const env = fixture(t);
      const destination = await target(t, env);
      let applicationBytes = 0;
      const serverPort = await env.listen(tls.createServer(f.serverOptions({ handshakeTimeout: 200, ...scenario.server }), (socket) => {
        env.track(socket);
        socket.on('data', (chunk) => { applicationBytes += chunk.length; });
      }));
      const client = await realClient(t, serverPort, { args: scenario.args });
      const { socket, head } = await proxyConnect(env, client.port, destination.port);
      assert.match(head, /^HTTP\/1\.1 502 /);
      await collect(socket);
      await env.allSocketsClosed();
      assert.equal(applicationBytes, 0, '任何 AUTH 字节都不得发给证书未通过的端点');
      assert.equal(destination.connections(), 0);
      assert.equal(client.process.output().includes(f.TOKEN_TEXT), false);
    });
  }
});

test('CLI：错误客户端凭据失败且不得连接目标', { timeout: 6000 }, async (t) => {
  const env = fixture(t);
  const destination = await target(t, env);
  const server = await realServer(t);
  const client = await realClient(t, server.port, { env: f.childEnv({ TUNNEL_TOKEN: f.WRONG_TOKEN.toString('base64url') }) });
  const { socket, head } = await proxyConnect(env, client.port, destination.port);
  assert.match(head, /^HTTP\/1\.1 502 /);
  await collect(socket);
  assert.equal(destination.connections(), 0);
  assert.equal(server.process.child.exitCode, null);
  assert.equal(client.process.output().includes(f.TOKEN_TEXT), false);
  assert.equal(server.process.output().includes(f.WRONG_TOKEN.toString('base64url')), false);
});

test('CLI：AUTH 版本、凭据或存活期限无效时，即使紧跟 OPEN 也不连接目标', { timeout: 6000 }, async (t) => {
  const env = fixture(t);
  const destination = await target(t, env);
  const server = await realServer(t);
  for (const [version, token, ms] of [
    [3, f.TOKEN, 90_000], [AUTH_VERSION, f.WRONG_TOKEN, 90_000],
    [AUTH_VERSION, f.TOKEN, 0], [AUTH_VERSION, f.TOKEN, 0x80000000],
  ]) {
    const socket = env.track(await f.connectTls(server.port));
    const closed = collect(socket);
    const timer = Buffer.alloc(4);
    timer.writeUInt32BE(ms);
    socket.write(Buffer.concat([Buffer.from([version]), token, timer, frame(encodeTarget('127.0.0.1', destination.port))]));
    await closed;
    assert.equal(destination.connections(), 0);
  }
  assert.equal(server.process.child.exitCode, null);
});

test('CLI：TLS 入口拒绝明文，客户端仅尝试 TLS', { timeout: 6000 }, async (t) => {
  const env = fixture(t);
  const destination = await target(t, env);
  const server = await realServer(t);
  const plain = env.track(net.connect({ host: '127.0.0.1', port: server.port }));
  await once(plain, 'connect');
  const plainClosed = collect(plain);
  plain.write(Buffer.concat([Buffer.from([3]), Buffer.alloc(32)]));
  await plainClosed;
  assert.equal(destination.connections(), 0);
  let plainConnections = 0;
  const firstBytes = [];
  const plainPort = await env.listen(net.createServer((socket) => {
    plainConnections += 1;
    socket.once('data', (chunk) => {
      firstBytes.push(chunk[0]);
      socket.end(Buffer.concat([Buffer.from([3]), Buffer.alloc(64)]));
    });
  }));
  const client = await realClient(t, plainPort);
  const { socket, head } = await proxyConnect(env, client.port, destination.port);
  assert.match(head, /^HTTP\/1\.1 502 /);
  await collect(socket);
  assert.equal(plainConnections, 1, 'TLS 失败后不得继续拨号');
  assert.deepEqual(firstBytes, [0x16], '首个 TLS 记录必须是握手');
  assert.equal(destination.connections(), 0);
});

test('CLI：缺少身份、凭据格式错误及未知选项均明确失败且不回显秘密', { timeout: 10000 }, async (t) => {
  const marker = 'secret-must-not-be-logged';
  const cases = [
    { name: '缺少服务器身份', args: ['server.js', '--port', '0'], env: f.childEnv(), expected: /cert-file.*key-file/ },
    { name: '缺少客户端凭据', args: f.serverArgs(0), env: f.childEnv({ TUNNEL_TOKEN: undefined }), expected: /凭据/ },
    { name: '凭据长度或格式错误', args: f.serverArgs(0), env: f.childEnv({ TUNNEL_TOKEN: marker }), expected: /32 字节.*base64url/ },
    { name: '证书与私钥不匹配', args: f.serverArgs(0, ['--cert-file', f.CA_FILE]), env: f.childEnv(), expected: /key values mismatch|KEY_VALUES_MISMATCH/i },
    { name: '拒绝 --password 参数', args: ['client.js', `--password=${marker}`], env: f.childEnv(), expected: /未知参数 --password/ },
    { name: '带后缀的端口', args: f.clientArgs(443, '57724x'), env: f.childEnv(), expected: /端口不合法/ },
    { name: '建链期限超出 Node 定时器范围', args: f.serverArgs(0, ['--connect-timeout', '2147483648']), env: f.childEnv(), expected: /超过定时器范围/ },
    { name: '心跳期限不能为零', args: f.clientArgs(443, 0, ['--heartbeat-timeout', '0']), env: f.childEnv(), expected: /存活超时.*不合法/ },
    { name: '无进展期限需要完整的毫秒值', args: f.serverArgs(0), env: f.childEnv({ TUNNEL_STALL_TIMEOUT_MS: '30s' }), expected: /无进展超时.*不合法/ },
    { name: '不接受内联 token', args: ['client.js', `--token=${f.TOKEN_TEXT}`], env: f.childEnv(), expected: /未知参数 --token/ },
  ];
  for (const scenario of cases) {
    await t.test(scenario.name, async (t) => {
      const process = start(t, scenario.args, { env: scenario.env });
      const result = await deadline(process.exited, '配置错误的进程未退出');
      assert.notEqual(result.code, 0);
      assert.match(result.output, scenario.expected);
      assert.equal(result.output.includes('已监听'), false);
      assert.equal(result.output.includes(marker), false);
      assert.equal(result.output.includes(f.TOKEN_TEXT), false);
      assert.equal(result.output.includes(f.KEY.toString()), false);
    });
  }
});

test('daemon：子进程错误参数中的凭据不写入监督日志', { timeout: 6000 }, async (t) => {
  const env = fixture(t);
  const directory = env.directory();
  const secret = 'daemon-argv-secret-must-stay-redacted';
  const process = start(t, ['daemon.js', '--pid-file', path.join(directory, 'daemon.pid'),
    '--restart-delay', '50', '--max-delay', '100', '--entry', path.join(ROOT, 'client.js'), '--', `--password=${secret}`]);
  await process.until('未知参数 --password');
  process.child.kill('SIGTERM');
  const result = await deadline(process.exited, '守护进程未响应停止');
  assert.equal(result.output.includes(secret), false);
  assert.match(result.output, /拉起 client\.js/);
});

test('bin/tunnel fg：隔离配置正确传递凭据、CA 与服务器身份', { timeout: 6000 }, async (t) => {
  const env = fixture(t);
  const directory = env.directory();
  const destination = await target(t, env);
  const server = await realServer(t);
  const port = await freePort();
  const tokenFile = path.join(directory, 'client.token');
  const envFile = path.join(directory, 'env');
  fs.writeFileSync(tokenFile, `${f.TOKEN_TEXT}\n`, { mode: 0o600 });
  const quoted = (value) => `'${String(value).replace(/'/g, "'\\''")}'`;
  fs.writeFileSync(envFile, [
    `TUNNEL_TOKEN_FILE=${quoted(tokenFile)}`,
    `TUNNEL_TLS_CA_FILE=${quoted(f.CA_FILE)}`,
    'TUNNEL_TLS_SERVER_NAME=localhost',
    `TUNNEL_SERVER=127.0.0.1:${server.port}`,
    'TUNNEL_LOCAL_HOST=127.0.0.1',
    `TUNNEL_LOCAL_PORT=${port}`,
  ].join('\n'), { mode: 0o600 });
  const process = start(t, ['fg', 'client'], {
    command: path.join(ROOT, 'bin/tunnel'),
    env: f.childEnv({
      TUNNEL_TOKEN: undefined,
      TUNNEL_STATE_DIR: path.join(directory, 'isolated-state'),
      TUNNEL_ENV: envFile,
      PATH: `${path.dirname(global.process.execPath)}:${global.process.env.PATH}`,
    }),
  });
  await process.until('已监听');
  const { socket, head } = await proxyConnect(env, port, destination.port);
  assert.match(head, /^HTTP\/1\.1 200 /);
  const received = collect(socket);
  socket.end('wrapper TLS');
  assert.equal((await received).data.toString(), 'wrapper TLS');
  assert.equal(process.output().includes(f.TOKEN_TEXT), false);
});
