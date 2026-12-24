'use strict';

// 仅供 linux-tun.py：用真实客户端、TLS 出口和独占的 Linux helper 接驳测试 IP 包。
const assert = require('node:assert/strict');
const { fork } = require('node:child_process');
const { once } = require('node:events');
const { existsSync } = require('node:fs');
const { resolve } = require('node:path');
const { openPacket } = require('../../core/src/packet/client.js');
const { childEnv, clientConfig, serverArgs, WRONG_TOKEN } = require('../../core/test/fixtures/tls.js');

async function main(helper, stop = 'cancel') {
  assert.notEqual(process.getuid(), 0);
  const [script, ...args] = serverArgs(57723, ['--tun-helper', helper, '--mtu', '1280']);
  const server = fork(script, args, {
    cwd: resolve(__dirname, '../../core'), env: childEnv(),
    stdio: ['ignore', 'pipe', 'inherit', 'ipc'],
  });
  let log = '';
  server.stdout.on('data', (chunk) => { log += chunk; });
  const exited = once(server, 'exit');
  try {
    const [ready] = await Promise.race([
      once(server, 'message'),
      exited.then(() => { throw new Error(`出口启动失败: ${log}`); }),
    ]);
    assert.equal(ready.type, 'listening');
    const config = clientConfig(ready.port);
    const start = (signal) => openPacket(config, { kind: 'ip', mtu: 1500, signal });
    await assert.rejects(openPacket({ ...config, token: WRONG_TOKEN }, { kind: 'ip' }),
      { code: 'ERR_TUNNEL_AUTH' });
    assert.equal((await openPacket(config, { kind: 'probe' })).capabilities.ip, true);
    assert.equal(existsSync('/sys/class/net/twinferry0'), false);

    const cancel = new AbortController();
    const { mtu, stream } = await start(cancel.signal);
    assert.equal(mtu, 1280);
    await assert.rejects(start(), { code: 'ERR_TUN_DEVICE' });
    process.stdout.write(Buffer.alloc(2));
    const closed = once(stream, 'close');
    process.stdin.once('end', () => {
      if (stop === 'crash') server.kill('SIGKILL');
      else if (stop === 'finish') stream.end();
      else cancel.abort();
    });
    process.stdin.pipe(stream, { end: false }).pipe(process.stdout);
    if (stop === 'crash') await assert.rejects(closed, (error) => stream.errored === error);
    else if (stop === 'finish') await closed;
    else await assert.rejects(closed, { code: 'ABORT_ERR' });
    assert.equal(process.stdin.readableEnded, true, 'IP 会话提前中断');
  } finally {
    server.kill('SIGTERM');
    const [code, signal] = await exited;
    if (stop === 'crash') assert.equal(signal, 'SIGKILL', log);
    else assert.equal(code, 0, log);
  }
}

main(process.argv[2], process.argv[3]).catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
