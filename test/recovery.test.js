'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const { randomBytes } = require('node:crypto');
const { once } = require('node:events');
const http = require('node:http');
const { setTimeout: delay } = require('node:timers/promises');
const { TOKEN, TOKEN_TEXT, WRONG_TOKEN } = require('./fixtures/tls.js');
const {
  MODELS, EXIT_NAME, HOST, until, createPath, listen, application, greeting, open, exchange, roundtrip, post,
} = require('./fixtures/path.js');

async function environment(t, model, options) {
  const route = await createPath(model, options);
  t.after(() => route.close());
  let accepted = 0;
  const echo = await listen((socket) => {
    accepted++;
    socket.pipe(socket);
  });
  t.after(() => echo.close());
  return { route, echo, accepted: () => accepted };
}

async function refused(proxy, port, expected) {
  const app = await application(proxy);
  try {
    app.socket.end(greeting(port));
    const reply = await app.reader.read(12);
    assert.deepEqual(reply.subarray(0, 3), Buffer.from([5, 0, 5]));
    if (expected !== undefined) assert.equal(reply[3], expected);
    else assert.notEqual(reply[3], 0);
    await app.closed;
    assert.equal(app.reader.length, 0);
  } finally {
    app.socket.destroy();
  }
}

for (const model of MODELS) {
  const label = model === 'A' ? 'A 双转发器' : 'B 独立 TCP 映射';

  test(`${label}：空连接及时让出名额，SOCKS5 早到数据与后续正文按序交付`, { timeout: 15000 }, async (t) => {
    const { route, echo, accepted } = await environment(t, model, { max: 1, heartbeat: 5000 });
    const probe = await application(route.proxy);
    probe.socket.end();
    assert.equal(await probe.closed, false);
    assert.equal(accepted(), 0);
    assert.ok(route.hops.every((hop) => hop.sockets.size === 0));
    const early = randomBytes(2 * 1024 * 1024);
    const tail = randomBytes(8192);
    const app = await open(route.proxy, echo.port, 'SOCKS5', early);
    t.after(() => app.socket.destroy());
    app.socket.end(tail);
    assert.ok((await app.reader.read(early.length)).equals(early));
    assert.deepEqual(await app.reader.read(tail.length), tail);
    assert.equal(await app.closed, false);
    assert.equal(app.reader.length, 0);
    assert.equal(accepted(), 1);
  });

  test(`${label}：三种代理并发、出口解析、身份认证及加密字节边界`, { timeout: 60000 }, async (t) => {
    const { route, echo, accepted } = await environment(t, model, { heartbeat: 5000 });
    const origin = http.createServer((request, response) => {
      assert.equal(request.headers.host, `${EXIT_NAME}:${origin.address().port}`);
      request.pipe(response);
    });
    origin.listen(0, HOST);
    await once(origin, 'listening');
    t.after(() => { origin.closeAllConnections(); origin.close(); });
    const marker = randomBytes(96);
    for (const hop of route.hops) hop.capture = { in: [], out: [] };
    await roundtrip(route.proxy, echo.port, marker);
    await route.drained();
    for (const hop of route.hops) {
      for (const packets of Object.values(hop.capture)) {
        const wire = Buffer.concat(packets);
        assert.equal(wire[0], 0x16, '每个转发点都应看到 TLS 握手');
        for (const bytes of [marker, TOKEN, Buffer.from(EXIT_NAME)]) assert.equal(wire.includes(bytes), false);
      }
      hop.capture = null;
    }
    await Promise.all(Array.from({ length: 12 }, async (_, i) => {
      const body = randomBytes(8192 + i);
      if (i % 3 === 2) {
        const result = await post(route.proxy, origin.address().port, body);
        assert.equal(result.status, 200);
        assert.deepEqual(result.data, body);
      } else {
        await roundtrip(route.proxy, echo.port, body, i % 3 === 0 ? 'SOCKS5' : 'CONNECT');
      }
    }));
    assert.equal((await route.client.sample()).resolutions, 0);
    assert.ok((await route.exit.sample()).resolutions > 0);
    assert.equal(accepted(), 9);
    const reject = async (args, env) => {
      await route.client.stop();
      await route.startClient(args, env);
      await refused(route.proxy, echo.port, 1);
      assert.equal(accepted(), 9);
      assert.equal(route.client.output().includes(TOKEN_TEXT), false);
      assert.equal(route.exit.output().includes(TOKEN_TEXT), false);
    };
    await reject(['--server-name', 'wrong-identity.test']);
    await reject(['--server-name', '192.0.2.10']);
    await reject([], { TUNNEL_TOKEN: WRONG_TOKEN.toString('base64url') });
    await route.client.stop();
    await route.startClient(['--server-name', HOST]);
    await roundtrip(route.proxy, echo.port, marker);
    assert.equal(accepted(), 10);
    const damaged = await open(route.proxy, echo.port);
    route.entry.corrupt = true;
    damaged.socket.write(marker);
    await damaged.closed;
    assert.equal(damaged.reader.error?.code, 'ECONNRESET');
    assert.equal(damaged.reader.length, 0, '记录失败不得交付损坏正文');
    await roundtrip(route.proxy, echo.port, randomBytes(100));
  });

  test(`${label}：空闲、短暂停顿、半关闭、静默断流占满名额后自行恢复`, { timeout: 45000 }, async (t) => {
    const heartbeat = 1500;
    const { route, echo } = await environment(t, model, { max: 1, heartbeat, idle: heartbeat * 4 });
    const pids = [route.client.child.pid, route.exit.child.pid];
    const idle = await open(route.proxy, echo.port);
    await delay(heartbeat * 2);
    await exchange(idle, randomBytes(2048));
    route.entry.pause();
    const held = randomBytes(4096);
    idle.socket.write(held);
    await delay(heartbeat / 4);
    assert.equal(idle.reader.length, 0);
    route.entry.resume();
    assert.deepEqual(await idle.reader.read(held.length), held);
    for (const direction of ['both', 'out', 'in']) {
      const app = direction === 'both' ? idle : await open(route.proxy, echo.port, 'CONNECT');
      const cut = route.hops[0];
      cut.drop = direction;
      // 模拟中间网络只消失一个方向。即使本地仍在写，连接也必须在有界时间内失败。
      if (direction === 'both') {
        const writer = setInterval(() => app.socket.write('still writing'), 100);
        try { await app.closed; } finally { clearInterval(writer); }
      } else {
        await app.closed;
      }
      assert.equal(app.reader.error?.code, 'ECONNRESET');
      await until(() => echo.sockets.size === 0, '断流后上游没有关闭');
      await route.drained();
      cut.drop = null;
      await roundtrip(route.proxy, echo.port, randomBytes(32));
      await route.drained();
    }
    assert.deepEqual([route.client.child.pid, route.exit.child.pid], pids);
    assert.match(route.client.output() + route.exit.output(), /隧道未收到对端数据/);

    const waiting = await listen((s) => {
      s.resume();
      s.once('end', () => setTimeout(() => s.end('late response'), heartbeat * 2));
    });
    t.after(() => waiting.close());
    const half = await open(route.proxy, waiting.port);
    half.socket.end('one way');
    assert.equal((await half.reader.read(13)).toString(), 'late response');
    assert.equal(await half.closed, false);
    assert.equal(half.reader.length, 0);
  });

  test(`${label}：半关闭后目标持续静默，心跳不能代替应用进展`, { timeout: 20000 }, async (t) => {
    const { route, echo } = await environment(t, model, { heartbeat: 900, idle: 1800, max: 1 });
    const before = await route.exit.sample();
    const silent = await listen((s) => s.resume());
    t.after(() => silent.close());
    const app = await open(route.proxy, silent.port);
    app.socket.end('quiet');
    await app.closed;
    assert.equal(app.reader.error?.code, 'ECONNRESET');
    await until(() => route.exit.output().includes('半关闭后无数据进展'), '缺少半关闭超时诊断');
    await route.drained();
    // 已收到 TCP FIN 的目标可以保留它自己的写侧，只检查出口进程的资源。
    const after = await route.exit.sample();
    assert.equal(after.fds, before.fds);
    await roundtrip(route.proxy, echo.port, randomBytes(32));
  });

  test(`${label}：中途取消、切换、端口消失、连续失败与角色重启`, { timeout: 60000 }, async (t) => {
    const { route, echo } = await environment(t, model, { heartbeat: 4000 });
    const verify = () => roundtrip(route.proxy, echo.port, randomBytes(512));
    const canceled = await open(route.proxy, echo.port);
    canceled.socket.resetAndDestroy();
    await route.drained();
    await until(() => !echo.sockets.size, '取消后目标未释放');

    const before = await open(route.proxy, echo.port, 'CONNECT');
    await exchange(before, randomBytes(80));
    route.entry.reset();
    await before.closed;
    assert.equal(before.reader.error?.code, 'ECONNRESET');
    await verify();

    const pids = [route.client.child.pid, route.exit.child.pid];
    for (let i = 0; i < route.hops.length; i++) {
      const interrupted = await open(route.proxy, echo.port);
      await route.hops[i].close();
      await interrupted.closed;
      assert.equal(interrupted.reader.error?.code, 'ECONNRESET');
      for (let batch = 0; batch < 4; batch++) {
        await Promise.all(Array.from({ length: 5 }, () => refused(route.proxy, echo.port)));
      }
      await route.restore(i);
      await verify();
    }
    assert.deepEqual([route.client.child.pid, route.exit.child.pid], pids);
    const unreachable = await listen(() => {});
    await unreachable.close();
    await refused(route.proxy, unreachable.port, 5);
    await verify();

    const affected = await open(route.proxy, echo.port);
    await route.exit.stop('SIGKILL');
    await affected.closed;
    assert.equal(affected.reader.error?.code, 'ECONNRESET');
    await refused(route.proxy, echo.port);
    await route.startExit();
    await verify();
    const app = await open(route.proxy, echo.port);
    await route.client.stop('SIGKILL');
    app.socket.end();
    await app.closed;
    await route.startClient();
    await verify();
    await route.drained();
    await until(() => !echo.sockets.size, '重启后目标未回收');
  });

  test(`${label}：两端存活期限不同，本地慢读后仍能完整排空`, { timeout: 30000 }, async (t) => {
    const route = await createPath(model, { heartbeat: 1200, clientHeartbeat: 6000, idle: 12000 });
    t.after(() => route.close());
    const payload = randomBytes(12 * 1024 * 1024);
    const target = await listen((socket) => {
      socket.resume();
      socket.once('data', () => socket.write(payload));
    });
    t.after(() => target.close());
    const app = await open(route.proxy, target.port);
    t.after(() => app.socket.destroy());
    app.socket.pause();
    app.socket.write('start');
    await delay(2800);
    assert.equal(target.sockets.size, 1, route.exit.output());
    const [remote] = target.sockets;
    const suffix = randomBytes(80);
    remote.end(suffix);
    app.socket.resume();
    assert.ok((await app.reader.read(payload.length)).equals(payload));
    assert.deepEqual(await app.reader.read(suffix.length), suffix);
    app.socket.end();
    assert.equal(await app.closed, false);
    assert.equal(app.reader.length, 0);
  });

  for (const role of ['server.js', 'client.js']) {
    test(`${label}：TLS 关闭后 ${role} 的 TCP 写队列仍受期限和接入上限约束`, { timeout: 20000 }, async (t) => {
      const { route, echo } = await environment(t, model, { heartbeat: 900, idle: 2200, cork: role, max: 1 });
      const payload = randomBytes(96 * 1024);
      const received = [];
      const exit = role === 'server.js';
      const target = await listen((socket) => {
        socket.on('data', (data) => received.push(data));
        if (exit) socket.end('ready');
        else socket.once('end', () => socket.end(payload));
      });
      t.after(() => target.close());
      const app = await open(route.proxy, target.port);
      t.after(() => app.socket.destroy());
      if (exit) {
        assert.equal((await app.reader.read(5)).toString(), 'ready');
        if (!app.socket.readableEnded) await once(app.socket, 'end');
        app.socket.end(payload);
      } else {
        app.socket.end('go');
      }
      await route.drained();
      if (exit) {
        assert.equal(received.length, 0);
        assert.equal(target.sockets.size, 1);
        await refused(route.proxy, echo.port);
        await until(() => !target.sockets.size, '出口写停顿后未回收');
      } else {
        assert.equal(app.socket.destroyed, false);
        await app.closed;
        assert.equal(app.reader.error?.code, 'ECONNRESET');
        assert.equal(app.reader.length, 0);
      }
      const peer = exit ? route.exit : route.client;
      await until(() => peer.output().includes('TCP 写入背压未解除'), '缺少背压超时诊断');
      await roundtrip(route.proxy, echo.port, payload);
    });
  }

  for (const direction of ['out', 'in']) {
    test(`${label}：慢速单向${direction === 'out' ? '上传' : '下载'}时对向心跳独立，原连接能继续收发`, { timeout: 40000 }, async (t) => {
      const heartbeat = 1500;
      const route = await createPath(model, { heartbeat, idle: 12000 });
      t.after(() => route.close());
      const body = randomBytes(2 * 1024 * 1024);
      const target = await listen((socket) => {
        const parts = [];
        let length = 0;
        const receive = (chunk) => {
          parts.push(chunk);
          length += chunk.length;
          if (length < body.length) return;
          assert.ok(Buffer.concat(parts).equals(body));
          socket.off('data', receive);
          socket.on('data', (data) => socket.write(data));
          socket.write('OK');
        };
        if (direction === 'out') socket.on('data', receive);
        else socket.once('data', () => {
          socket.write(body);
          socket.on('data', (data) => socket.write(data));
        });
      });
      t.after(() => target.close());
      const app = await open(route.proxy, target.port);
      t.after(() => app.socket.destroy());
      route.hops[0].slow = direction;
      const start = performance.now();
      if (direction === 'out') {
        app.socket.write(body);
        assert.equal((await app.reader.read(2)).toString(), 'OK');
      } else {
        app.socket.write('go');
        assert.ok((await app.reader.read(body.length)).equals(body));
      }
      assert.ok(performance.now() - start > heartbeat, '单向传输必须跨越存活期限');
      route.hops[0].slow = null;
      await exchange(app, randomBytes(256));
    });
  }
}
