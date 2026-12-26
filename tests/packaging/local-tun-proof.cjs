'use strict';

const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { createServer } = require('node:net');
const { dirname, join } = require('node:path');
const { createInterface } = require('node:readline');

function send(value) {
  if (value) process.stdout.write(JSON.stringify(value) + '\n');
}

function listener(port) {
  const hello = Buffer.from([5, 1, 0]);
  const connect = Buffer.from([5, 1, 0, 1, 192, 0, 2, 111, 1, 187]);
  const server = createServer({ allowHalfOpen: true }, (socket) => {
    let data = Buffer.alloc(0);
    let greeted = false;
    let accepted = false;
    socket.on('data', (piece) => {
      data = Buffer.concat([data, piece]);
      if (!greeted && data.length >= hello.length) {
        assert.deepEqual(data, hello);
        greeted = true;
        data = Buffer.alloc(0);
        socket.write(Buffer.from([5, 0]));
      } else if (greeted && !accepted && data.length >= connect.length) {
        assert.deepEqual(data.subarray(0, connect.length), connect);
        accepted = true;
        socket.write(Buffer.from([5, 0, 0, 1, 0, 0, 0, 0, 0, 0]));
      }
    });
    socket.on('end', () => {
      send({ hello: greeted, afterHello: data.length });
      if (accepted) socket.write(Buffer.concat([Buffer.from('OK:'), data.subarray(connect.length)]));
      socket.end();
    });
  });
  server.listen(port, '127.0.0.1', () => {
    send({ pid: process.pid, openedAtMs: Date.now(), port: server.address().port });
  });
  process.stdin.on('data', () => server.close(() => send({ released: true })));
  process.stdin.on('end', () => process.exit(0));
}

async function policy() {
  const settings = JSON.parse(readFileSync(process.env.WATARU_LOCAL_TUN_CONFIG_PATH, 'utf8'));
  const helpers = dirname(process.execPath);
  const scripts = join(helpers, '../Resources/networking/local-tun');
  const owner = require(join(scripts, 'owner.js'));
  const start = owner.startOwner;
  // Only verify the dedicated listener. Never submit the synthetic source to a system-wide lookup.
  owner.startOwner = (path) => {
    assert.equal(path, join(helpers, 'LocalTunOwner'));
    const real = start(path);
    return {
      verify(request) {
        assert.equal(request.verifyPID, settings.workerProof[0].pid);
        return real.verify(request);
      },
      close: real.close,
    };
  };
  const { createDecider } = require(join(scripts, 'policy.js'));
  const engine = createDecider(settings, {
    identify: () => ({ originStatus: 'socket', pid: process.pid, process: 'Fixture' }),
    event: send,
  });
  send({ ready: true });
  try {
    for await (const line of createInterface({ input: process.stdin })) {
      send(await engine.dispatch(JSON.parse(line)));
    }
    await engine.drain();
  } finally {
    engine.close();
  }
}

if (process.argv[2] === 'listener') listener(Number(process.argv[3]));
else policy().catch(() => { process.exitCode = 1; });
