'use strict';

const assert = require('node:assert/strict');
const { spawn } = require('node:child_process');
const { once } = require('node:events');
const { existsSync, readdirSync } = require('node:fs');
const { join } = require('node:path');
const { text } = require('node:stream/consumers');
const { finished } = require('node:stream/promises');
const { setTimeout: delay } = require('node:timers/promises');
const { parseArgs } = require('node:util');
const { openPacket } = require('../../core/src/packet/client.js');
const { loadToken } = require('../../core/src/shared/config.js');
const { clientConfig } = require('../../core/test/fixtures/tls.js');

function isolated() {
  assert.ok(existsSync('/.dockerenv'), '需要独立的 Docker 容器');
  assert.deepEqual(readdirSync('/sys/class/net'), ['lo'], '需要 --network none');
}

// 出口进程关闭管道后，独立的 TUN 助手仍需退出，内核才会移除接口。
function tunReleased() {
  return !existsSync('/sys/class/net/wataru0');
}

async function exercise(config, kind, version, dnsCases = []) {
  isolated();
  const request = kind === 'ip' ? { kind, mtu: 1280 }
    : { kind, target: { host: version === 4 ? '127.0.0.1' : '::1', port: 38443 } };
  const { stream, mtu } = await openPacket(config, request);
  if (kind === 'ip') assert.equal(mtu, 1280);
  const start = process.cpuUsage();
  const tester = spawn('python3', ['-IBu', join(__dirname, 'quic.py'), kind, String(version), JSON.stringify(dnsCases)], {
    stdio: ['pipe', 'pipe', 'inherit', 'pipe'], timeout: 100000,
  });
  let failure;
  const abort = (error) => {
    failure ??= error;
    tester.kill();
  };
  stream.on('error', abort);
  tester.stdin.on('error', (error) => {
    if (error.code !== 'EPIPE') abort(error);
  });
  stream.pipe(tester.stdin);
  tester.stdout.pipe(stream, { end: false });
  try {
    const [[code], report] = await Promise.all([once(tester, 'close'), text(tester.stdio[3])]);
    if (failure) throw failure;
    assert.equal(code, 0, 'QUIC 进程异常退出');
    stream.unpipe(tester.stdin);
    stream.resume();
    stream.end();
    await finished(stream, { cleanup: true });
    const cpu = process.cpuUsage(start);
    return { ...JSON.parse(report), clientCpuMs: Math.round((cpu.user + cpu.system) / 1000) };
  } finally {
    if (tester.exitCode === null && tester.signalCode === null) tester.kill();
    stream.destroy();
    if (kind === 'ip') {
      const deadline = performance.now() + 10000;
      while (!tunReleased()) {
        assert.ok(performance.now() < deadline, '旧 IP 会话未回收');
        await delay(10);
      }
      isolated();
    }
  }
}

async function main() {
  const { positionals, values } = parseArgs({
    allowPositionals: true, options: { 'token-file': { type: 'string' }, ip: { type: 'boolean' } },
  });
  const port = Number(positionals[0]);
  assert.ok(positionals.length === 1 && Number.isInteger(port) && port > 0 && port < 65536,
    '用法: node tests/network/quic.js 映射端口 [--token-file 公开测试凭据文件] [--ip]');
  const config = clientConfig(port, 30000);
  if (values['token-file']) config.token = loadToken({ tokenFile: values['token-file'] });
  for (const kind of values.ip ? ['udp', 'ip'] : ['udp']) {
    for (const version of [4, 6]) console.log(JSON.stringify(await exercise(config, kind, version)));
  }
}

if (require.main === module) main().catch((error) => { console.error(error); process.exitCode = 1; });

module.exports = { exercise, isolated, tunReleased };
