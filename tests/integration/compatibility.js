'use strict';

// legacy/ 来自历史提交的 git archive，不用当前代码模拟旧客户端或旧出口。
const assert = require('node:assert/strict');
const http = require('node:http');
const path = require('node:path');
const test = require('node:test');
const { fork } = require('node:child_process');
const { once } = require('node:events');
const { openPacket } = require('../../core/src/packet/client.js');
const { application, listen, post, roundtrip } = require('../../core/test/fixtures/path.js');
const { childEnv, clientArgs, clientConfig, serverArgs } = require('../../core/test/fixtures/tls.js');

const root = path.resolve(__dirname, '../..');
const bytes = 2 * 1024 * 1024;
const legacy = require('../../legacy/package.json');
assert.equal(legacy.name, 'simple-tunnel');
assert.equal(legacy.version, '5.0.0');

async function role(t, directory, [entry, ...args]) {
  const child = fork(entry, args, {
    cwd: path.join(root, directory), silent: true, env: childEnv(),
    execArgv: ['--require', './test/fixtures/path-role.js'],
  });
  let log = '';
  child.stdout.on('data', (data) => { log += data; });
  child.stderr.on('data', (data) => { log += data; });
  const exited = once(child, 'exit');
  t.after(async () => {
    if (child.exitCode === null && child.signalCode === null) child.kill();
    const [code] = await exited;
    assert.equal(code, 0, log);
    assert.doesNotMatch(log, /未捕获异常|未处理的 Promise|MaxListenersExceeded/);
  });
  const [message] = await Promise.race([
    once(child, 'message'),
    exited.then(() => { throw new Error(`${directory}/${entry} 未启动：${log}`); }),
  ]);
  assert.equal(message.type, 'listening');
  assert.ok(message.port > 0);
  return message.port;
}

function payload(channel) {
  const body = Buffer.allocUnsafe(bytes);
  for (let i = 0; i < bytes; i += 4) body.writeUInt32BE(channel * bytes + i, i);
  return body;
}

async function fixedRoundtrip(port, body) {
  const app = await application(port);
  try {
    app.socket.end(body);
    assert.deepEqual(await app.reader.read(bytes), body);
    assert.equal(await app.closed, false);
    assert.equal(app.reader.length, 0);
    assert.equal(app.socket.readableEnded, true);
  } finally {
    app.socket.destroy();
  }
}

for (const [source, dest] of [['core', 'legacy'], ['legacy', 'core']]) {
  test(`${source} 入口 → ${dest} 出口：v6 四种入口并发双向各 2 MiB`, { timeout: 30000 }, async (t) => {
    let tcpConnections = 0;
    let requests = 0;
    const echo = await listen((socket) => {
      tcpConnections++;
      socket.pipe(socket);
    });
    t.after(() => echo.close());
    const web = http.createServer((request, response) => {
      requests++;
      const chunks = [];
      request.on('data', (chunk) => chunks.push(chunk));
      request.on('end', () => {
        response.writeHead(201);
        response.end(Buffer.concat(chunks));
      });
    });
    web.listen(0, '127.0.0.1');
    await once(web, 'listening');
    t.after(() => {
      web.closeAllConnections();
      return new Promise((resolve) => web.close(resolve));
    });

    const server = await role(t, dest, serverArgs(0, dest === 'core' ? ['--udp', '1'] : []));
    if (dest === 'legacy') {
      for (const kind of ['udp', 'ip', 'probe']) {
        const request = { kind, target: { host: '127.0.0.1', port: echo.port } };
        await assert.rejects(openPacket(clientConfig(server), request), { code: 'ERR_TUNNEL_CAPABILITY' });
      }
      assert.equal(tcpConnections, 0);
    }

    const target = `127.0.0.1:${echo.port}`;
    const proxy = await role(t, source, clientArgs(server, 0));
    const fixed = await role(t, source, clientArgs(server, 0, ['--target', target]));
    const upload = payload(2);
    const [response] = await Promise.all([
      post(proxy, web.address().port, upload),
      roundtrip(proxy, echo.port, payload(0), 'SOCKS5'),
      roundtrip(proxy, echo.port, payload(1), 'CONNECT'),
      fixedRoundtrip(fixed, payload(3)),
    ]);
    assert.equal(response.status, 201);
    assert.deepEqual(response.data, upload);
    assert.equal(requests, 1);
    assert.equal(tcpConnections, 3);

    // 同机回环成功本身不足以证明目标在出口拨号。改由出口明确拒绝，不能偷连本机。
    const restricted = await role(t, dest, serverArgs(0, ['--allow-target', `127.0.0.1:${web.address().port}`]));
    const blocked = await role(t, source, clientArgs(restricted, 0, ['--target', target]));
    const app = await application(blocked);
    try {
      app.socket.end('forbidden');
      await assert.rejects(app.reader.read(1));
      await app.closed;
    } finally {
      app.socket.destroy();
    }
    assert.equal(tcpConnections, 3);
  });
}
