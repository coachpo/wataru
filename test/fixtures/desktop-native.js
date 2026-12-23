'use strict';

// Swift 集成测试专用：工作目录是测试新建的空目录，所有地址均为回环动态端口。
const fs = require('node:fs');
const http = require('node:http');
const https = require('node:https');
const path = require('node:path');
const { fork } = require('node:child_process');
const { once } = require('node:events');
const { createInterface } = require('node:readline');
const { CERT, KEY, TOKEN_TEXT, WRONG_TOKEN, serverArgs } = require('./tls.js');
const { command } = require('../../src/control/supervisor.js');

const host = '127.0.0.1';
const mark = (name, data = '') => fs.writeFileSync(name, data, { flag: 'wx' });

function respond(request, response) {
  if (request.url === '/pending') {
    response.on('close', () => mark('cancelled'));
    mark('waiting');
    return;
  }
  if (request.url.endsWith('/business')) {
    response.write('through-the-tunnel');
    return;
  }
  response.writeHead(request.url === '/missing' ? 404 : 200);
  response.end('local-fixture');
}

async function main() {
  if (fs.readdirSync('.').length !== 0) throw new Error('原生测试夹具需要独立的空工作目录');
  mark('client.token', TOKEN_TEXT);
  mark('wrong.token', WRONG_TOKEN.toString('base64url'));
  const plain = http.createServer(respond);
  const secure = https.createServer({ cert: CERT, key: KEY }, respond);
  for (const server of [plain, secure]) {
    server.listen(0, host);
    await once(server, 'listening');
  }
  const [entry, ...args] = serverArgs(0, ['--token-file', path.resolve('client.token')]);
  const exit = fork(path.resolve(__dirname, '../..', entry), args, {
    env: { ...process.env, SIMPLE_TUNNEL_SUPERVISED: '1' },
    stdio: ['ignore', 'ignore', 'inherit', 'ipc'],
  });
  const [{ port }] = await once(exit, 'message', { signal: AbortSignal.timeout(10_000) });
  const input = createInterface({ input: process.stdin });
  input.on('line', (command) => {
    // 常规业务连接停在响应中，使原生端能用实时快照验证活动行、流量和切换后的回收。
    const fixed = command.startsWith('fixed ');
    const port = Number(fixed ? command.slice('fixed '.length) : command);
    const request = http.get({
      host, port, path: fixed ? '/business' : 'http://' + host + ':' + plain.address().port + '/business',
    }, (response) => {
      response.on('error', () => {});
      let body = '';
      response.setEncoding('utf8');
      response.on('data', (chunk) => {
        body += chunk;
        if (response.statusCode === 200 && body === 'through-the-tunnel') mark('business');
      });
      response.on('close', () => mark('released'));
    });
    request.on('error', () => {});
  });
  input.once('close', async () => {
    plain.closeAllConnections();
    secure.closeAllConnections();
    plain.close();
    secure.close();
    if (exit.connected) exit.disconnect();
    // 即使 Swift 断言中止也回收本次测试的后台实例。正常路径在这里已经没有 PID。
    const stateDir = path.resolve('state');
    if (fs.existsSync(path.join(stateDir, 'client.pid'))) {
      const expected = await command({ stateDir, action: 'snapshot' });
      await command({ stateDir, action: 'stop', expected });
      process.exitCode = 1;
    }
  });
  mark('ports.tmp', JSON.stringify({ exit: port, plain: plain.address().port, secure: secure.address().port }));
  fs.renameSync('ports.tmp', 'ports.json');
}

main().catch((error) => {
  console.error(error);
  process.exit(1);
});
